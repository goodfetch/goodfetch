//! Process-group execution engine and `xtask gate run` CLI for the gate step
//! DAG scheduler (`S3`, spec `#4312` / `#4331`).
//!
//! Spawns each admitted step in its own OS process group, strips launcher-
//! internal `GOODFETCH_GATE_RUNTIME_LAUNCHER_*` variables, wires `T2` ratchet
//! and circuit-breaker checks, records results, preserves red-step artifacts,
//! and tears down active process groups cleanly on `SIGTERM`/`SIGINT`.
//!
//! Size: one cohesive concern — OS process-group execution, signal teardown,
//! suite/ratchet/circuit-breaker integration, and `xtask gate run` CLI.
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a host CLI tool outside the engine loom/sync policy (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result};

use super::budget::DEFAULT_MIN_FREE_GB;
use super::dag::{
    DagNode, FailureClass, FatalGateError, HaltKind, KeyValues, NON_RUST_OVERLAP_MIN_CORES,
    NonRustScope, PlanHeader, RawExecutionResult, RecordStatus, ResourceDemand, SchedulerConfig,
    StepAction, StepExecutionRequest, StepExecutor, StepOutcome, StepVerdict, TokenPool, build_dag,
    build_non_rust_dag, parse_listing, schedule_dag_with_pool,
};
use super::host;
use super::journal::{AttemptSideFragments, JournalRunner, TestOutcome};
use super::nextest_plan;
use super::plan::{Layer, StepScopeKind};
use super::steps::{Form, Kind, Stage};
use super::subblock_cache::SubblockCachePolicy;
use super::subblock_exec::{
    ENV_RESUME_FILTER_FILE, ISOLATED_RETRY_MAX_NEW_FAILURES, IsolatedRetryPlan, L2Plan,
    ReusedTimestamps, SessionParams, SideDestinations, SubblockSession, is_unowned_sentinel,
    materialize_filter_invocations, non_rust_kind, parse_rustdoc_outcomes_for_crate,
    stage_single_runner_evidence_with_status, subblock_suite_for,
};
use super::subblock_key::{StressTier, SubblockKind};
use super::verdict::{RATCHET_WAIVED_EXIT_CODE, RatchetOutcome};
use crate::budgets::timings::{format_step_cgroup, resolve_cgroup_dir, sample_cgroup_snapshot};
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

static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "install async-signal-safe SIGTERM/SIGINT handler and kill child process groups"
)]
mod signals {
    use super::{Command, Ordering, STOP_SIGNAL};

    extern "C" fn handle_signal(sig: libc::c_int) {
        let _ = STOP_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub(super) fn install() {
        STOP_SIGNAL.store(0, Ordering::SeqCst);
        // SAFETY: `handle_signal` only performs an atomic store (`compare_exchange`)
        // on a static `AtomicI32`, which is strictly async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handle_signal as *const () as usize;
            libc::sigemptyset(&raw mut action.sa_mask);
            action.sa_flags = 0;
            libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut());
            libc::sigaction(libc::SIGINT, &raw const action, std::ptr::null_mut());
        }
    }

    pub(super) fn terminate_process_group(pgid: i32) {
        if pgid > 0 {
            // SAFETY: `pgid > 0` targets a child process group created by this
            // process via `CommandExt::process_group(0)` with `SIGTERM`.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGTERM);
            }
        }
    }

    pub(super) fn set_own_process_group(cmd: &mut Command) {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
}

#[cfg(not(unix))]
mod signals {
    use super::{Command, Ordering, STOP_SIGNAL};
    pub(super) fn install() {
        STOP_SIGNAL.store(0, Ordering::SeqCst);
    }
    pub(super) fn terminate_process_group(_pgid: i32) {}
    pub(super) fn set_own_process_group(_cmd: &mut Command) {}
}

struct ActiveProcessGroups {
    pgids: Mutex<BTreeSet<i32>>,
    terminating: AtomicBool,
}

impl ActiveProcessGroups {
    fn new() -> Self {
        Self {
            pgids: Mutex::new(BTreeSet::new()),
            terminating: AtomicBool::new(false),
        }
    }

    fn register(&self, pgid: i32) {
        if let Ok(mut guard) = self.pgids.lock() {
            guard.insert(pgid);
        }
        if self.terminating.load(Ordering::SeqCst) {
            signals::terminate_process_group(pgid);
        }
    }

    fn unregister(&self, pgid: i32) {
        if let Ok(mut guard) = self.pgids.lock() {
            guard.remove(&pgid);
        }
    }

    fn terminate_all(&self) {
        self.terminating.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.pgids.lock() {
            for &pgid in guard.iter() {
                signals::terminate_process_group(pgid);
            }
        }
    }

    fn is_terminating(&self) -> bool {
        self.terminating.load(Ordering::SeqCst)
    }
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

struct ComputeLeaseGuard {
    pool: Arc<Mutex<TokenPool>>,
    demand: ResourceDemand,
}

impl ComputeLeaseGuard {
    fn new(pool: Arc<Mutex<TokenPool>>, demand: ResourceDemand) -> Self {
        pool.lock()
            .expect("invariant: token pool lock not poisoned")
            .release_compute(demand);
        Self { pool, demand }
    }
}

impl Drop for ComputeLeaseGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pool.lock() {
            guard.reacquire_compute(self.demand);
        }
    }
}

impl ProcessStepExecutor {
    fn form_str(&self) -> &'static str {
        match self.form {
            Form::All => "all",
            Form::Changed => "changed",
            Form::Quick => "quick",
            Form::T2 => "t2",
            Form::Batch => "batch",
            Form::Docs => "docs",
            Form::Preflight => "preflight",
        }
    }

    fn is_test_step(name: &str) -> bool {
        matches!(
            name,
            "quick"
                | "pre-merge"
                | "t2-suite"
                | "stress"
                | "smoke-journeys"
                | "linux"
                | "visual"
                | "features-tests"
                | "kennel"
                | "simulation"
                | "docs-site-links"
                | "docs-site-axe"
                | "docs-samples-changed"
        )
    }

    fn utc_now() -> String {
        jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }

    fn emit_line(&self, prefix: Option<&str>, text: &str) {
        let _guard = self.output_lock.lock();
        match prefix {
            Some(mark) => output::line(&format!("[{mark}] {text}")),
            None => output::line(text),
        }
    }

    fn append_timing(
        &self,
        step: &str,
        elapsed: u64,
        status: i32,
        started_epoch: i64,
        ended_epoch: i64,
        cg_json: &str,
    ) {
        let Some(path) = &self.timing_file else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(
                file,
                "step\t{step}\t{elapsed}\t{status}\t{started_epoch}\t{ended_epoch}\t{cg_json}"
            );
        }
    }

    fn step_requires_evidence(step: &str) -> bool {
        matches!(step, "quick" | "pre-merge" | "t2-suite" | "smoke-journeys")
    }

    fn allocate_evidence_dir(&self, step: &str, chunk: Option<&str>) -> String {
        let rel = self.next_evidence_dir_rel(step, chunk);
        let _ = std::fs::create_dir_all(self.root.join(&rel));
        rel
    }

    fn next_evidence_dir_rel(&self, step: &str, chunk: Option<&str>) -> String {
        let seq = self.evidence_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let slug = match chunk {
            Some(c) if !c.is_empty() => format!("{step}-{c}"),
            _ => step.to_owned(),
        };
        format!("target/gate-evidence/{seq:03}-{slug}")
    }

    fn layer_enum(&self) -> Layer {
        Layer::from_name(&self.layer).unwrap_or(Layer::Merge)
    }

    fn build_xtask_command(&self, args: &[String]) -> Command {
        let bin = self
            .xtask_bin
            .clone()
            .or_else(|| std::env::current_exe().ok())
            .unwrap_or_else(|| PathBuf::from("xtask"));
        let mut cmd = Command::new(bin);
        cmd.args(args).current_dir(&self.root);
        host::strip_launcher_internal_vars(&mut cmd);
        cmd
    }

    fn require_evidence_manifest(&self, step: &str, ev_dir: &str) -> bool {
        let ok = self
            .build_just_command(
                &["_gate-validate-evidence".to_owned(), ev_dir.to_owned()],
                &[],
            )
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            output::error(&format!(
                "error: test-producing step {step} finished without a valid evidence manifest at {ev_dir}/manifest.json"
            ));
        }
        ok
    }

    fn close_run(&self) -> bool {
        if !self.run_mode.is_planned()
            || self.planned_head == "none"
            || self.is_dirty_halted().is_some()
        {
            return true;
        }
        let mut args = vec!["_gate-close".to_owned(), self.planned_head.clone()];
        if let Some(tag) = &self.host_tag {
            args.push("--host-tag".to_owned());
            args.push(tag.clone());
        }
        let ok = self
            .build_just_command(&args, &[])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            output::error(&format!(
                "error: failed recording signed run-closed marker for {}",
                self.planned_head
            ));
        }
        ok
    }

    fn is_dirty_halted(&self) -> Option<String> {
        self.dirty_worktree_halted
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn check_worktree_clean(&self, label: &str) -> bool {
        if !self.run_mode.has_worktree_guard() {
            return true;
        }
        let out = Command::new("git")
            .args(["status", "--porcelain", "--untracked-files=all"])
            .current_dir(&self.root)
            .output();
        let dirty = match out {
            Ok(output) if output.status.success() => {
                String::from_utf8_lossy(&output.stdout).into_owned()
            }
            _ => String::new(),
        };
        if !dirty.trim().is_empty() {
            output::error(&format!("error: gate step {label} dirtied the worktree:"));
            for line in dirty.lines() {
                output::error(&format!("  {line}"));
            }
            if let Ok(mut guard) = self.dirty_worktree_halted.lock()
                && guard.is_none()
            {
                *guard = Some(format!("worktree dirtied by {label}"));
            }
            return false;
        }
        true
    }

    fn inventory_check(
        &self,
        step_name: &str,
        plan_members_raw: Option<&str>,
        step_evidence_dirs: &[String],
        docs_site_prebuilt: Option<bool>,
    ) -> bool {
        if !self.run_mode.is_planned()
            || self.planned_head == "none"
            || step_evidence_dirs.is_empty()
        {
            return true;
        }
        let mut args = vec![
            "_gate-inventory".to_owned(),
            "--step".to_owned(),
            step_name.to_owned(),
            "--summary-file".to_owned(),
            format!("target/gate-evidence/{step_name}-inventory.json"),
        ];
        if let Some(members) = plan_members_raw
            && !members.is_empty()
            && members != "-"
        {
            args.push("--members".to_owned());
            args.push(members.to_owned());
        }
        for ev_dir in step_evidence_dirs {
            if self.root.join(ev_dir).join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(ev_dir.clone());
            }
        }
        let mut extra_env: Vec<(String, String)> = Vec::new();
        if step_name == "t2-suite" {
            self.t2_flags.append_t2_env(None, &mut extra_env);
        }
        if matches!(step_name, "t2-suite" | "pre-merge" | "smoke-journeys") {
            let required_profile = match step_name {
                "t2-suite" => Some("t2"),
                "pre-merge" => Some("ci"),
                _ => None,
            };
            append_prebuilt_nextest_env(
                &self.root.join("target/t2-metadata"),
                self.head_oid.as_deref(),
                required_profile,
                &mut extra_env,
            );
        }
        if let Some(prebuilt) = docs_site_prebuilt {
            extra_env.push((
                "GOODFETCH_DOCS_SITE_PREBUILT".to_owned(),
                if prebuilt { "1" } else { "0" }.to_owned(),
            ));
        }
        let extra_env_refs: Vec<(&str, &str)> = extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ok = self
            .build_just_command(&args, &extra_env_refs)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let target = self.root.join("target");
            let _ = std::fs::create_dir_all(&target);
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(target.join("non-junit-failure.txt"))
            {
                let _ = writeln!(file, "inventory-fault:{step_name}");
            }
        }
        ok
    }

    fn capture_t2_smoke_evidence(
        &self,
        record_status: RecordStatus,
        non_rust_waived: bool,
        halted: bool,
        inv_failed: bool,
        ev_dirs: &[String],
    ) {
        if let Ok(mut guard) = self.t2_smoke_evidence.lock() {
            *guard = None;
        }
        let smoke_dir = self.root.join("target/t2-smoke-evidence");
        let _ = std::fs::remove_dir_all(&smoke_dir);
        let status_str = match record_status {
            RecordStatus::Pass => "pass",
            RecordStatus::Waived => "waived",
            RecordStatus::Fail => return,
        };
        if self.form != Form::T2 || halted || inv_failed {
            return;
        }
        let target = self.root.join("target");
        if std::fs::metadata(target.join("non-junit-failure.txt")).is_ok_and(|m| m.len() > 0) {
            return;
        }
        let mut manifests = Vec::new();
        for rel_dir in ev_dirs {
            let abs_dir = self.root.join(rel_dir);
            if !abs_dir.join("manifest.json").is_file() {
                continue;
            }
            let Ok(manifest) = crate::junit::manifest::read_manifest(&abs_dir) else {
                return;
            };
            if !manifest.non_test_failures.is_empty() {
                return;
            }
            manifests.push((abs_dir, manifest));
        }
        if manifests.is_empty() {
            return;
        }
        let head = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .current_dir(&self.root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        if head.is_empty() {
            return;
        }
        if std::fs::create_dir_all(&smoke_dir).is_err() {
            return;
        }
        let mut copied = false;
        for runner_name in ["vitest", "pytest"] {
            // Allow clean passes (0) and JUnit test-failure exits (1, e.g. an
            // unrelated `known-failures.toml` or `--observe-t2` waiver); reject
            // crashes/usage/no-test exits (`>= 2` or negative) fail-closed.
            // `evaluate_t2_smoke_evidence` verifies each smoke variant's exact
            // `<testcase>` passed in the JUnit XML.
            let found = manifests.iter().find_map(|(abs_dir, manifest)| {
                manifest.runners.iter().find_map(|r| {
                    (r.runner == runner_name
                        && matches!(r.exit_status, 0 | 1)
                        && !r.junit_paths.is_empty())
                    .then(|| abs_dir.join(&r.junit_paths[0]))
                })
            });
            if let Some(src) = found
                && src.is_file()
                && std::fs::copy(&src, smoke_dir.join(format!("{runner_name}.xml"))).is_ok()
            {
                copied = true;
            }
        }
        if !copied {
            let _ = std::fs::remove_dir_all(&smoke_dir);
            return;
        }
        let waived = record_status == RecordStatus::Waived || non_rust_waived;
        let provenance = format!(
            "{{\"head\":\"{head}\",\"step\":\"t2-suite\",\"status\":\"{status_str}\",\"waived\":{waived},\"inventory_fault\":false}}\n"
        );
        if std::fs::write(smoke_dir.join("provenance.json"), provenance).is_ok()
            && let Ok(mut guard) = self.t2_smoke_evidence.lock()
        {
            *guard = Some("target/t2-smoke-evidence".to_owned());
        }
    }

    fn build_just_command(&self, args: &[String], extra_env: &[(&str, &str)]) -> Command {
        let mut cmd = Command::new("just");
        if let Some(bin) = &self.xtask_bin {
            cmd.arg(format!("xtask_bin={}", bin.display()));
        }
        cmd.args(args).current_dir(&self.root);
        host::strip_launcher_internal_vars(&mut cmd);
        for &(k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    fn spawn_and_wait(
        &self,
        mut cmd: Command,
        prefix: Option<&str>,
        stderr_log: Option<&Path>,
    ) -> Result<i32, FatalGateError> {
        if self.active_groups.is_terminating() || STOP_SIGNAL.load(Ordering::SeqCst) != 0 {
            return Ok(143);
        }
        signals::set_own_process_group(&mut cmd);
        let needs_pipes = prefix.is_some() || stderr_log.is_some();
        if needs_pipes {
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        } else {
            cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
        }

        let mut child: Child = cmd.spawn().map_err(|err| FatalGateError {
            exit_code: 1,
            message: format!("failed to spawn gate step command: {err}"),
        })?;
        let pgid = i32::try_from(child.id()).unwrap_or(0);
        self.active_groups.register(pgid);
        let exit = if needs_pipes {
            wait_with_pipes(&mut child, prefix, stderr_log)
        } else {
            child.wait()
        };
        self.active_groups.unregister(pgid);
        let status = exit.map_err(|err| FatalGateError {
            exit_code: 1,
            message: format!("failed waiting for gate step: {err}"),
        })?;
        Ok(status.code().unwrap_or(143))
    }

    fn clear_evidence(&self, step: &str) {
        let target = self.root.join("target");
        match step {
            "stress" => {
                let _ = std::fs::remove_file(target.join("stress-selection.tsv"));
                let _ = std::fs::remove_file(target.join("stress-red-commands.tsv"));
                if let Ok(entries) = std::fs::read_dir(target.join("junit")) {
                    for entry in entries.flatten() {
                        if entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with("repeat-"))
                        {
                            let _ = std::fs::remove_dir_all(entry.path());
                        }
                    }
                }
            }
            "smoke-journeys" => {
                let _ = std::fs::remove_dir_all(target.join("smoke-junit"));
                let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
            }
            "pre-merge" | "t2-suite" => {
                let _ = std::fs::remove_dir_all(target.join("t2-junit"));
                let _ = std::fs::remove_dir_all(target.join("t2-smoke-evidence"));
                let _ = std::fs::remove_dir_all(target.join("t2-metadata"));
                let _ = std::fs::remove_dir_all(target.join("docs-samples-counts"));
                let _ = std::fs::remove_file(target.join("nextest/t2/junit.xml"));
                clear_non_rust_junit_dir(&target.join("junit"));
                let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
            }
            "docs-site-links" => {
                let _ = std::fs::remove_file(target.join("junit/playwright-docs-links.xml"));
            }
            "docs-site-axe" => {
                let _ = std::fs::remove_file(target.join("junit/playwright-docs-axe.xml"));
            }
            "docs-samples-changed" => {
                let _ = std::fs::remove_file(target.join("docs-samples/changed-filter.json"));
            }
            _ => {}
        }
    }

    fn free_disk_gb(&self) -> u64 {
        let mut probe = self.root.join("target");
        while !probe.exists() {
            let Some(parent) = probe.parent() else {
                probe.clone_from(&self.root);
                break;
            };
            probe = parent.to_path_buf();
        }
        let out = Command::new("df").args(["-Pk"]).arg(&probe).output();
        if let Ok(output) = out
            && output.status.success()
            && let Some(line) = String::from_utf8_lossy(&output.stdout).lines().nth(1)
            && let Some(avail_kb) = line.split_whitespace().nth(3)
            && let Ok(kb) = avail_kb.parse::<u64>()
        {
            return kb / 1_048_576;
        }
        self.min_free_gb
    }

    fn evaluate_t2_ratchet(
        &self,
        step: &str,
        status: i32,
        explicit_evidence_or_junit: Option<&Path>,
        inv_fault: bool,
    ) -> Result<RatchetOutcome, FatalGateError> {
        if self.form != Form::T2 {
            return Ok(if status == 0 {
                RatchetOutcome::Pass
            } else {
                RatchetOutcome::Fail
            });
        }
        let target = self.root.join("target");
        let mut args = vec![
            "_gate-evaluate-ratchet".to_owned(),
            "--exit-status".to_owned(),
            status.to_string(),
        ];
        if self.observe_t2 {
            args.push("--observe-t2".to_owned());
        }
        let has_non_junit =
            std::fs::metadata(target.join("non-junit-failure.txt")).is_ok_and(|m| m.len() > 0);
        if has_non_junit {
            args.push("--non-test-failure".to_owned());
        }
        if inv_fault {
            args.push("--inventory-fault".to_owned());
        }
        let has_junit = if let Some(explicit) = explicit_evidence_or_junit {
            if explicit.is_dir() && explicit.join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(explicit.display().to_string());
                true
            } else if explicit.exists() {
                args.push("--junit".to_owned());
                args.push(explicit.display().to_string());
                true
            } else {
                false
            }
        } else {
            collect_ratchet_junits(&target, step, None, &mut args)
        };
        if status == 0 && !has_junit && !inv_fault && !has_non_junit {
            return Ok(RatchetOutcome::Pass);
        }

        let code = self
            .build_just_command(&args, &[])
            .status()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_gate-evaluate-ratchet`: {err}"),
            })?
            .code()
            .unwrap_or(1);
        if code == 0 {
            if status != 0 {
                output::error(&format!(
                    "Gate step {step}: all failures accounted for in the known-failures ratchet (no-new-red T2 pass)"
                ));
            }
            Ok(RatchetOutcome::Pass)
        } else if code == i32::from(RATCHET_WAIVED_EXIT_CODE) && self.observe_t2 {
            output::error(&format!(
                "Gate step {step}: JUnit-only unlisted failures recorded as waived under --observe-t2 (raw exit status {status})"
            ));
            Ok(RatchetOutcome::Waived)
        } else {
            Ok(RatchetOutcome::Fail)
        }
    }

    fn check_t2_circuit_breaker(
        &self,
        step: &str,
        status: i32,
        log_file: Option<&Path>,
        explicit_junit: Option<&Path>,
        evidence_dirs: &[String],
    ) -> Option<String> {
        if !self.fail_fast {
            return None;
        }
        let target = self.root.join("target");
        let mut args = vec![
            "_gate-circuit-breaker".to_owned(),
            "--min-free-gb".to_owned(),
            self.min_free_gb.to_string(),
            "--free-disk-gb".to_owned(),
            self.free_disk_gb().to_string(),
            "--exit-status".to_owned(),
            status.to_string(),
        ];
        if let Some(lp) = log_file
            && lp.is_file()
        {
            args.push("--log".to_owned());
            args.push(lp.display().to_string());
        }
        let mut has_ev = false;
        for ev_dir in evidence_dirs {
            if self.root.join(ev_dir).join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(ev_dir.clone());
                has_ev = true;
            }
        }
        if !has_ev {
            let chunk_xmls = sorted_xml_files(&target.join("t2-junit"));
            if chunk_xmls.is_empty() {
                for candidate in [
                    target.join("nextest/ci/junit.xml"),
                    target.join("nextest/t2/junit.xml"),
                ] {
                    if candidate.is_file() {
                        args.push("--junit".to_owned());
                        args.push(candidate.display().to_string());
                    }
                }
            } else {
                for xml in chunk_xmls {
                    args.push("--junit".to_owned());
                    args.push(xml.display().to_string());
                }
            }
            if let Some(explicit) = explicit_junit {
                if explicit.is_file() {
                    args.push("--junit".to_owned());
                    args.push(explicit.display().to_string());
                }
            } else {
                for xml in sorted_xml_files(&target.join("junit")) {
                    args.push("--junit".to_owned());
                    args.push(xml.display().to_string());
                }
            }
        }

        let tripped = self
            .build_just_command(&args, &[])
            .status()
            .is_ok_and(|s| !s.success());
        tripped.then(|| format!("circuit breaker tripped after {step}"))
    }

    fn run_timed(
        &self,
        step: &str,
        prefix: Option<&str>,
        args: &[String],
        extra_env: &[(&str, &str)],
        stderr_log: Option<&Path>,
    ) -> Result<(i32, u64), FatalGateError> {
        let start = Instant::now();
        let started_epoch = jiff::Timestamp::now().as_second();
        let cg_dir = self
            .timing_file
            .is_some()
            .then(resolve_cgroup_dir)
            .flatten();
        let cg_before = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
        self.emit_line(
            prefix,
            &format!("Gate step {step}: started at {}", Self::utc_now()),
        );
        let cmd = self.build_just_command(args, extra_env);
        let status = self.spawn_and_wait(cmd, prefix, stderr_log)?;
        let elapsed = start.elapsed().as_secs();
        let ended_epoch = jiff::Timestamp::now().as_second();
        self.emit_line(
            prefix,
            &format!(
                "Gate step {step}: ended at {} after {elapsed} s, exit status {status}",
                Self::utc_now()
            ),
        );
        if self.timing_file.is_some() {
            let cg_after = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
            let cg_json = format_step_cgroup(cg_before, cg_after);
            self.append_timing(step, elapsed, status, started_epoch, ended_epoch, &cg_json);
        }
        Ok((status, elapsed))
    }

    fn execute_suite(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let step_name = request.node.name.as_str();
        let (suite_name, junit_rel) = if step_name == "t2-suite" {
            ("t2", "target/nextest/t2/junit.xml")
        } else {
            ("pre-merge", "target/nextest/ci/junit.xml")
        };
        if self.run_mode.is_planned() {
            let rust_crates = self.rust_crates_for_suite(request);
            return self.execute_suite_chunked(
                request,
                step_name,
                suite_name,
                junit_rel,
                &rust_crates,
            );
        }

        self.clear_evidence(step_name);
        let ev_dir = self.allocate_evidence_dir(step_name, None);
        let log_path = self.root.join(format!("target/t2-logs/{step_name}.log"));
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let suite_args = suite_command_args(request, suite_name);
        let docs_site_prebuilt = self
            .root
            .join("target/docs-site/build/sitemap.xml")
            .is_file();
        let extra_env_owned =
            self.unplanned_suite_env(step_name, &ev_dir, &suite_args, docs_site_prebuilt);
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();

        let start = Instant::now();
        let started_epoch = jiff::Timestamp::now().as_second();
        let cg_dir = self
            .timing_file
            .is_some()
            .then(resolve_cgroup_dir)
            .flatten();
        let cg_before = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
        self.emit_line(
            None,
            &format!("Gate step {step_name}: started at {}", Self::utc_now()),
        );
        let nextest_status = self.spawn_and_wait(
            self.build_just_command(&suite_args, &extra_env),
            None,
            log_opt,
        )?;
        let (mut status, audit_failed) =
            self.maybe_run_features_audit(step_name, nextest_status, log_opt)?;
        let (c4_rc, c4_failed_junits) = self.run_t2_c4_recipes(step_name)?;
        if c4_rc != 0 && status == 0 {
            status = c4_rc;
        }
        let elapsed = start.elapsed().as_secs();
        let ended_epoch = jiff::Timestamp::now().as_second();
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: ended at {} after {elapsed} s, exit status {status}",
                Self::utc_now()
            ),
        );
        if self.timing_file.is_some() {
            let cg_after = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
            let cg_json = format_step_cgroup(cg_before, cg_after);
            self.append_timing(
                step_name,
                elapsed,
                status,
                started_epoch,
                ended_epoch,
                &cg_json,
            );
        }
        if self.interrupted() {
            return Ok(interrupted_result(status, elapsed, log_opt, true));
        }
        self.finalize_unplanned_suite(
            request,
            step_name,
            junit_rel,
            &ev_dir,
            log_opt,
            status,
            nextest_status,
            audit_failed,
            elapsed,
            docs_site_prebuilt,
            &c4_failed_junits,
        )
    }

    fn unplanned_suite_env(
        &self,
        step_name: &str,
        ev_dir: &str,
        suite_args: &[String],
        docs_site_prebuilt: bool,
    ) -> Vec<(&'static str, String)> {
        let docs_counts_dir = self.root.join("target/docs-samples-counts");
        let _ = std::fs::create_dir_all(&docs_counts_dir);
        let docs_run_id = format!(
            "gate-{}-{}-{step_name}",
            jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ"),
            std::process::id()
        );
        let mut env = vec![
            ("GOODFETCH_EVIDENCE_DIR", ev_dir.to_owned()),
            ("GOODFETCH_EVIDENCE_STEP", step_name.to_owned()),
            ("GOODFETCH_DOCS_AXE_SEPARATE", "1".to_owned()),
            ("GOODFETCH_DOCS_LINKS_SEPARATE", "1".to_owned()),
            (
                "GOODFETCH_DOCS_SAMPLES_COUNTS_DIR",
                docs_counts_dir.display().to_string(),
            ),
            ("GOODFETCH_DOCS_SAMPLES_RUN_ID", docs_run_id),
            (
                "GOODFETCH_DOCS_SAMPLES_EXPECTED_PRODUCTS",
                expected_docs_products(suite_args).to_owned(),
            ),
        ];
        env.push((
            "GOODFETCH_DOCS_SITE_PREBUILT",
            if docs_site_prebuilt { "1" } else { "0" }.to_owned(),
        ));
        if step_name == "t2-suite" {
            env.push(("GOODFETCH_TEST_KEEP_GOING", "1".to_owned()));
            self.t2_flags.append_t2_env_static(&mut env);
        }
        env
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for unplanned suite step outcomes"
    )]
    fn finalize_unplanned_suite(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        junit_rel: &str,
        ev_dir: &str,
        log_opt: Option<&Path>,
        mut status: i32,
        nextest_status: i32,
        audit_failed: bool,
        elapsed: u64,
        docs_site_prebuilt: bool,
        c4_failed_junits: &[&'static str],
    ) -> Result<RawExecutionResult, FatalGateError> {
        let step_evidence_dirs = vec![ev_dir.to_owned()];
        let raw_exit = status;
        let manifest_missing = !self.require_evidence_manifest(step_name, ev_dir);
        if manifest_missing && status == 0 {
            status = 1;
        }
        let dirty_tree = !self.check_worktree_clean(step_name);
        if dirty_tree && status == 0 {
            status = 1;
        }
        let inv_failed = !manifest_missing
            && !dirty_tree
            && !self.inventory_check(
                step_name,
                request.plan_members_raw.as_deref(),
                &step_evidence_dirs,
                Some(docs_site_prebuilt),
            );
        if inv_failed && status == 0 {
            status = 1;
        }
        let mut record_status = if status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        if step_name == "t2-suite" && !manifest_missing && !dirty_tree {
            let outcome = self.evaluate_t2_ratchet(
                step_name,
                status,
                Some(&self.root.join(ev_dir)),
                inv_failed,
            )?;
            record_status = ratchet_to_record_status(outcome);
        }
        let (halt_kind, breaker_reason) = self.resolve_step_halt(
            step_name,
            raw_exit,
            record_status,
            dirty_tree,
            log_opt,
            &step_evidence_dirs,
        );
        if halt_kind == HaltKind::CircuitBreaker {
            record_status = RecordStatus::Fail;
        }
        if step_name == "t2-suite" {
            self.capture_t2_smoke_evidence(
                record_status,
                false,
                halt_kind.is_halted(),
                inv_failed,
                &step_evidence_dirs,
            );
        }
        let effective_status = effective_exit(record_status, status);
        let faults = SuiteFaults {
            audit_failed,
            compile_failed: false,
            inventory_failed: inv_failed,
        };
        let mut evidence = suite_record_evidence(
            &self.root,
            junit_rel,
            record_status,
            nextest_status,
            faults,
            halt_kind.is_halted(),
            &step_evidence_dirs,
        );
        if record_status != RecordStatus::Pass && !faults.audit_failed && !faults.inventory_failed {
            for c4_junit in c4_failed_junits {
                evidence.push("--junit".to_owned());
                evidence.push((*c4_junit).to_owned());
            }
        }
        Ok(RawExecutionResult {
            raw_exit_status: raw_exit,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(effective_status, record_status, halt_kind.is_halted()),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halt_kind,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: true,
            interrupted: false,
        })
    }

    fn resolve_step_halt(
        &self,
        step_name: &str,
        raw_exit: i32,
        record_status: RecordStatus,
        dirty_tree: bool,
        log_opt: Option<&Path>,
        step_evidence_dirs: &[String],
    ) -> (HaltKind, Option<String>) {
        if dirty_tree {
            let reason = self
                .is_dirty_halted()
                .unwrap_or_else(|| format!("worktree dirtied by {step_name}"));
            return (HaltKind::DirtyWorktree, Some(reason));
        }
        if record_status != RecordStatus::Pass
            && self.fail_fast
            && let Some(reason) = self.check_t2_circuit_breaker(
                step_name,
                raw_exit,
                log_opt,
                None,
                step_evidence_dirs,
            )
        {
            return (HaltKind::CircuitBreaker, Some(reason));
        }
        (HaltKind::None, None)
    }

    fn is_rust_crate(&self, member: &str) -> bool {
        if member.starts_with("nextest:") {
            return true;
        }
        member != "-"
            && !member.contains('/')
            && !member.starts_with(':')
            && !member.contains(':')
            && !self.root.join(member).join("package.json").is_file()
            && !self.root.join(member).join("pyproject.toml").is_file()
            && !self.root.join(member).is_file()
    }

    fn rust_crates_for_suite(&self, request: &StepExecutionRequest) -> Vec<String> {
        let members: &[String] = if request.action == StepAction::Part {
            &request.members
        } else {
            &request.all_plan_members
        };
        members
            .iter()
            .filter(|m| self.is_rust_crate(m))
            .cloned()
            .collect()
    }

    fn non_rust_scope_for_suite(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
    ) -> NonRustScope {
        // Under owner decision `P12` (`N7`, spec `#4342` / `#4345`), `Form::T2`
        // `Part` runs scope non-Rust execution to planned non-Rust members
        // only (passing the head's order seed without `--shuffled-all` widening
        // to untouched packages). Full `Action::Run`, `Form::All` (`T3`),
        // `Batch`, `Changed`, and `Release` keep full-workspace `--shuffled-all`.
        if step_name != "t2-suite"
            || self.form != Form::T2
            || self.layer == "release"
            || request.action != StepAction::Part
        {
            return NonRustScope::ShuffledAll;
        }
        let mut vitest = Vec::new();
        let mut playwright = Vec::new();
        let mut pytest = Vec::new();
        for member in &request.members {
            if member == "-" || self.is_rust_crate(member) {
                continue;
            }
            if member.starts_with("ts:") {
                vitest.push(member.clone());
                playwright.push(member.clone());
            } else if member.starts_with("vitest:") {
                vitest.push(member.clone());
            } else if member.starts_with("playwright:") {
                playwright.push(member.clone());
            } else if member.starts_with("pytest:") {
                pytest.push(member.clone());
            } else {
                let path = self.root.join(member);
                let has_pkg = path.join("package.json").is_file();
                let has_py = path.join("pyproject.toml").is_file();
                if has_pkg || has_py {
                    if has_pkg {
                        vitest.push(member.clone());
                        playwright.push(member.clone());
                    }
                    if has_py {
                        pytest.push(member.clone());
                    }
                } else if member.ends_with(".spec.ts") {
                    playwright.push(member.clone());
                } else if Path::new(member)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
                {
                    pytest.push(member.clone());
                } else if path.is_file() {
                    vitest.push(member.clone());
                } else {
                    vitest.push(member.clone());
                    playwright.push(member.clone());
                    pytest.push(member.clone());
                }
            }
        }
        if !self.t2_flags.t2_playwright {
            playwright.clear();
        }
        if !self.t2_flags.mcp_conformance_t2 {
            vitest.retain(|m| m != "conformance/mcp" && !m.starts_with("conformance/mcp/"));
            pytest.retain(|m| m != "conformance/mcp/python" && !m.starts_with("conformance/mcp/"));
        }
        NonRustScope::Members {
            vitest,
            playwright,
            pytest,
        }
    }

    fn maybe_run_features_audit(
        &self,
        step_name: &str,
        nextest_status: i32,
        log_opt: Option<&Path>,
    ) -> Result<(i32, bool), FatalGateError> {
        if step_name == "pre-merge"
            && (nextest_status == 0 || nextest_status == 100)
            && !self.interrupted()
        {
            let audit_status = self.spawn_and_wait(
                self.build_just_command(&["features-audit".to_owned()], &[]),
                None,
                log_opt,
            )?;
            if audit_status != 0 {
                return Ok((audit_status, true));
            }
        }
        Ok((nextest_status, false))
    }

    fn interrupted(&self) -> bool {
        self.active_groups.is_terminating() || STOP_SIGNAL.load(Ordering::SeqCst) != 0
    }

    fn ensure_docs_samples_extracted(
        &self,
        step_name: &str,
        target: &Path,
        start: Instant,
        started_epoch: i64,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        if self
            .root
            .join("target/docs-samples/manifest.json")
            .is_file()
            || self.interrupted()
        {
            return Ok(None);
        }
        let extract_log = target.join(format!("t2-logs/{step_name}-docs-samples-extract.log"));
        let (extract_status, _) = self.run_timed(
            &format!("{step_name}-docs-samples-extract"),
            None,
            &["_docs-samples-extract".to_owned()],
            &[],
            Some(&extract_log),
        )?;
        if self.interrupted() {
            return Ok(Some(interrupted_result(
                extract_status,
                start.elapsed().as_secs(),
                Some(&extract_log),
                true,
            )));
        }
        if extract_status != 0 {
            let elapsed = start.elapsed().as_secs();
            let ended_epoch = jiff::Timestamp::now().as_second();
            self.emit_line(
                None,
                &format!(
                    "Gate step {step_name}: ended at {} after {elapsed} s, exit status {extract_status}",
                    Self::utc_now()
                ),
            );
            self.append_timing(
                step_name,
                elapsed,
                extract_status,
                started_epoch,
                ended_epoch,
                "null",
            );
            return Ok(Some(RawExecutionResult {
                raw_exit_status: extract_status,
                effective_status: extract_status,
                record_status: RecordStatus::Fail,
                elapsed_secs: elapsed,
                failure_class: classify_failure(extract_status, RecordStatus::Fail, false),
                log_path: Some(extract_log),
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            }));
        }
        Ok(None)
    }

    fn prepare_nextest_metadata(
        &self,
        step_name: &str,
        metadata_dir: &Path,
    ) -> Result<i32, FatalGateError> {
        let nextest_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
        let rel_dir = metadata_dir
            .strip_prefix(&self.root)
            .unwrap_or(metadata_dir)
            .display()
            .to_string();
        let prep_args = vec![
            "_test-nextest-prepare".to_owned(),
            nextest_profile.to_owned(),
            rel_dir,
        ];
        let (prep_status, _) = self.run_timed(
            &format!("{step_name}-nextest-prepare"),
            None,
            &prep_args,
            &[],
            None,
        )?;
        Ok(prep_status)
    }

    fn hoist_chunked_setup(
        &self,
        step_name: &str,
        quarantine_file: &Path,
        metadata_dir: &Path,
    ) -> Result<i32, FatalGateError> {
        let mut tool_args = vec!["_test-tools".to_owned()];
        if let Ok(engine) = std::env::var("GOODFETCH_TEST_ENGINE")
            && !engine.is_empty()
        {
            tool_args.push("--engine".to_owned());
            tool_args.push(engine);
        }
        let (tools_status, _) = self.run_timed(
            &format!("{step_name}-test-tools"),
            None,
            &tool_args,
            &[],
            None,
        )?;
        if self.interrupted() || tools_status != 0 {
            return Ok(tools_status);
        }
        let start = Instant::now();
        let started_epoch = jiff::Timestamp::now().as_second();
        let cg_dir = self
            .timing_file
            .is_some()
            .then(resolve_cgroup_dir)
            .flatten();
        let cg_before = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
        let quarantine_label = format!("{step_name}-quarantine-exclude");
        self.emit_line(
            None,
            &format!(
                "Gate step {quarantine_label}: started at {}",
                Self::utc_now()
            ),
        );
        let output = self
            .build_just_command(&["_quarantine-exclude".to_owned()], &[])
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_quarantine-exclude`: {err}"),
            })?;
        let quarantine_status = output.status.code().unwrap_or(1);
        if quarantine_status == 0 {
            let _ = std::fs::write(quarantine_file, &output.stdout);
        } else if !output.stderr.is_empty() {
            output::error(&String::from_utf8_lossy(&output.stderr));
        }
        let elapsed = start.elapsed().as_secs();
        let ended_epoch = jiff::Timestamp::now().as_second();
        self.emit_line(
            None,
            &format!(
                "Gate step {quarantine_label}: ended at {} after {elapsed} s, exit status {quarantine_status}",
                Self::utc_now()
            ),
        );
        if self.timing_file.is_some() {
            let cg_after = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
            let cg_json = format_step_cgroup(cg_before, cg_after);
            self.append_timing(
                step_name,
                elapsed,
                quarantine_status,
                started_epoch,
                ended_epoch,
                &cg_json,
            );
        }
        if self.interrupted() || quarantine_status != 0 {
            return Ok(quarantine_status);
        }
        self.prepare_nextest_metadata(step_name, metadata_dir)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal post-chunk doctest and unreferenced-snapshot check runner"
    )]
    fn run_post_chunk_rust_checks(
        &self,
        step_name: &str,
        rust_crates: &[String],
        doctest_crates: &[String],
        run_doctests: bool,
        run_unreferenced: bool,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        if run_doctests
            && !state.halt_kind.is_halted()
            && state.overall == 0
            && !doctest_crates.is_empty()
            && !self.interrupted()
        {
            self.run_doctests_with_l2(step_name, doctest_crates, paths, state, l1_state)?;
        }
        if run_unreferenced
            && step_name == "pre-merge"
            && !state.halt_kind.is_halted()
            && state.overall == 0
            && !rust_crates.is_empty()
            && !self.interrupted()
        {
            let mut unref_args = vec![
                "_test-unreferenced-snapshots".to_owned(),
                paths.quarantine_file.display().to_string(),
                "target/t2-references".to_owned(),
            ];
            unref_args.extend(rust_crates.iter().cloned());
            let mut unref_env_owned = Vec::new();
            let cargo_meta = paths.t2_metadata_dir.join("cargo-metadata.json");
            if cargo_meta.is_file() {
                unref_env_owned.push((
                    "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA".to_owned(),
                    cargo_meta.display().to_string(),
                ));
            }
            let unref_env: Vec<(&str, &str)> = unref_env_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let (unref_status, _) = self.run_timed(
                &format!("{step_name}-unreferenced-snapshots"),
                None,
                &unref_args,
                &unref_env,
                None,
            )?;
            if unref_status != 0 {
                append_non_junit_failure(
                    &target,
                    &format!("unreferenced-snapshots:{unref_status}"),
                );
                state.suite_compile_failed = true;
                state.overall = unref_status;
                if state.raw_overall == 0 {
                    state.raw_overall = unref_status;
                }
            }
        }
        Ok(())
    }

    fn plan_doctests_l2(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        doctest_crates: &[String],
        l1_state: &mut SuiteL1State,
    ) -> (Vec<String>, Vec<DoctestL2Plan>) {
        let mut fresh = Vec::new();
        let mut resumed = Vec::new();
        let Ok(guard) = self.subblock.lock() else {
            return (doctest_crates.to_vec(), resumed);
        };
        let Some(session) = guard.as_ref() else {
            return (doctest_crates.to_vec(), resumed);
        };
        for krate in doctest_crates {
            match session.plan_l2_rustdoc(step_name, suite, nextest_profile, krate) {
                Ok(L2Plan::Complete {
                    l1_promotion_allowed,
                    earliest_at,
                    ..
                }) => {
                    self.emit_line(
                        None,
                        &format!(
                            "Gate step {step_name}: resumed L2 sub-block rustdoc:{krate} (complete from prior journal)"
                        ),
                    );
                    if l1_promotion_allowed {
                        l1_state.ran_rustdoc_crates.push(krate.clone());
                        l1_state
                            .reused_rustdoc_ats
                            .entry(krate.clone())
                            .and_modify(|ts| *ts = (*ts).min(earliest_at))
                            .or_insert(earliest_at);
                    }
                }
                Ok(L2Plan::Resume(plan)) => {
                    resumed.push(DoctestL2Plan {
                        krate: krate.clone(),
                        passed_count: plan.passed_count,
                        remaining_count: plan.remaining_count,
                        filter_plan: plan.filter_plan,
                    });
                }
                Ok(L2Plan::RunFresh) | Err(_) => fresh.push(krate.clone()),
            }
        }
        (fresh, resumed)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "running a resumed rustdoc crate needs step coordinates, crate name, filter plan, base env, and shared state"
    )]
    fn run_resumed_doctest_crate(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        (passed_count, remaining_count, filter_plan): (
            usize,
            usize,
            &super::journal::ResumeFilterPlan,
        ),
        base_env: &[(&str, &str)],
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<bool, FatalGateError> {
        let target = self.root.join("target");
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: resuming L2 sub-block rustdoc:{krate} ({passed_count} passed, running {remaining_count} remaining)"
            ),
        );
        let batch_dir = target.join(format!("t2-l2-filters/rustdoc-{}", krate.replace('/', "_")));
        let Ok(invocations) =
            materialize_filter_invocations(JournalRunner::Rustdoc, filter_plan, &batch_dir)
        else {
            return Ok(false);
        };
        let mut crate_failed = false;
        let mut l1_allowed = true;
        let mut earliest_at: Option<u64> = None;
        for (idx, extra) in invocations.iter().enumerate() {
            if self.interrupted() {
                break;
            }
            let doc_log = target.join(format!(
                "t2-logs/{step_name}-doctests-{}-b{idx}.log",
                krate.replace('/', "_")
            ));
            let doc_args = vec!["_test-doctests".to_owned(), krate.to_owned()];
            let mut env_pairs: Vec<(&str, &str)> = base_env.to_vec();
            for (k, v) in extra {
                env_pairs.push((k.as_str(), v.as_str()));
            }
            let (doc_status, _) = self.run_timed(
                &format!("{step_name}-doctests-{krate}"),
                None,
                &doc_args,
                &env_pairs,
                Some(&doc_log),
            )?;
            let interrupted = self.interrupted();
            let log_text = std::fs::read_to_string(&doc_log).unwrap_or_default();
            if !log_text.is_empty()
                && let Ok(guard) = self.subblock.lock()
                && let Some(session) = guard.as_ref()
                && let Ok(Some(rep)) = session.record_rustdoc_journal_from_log(
                    step_name,
                    suite,
                    nextest_profile,
                    krate,
                    &log_text,
                    doc_status,
                    interrupted,
                    SubblockSession::current_unix_secs(),
                )
            {
                earliest_at = Some(earliest_at.map_or(rep.earliest_at, |t| t.min(rep.earliest_at)));
                if !rep.l1_promotion_allowed {
                    l1_allowed = false;
                }
            }
            if interrupted {
                return Ok(true);
            }
            if doc_status != 0 {
                if step_name == "t2-suite"
                    && let Some(retried_ok) = self.maybe_retry_isolated_rustdoc(
                        step_name,
                        suite,
                        nextest_profile,
                        std::slice::from_ref(&krate.to_owned()),
                        &log_text,
                        base_env,
                        state,
                    )?
                {
                    l1_allowed = false;
                    if retried_ok {
                        continue;
                    }
                }
                crate_failed = true;
                record_doctest_failure(&target, doc_status, state);
                break;
            }
        }
        if !crate_failed && l1_allowed {
            l1_state.ran_rustdoc_crates.push(krate.to_owned());
            if let Some(at) = earliest_at {
                l1_state
                    .reused_rustdoc_ats
                    .entry(krate.to_owned())
                    .and_modify(|ts| *ts = (*ts).min(at))
                    .or_insert(at);
            }
        }
        Ok(true)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "retrying isolated rustdoc failures needs step coordinates, crates, log text, base env, and shared suite state"
    )]
    fn maybe_retry_isolated_rustdoc(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        crates: &[String],
        log_text: &str,
        base_env: &[(&str, &str)],
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<bool>, FatalGateError> {
        if step_name != "t2-suite" || log_text.is_empty() {
            return Ok(None);
        }
        let retries = {
            let Ok(guard) = self.subblock.lock() else {
                return Ok(None);
            };
            let Some(session) = guard.as_ref() else {
                return Ok(None);
            };
            match session.inspect_rustdoc_isolated_retries(
                step_name,
                suite,
                nextest_profile,
                crates,
                log_text,
                &state.retried_subblocks,
            ) {
                Ok(Some(plans)) => plans,
                Ok(None) | Err(_) => return Ok(None),
            }
        };
        if !try_reserve_retry_budget_for_plans(&state.isolated_retry_budget, &retries) {
            return Ok(None);
        }
        let target = self.root.join("target");
        let mut all_passed = true;
        for (krate, plan) in &retries {
            state.retried_subblocks.insert(format!("rustdoc:{krate}"));
            let test_list = plan.new_failures.join(", ");
            output::error(&format!(
                "t2-suite: isolated new-failure ({} test(s)) in rustdoc:{krate} [{test_list}]; retrying 1x via L2 filter",
                plan.new_failures.len()
            ));
            let batch_dir = target.join(format!(
                "t2-l2-filters/retry-rustdoc-{}",
                krate.replace('/', "_")
            ));
            let Ok(invocations) = materialize_filter_invocations(
                JournalRunner::Rustdoc,
                &plan.filter_plan,
                &batch_dir,
            ) else {
                all_passed = false;
                continue;
            };
            let mut crate_passed = true;
            for (idx, extra) in invocations.iter().enumerate() {
                if self.interrupted() {
                    return Ok(Some(false));
                }
                let retry_log = target.join(format!(
                    "t2-logs/{step_name}-doctests-retry-{}-b{idx}.log",
                    krate.replace('/', "_")
                ));
                let doc_args = vec!["_test-doctests".to_owned(), krate.clone()];
                let mut env_pairs: Vec<(&str, &str)> = base_env.to_vec();
                for (k, v) in extra {
                    env_pairs.push((k.as_str(), v.as_str()));
                }
                let (retry_status, _) = self.run_timed(
                    &format!("{step_name}-doctests-retry-{krate}"),
                    None,
                    &doc_args,
                    &env_pairs,
                    Some(&retry_log),
                )?;
                let interrupted = self.interrupted();
                if let Ok(retry_text) = std::fs::read_to_string(&retry_log)
                    && let Ok(guard) = self.subblock.lock()
                    && let Some(session) = guard.as_ref()
                {
                    let _ = session.record_rustdoc_journal_from_log(
                        step_name,
                        suite,
                        nextest_profile,
                        krate,
                        &retry_text,
                        retry_status,
                        interrupted,
                        SubblockSession::current_unix_secs(),
                    );
                }
                if interrupted || retry_status != 0 {
                    crate_passed = false;
                    break;
                }
            }
            if crate_passed {
                output::error(&format!(
                    "t2-suite: 1x targeted retry PASSED for rustdoc:{krate} [{test_list}] (logged as flaky-candidate in resume-audit.tsv; L1 cache promotion blocked)"
                ));
            } else {
                output::error(&format!(
                    "t2-suite: 1x targeted retry FAILED (stayed red) for rustdoc:{krate} [{test_list}]; failing immediately"
                ));
                all_passed = false;
            }
        }
        Ok(Some(all_passed))
    }

    fn run_doctests_with_l2(
        &self,
        step_name: &str,
        doctest_crates: &[String],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
        let tools_str = paths.tools_manifest.display().to_string();
        let counts_str = paths.docs_counts_dir.display().to_string();
        let base_env = [
            ("GOODFETCH_TEST_TOOLS", tools_str.as_str()),
            ("GOODFETCH_DOCS_SAMPLES_COUNTS_DIR", counts_str.as_str()),
            ("GOODFETCH_DOCS_SAMPLES_RUN_ID", paths.docs_run_id),
        ];

        let (mut fresh_crates, resumed_plans) =
            self.plan_doctests_l2(step_name, suite, nextest_profile, doctest_crates, l1_state);
        for plan in resumed_plans {
            if self.interrupted() || state.halt_kind.is_halted() {
                break;
            }
            if !self.run_resumed_doctest_crate(
                step_name,
                suite,
                nextest_profile,
                &plan.krate,
                (plan.passed_count, plan.remaining_count, &plan.filter_plan),
                &base_env,
                state,
                l1_state,
            )? {
                fresh_crates.push(plan.krate);
            }
        }

        if fresh_crates.is_empty()
            || state.halt_kind.is_halted()
            || state.overall != 0
            || self.interrupted()
        {
            return Ok(());
        }
        let doc_log = target.join(format!("t2-logs/{step_name}-doctests.log"));
        let mut doc_args = vec!["_test-doctests".to_owned()];
        doc_args.extend(fresh_crates.iter().cloned());
        let (doc_status, _) = self.run_timed(
            &format!("{step_name}-doctests"),
            None,
            &doc_args,
            &base_env,
            Some(&doc_log),
        )?;
        let interrupted = self.interrupted();
        let log_text = std::fs::read_to_string(&doc_log).unwrap_or_default();
        if (doc_status != 0 || interrupted)
            && !log_text.is_empty()
            && let Ok(guard) = self.subblock.lock()
            && let Some(session) = guard.as_ref()
        {
            let now = SubblockSession::current_unix_secs();
            for krate in &fresh_crates {
                let _ = session.record_rustdoc_journal_from_log(
                    step_name,
                    suite,
                    nextest_profile,
                    krate,
                    &log_text,
                    doc_status,
                    interrupted,
                    now,
                );
            }
        }
        if interrupted {
            return Ok(());
        }
        if doc_status != 0 {
            if step_name == "t2-suite"
                && self
                    .maybe_retry_isolated_rustdoc(
                        step_name,
                        suite,
                        nextest_profile,
                        &fresh_crates,
                        &log_text,
                        &base_env,
                        state,
                    )?
                    .unwrap_or(false)
            {
                // Promote only clean sibling crates; retried crates or crates with any Fail stay blocked from L1.
                l1_state.ran_rustdoc_crates.extend(clean_rustdoc_siblings(
                    fresh_crates,
                    &log_text,
                    &state.retried_subblocks,
                ));
                return Ok(());
            }
            record_doctest_failure(&target, doc_status, state);
        } else {
            l1_state.ran_rustdoc_crates.extend(fresh_crates);
        }
        Ok(())
    }

    fn record_nextest_chunk_journal_attempt(
        &self,
        step_name: &str,
        chunk_crates: &[String],
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
        refs_file: Option<&Path>,
    ) {
        if chunk_crates.is_empty() {
            return;
        }
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
        let test_records_dir = self.root.join("target/test-records");
        let records_opt = (step_name == "pre-merge" && test_records_dir.is_dir())
            .then_some(test_records_dir.as_path());
        if let Ok(guard) = self.subblock.lock()
            && let Some(session) = guard.as_ref()
            && let Err(err) = session.record_nextest_chunk_journal(
                step_name,
                suite,
                nextest_profile,
                chunk_crates,
                xml_path,
                exit_status,
                interrupted,
                refs_file,
                records_opt,
                SubblockSession::current_unix_secs(),
            )
        {
            output::error(&format!(
                "warning: failed recording Level 2 nextest journal for {step_name}: {err:#}"
            ));
        }
    }

    fn plan_l2_nextest_crates(
        &self,
        step_name: &str,
        rust_crates: &[String],
        partial_crate_binaries: &BTreeMap<String, Vec<String>>,
        paths: &ChunkedPaths<'_>,
    ) -> Option<Vec<(String, L2Plan)>> {
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
        let guard = self.subblock.lock().ok()?;
        let session = guard.as_ref()?;
        let crates_with_journal: BTreeSet<&str> = rust_crates
            .iter()
            .filter(|krate| !partial_crate_binaries.contains_key(krate.as_str()))
            .filter(|krate| {
                let spec = session.spec_for(
                    step_name,
                    SubblockKind::Nextest {
                        krate: (*krate).clone(),
                        binary: None,
                    },
                    suite,
                    Some(nextest_profile),
                );
                session
                    .load_valid_prior_journal(&spec, JournalRunner::Nextest)
                    .ok()
                    .flatten()
                    .is_some()
            })
            .map(String::as_str)
            .collect();
        if crates_with_journal.is_empty() {
            return None;
        }
        let mut prebuilt_env = Vec::new();
        append_prebuilt_nextest_env(
            paths.t2_metadata_dir,
            self.head_oid.as_deref(),
            Some(nextest_profile),
            &mut prebuilt_env,
        );
        let prebuilt_refs: Vec<(&str, &str)> = prebuilt_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let listing = match session.list_expected_for_runner(
            Runner::Nextest,
            step_name,
            Some(nextest_profile),
            &prebuilt_refs,
        ) {
            Ok(l) => l,
            Err(err) => {
                output::error(&format!(
                    "warning: Level 2 nextest listing unavailable for {step_name} ({err:#}); running fresh"
                ));
                return None;
            }
        };
        let mut plans = Vec::with_capacity(rust_crates.len());
        for krate in rust_crates {
            if !crates_with_journal.contains(krate.as_str()) {
                plans.push((krate.clone(), L2Plan::RunFresh));
                continue;
            }
            let spec = session.spec_for(
                step_name,
                SubblockKind::Nextest {
                    krate: krate.clone(),
                    binary: None,
                },
                suite,
                Some(nextest_profile),
            );
            let filter_dir = self
                .root
                .join("target/t2-l2-filters")
                .join(format!("nextest-{}", krate.replace('/', "_")));
            let plan = session
                .plan_l2_for_subblock(
                    spec,
                    JournalRunner::Nextest,
                    &listing,
                    Some(krate.as_str()),
                    Some(krate.as_str()),
                    &[],
                    &filter_dir,
                )
                .unwrap_or(L2Plan::RunFresh);
            plans.push((krate.clone(), plan));
        }
        Some(plans)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "L2 nextest crate partitioner needs step coordinates, crate list, chunk flags, extra env, paths, and shared state"
    )]
    fn run_l2_resumed_nextest_crates(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        rust_crates: &[String],
        chunked_rust: bool,
        capture_insta_refs: bool,
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(Vec<String>, BTreeSet<String>), FatalGateError> {
        let Some(plans) = self.plan_l2_nextest_crates(
            step_name,
            rust_crates,
            &l1_state.partial_crate_binaries,
            paths,
        ) else {
            return Ok((rust_crates.to_vec(), BTreeSet::new()));
        };
        let mut fresh_crates = Vec::new();
        let mut l2_handled = BTreeSet::new();
        for (krate, plan) in plans {
            if state.halt_kind.is_halted()
                || (state.suite_compile_failed && self.fail_fast)
                || self.interrupted()
            {
                continue;
            }
            match plan {
                L2Plan::RunFresh => fresh_crates.push(krate),
                L2Plan::Complete {
                    jkey, content_key, ..
                } => {
                    l2_handled.insert(krate.clone());
                    self.materialize_completed_l2_nextest(
                        step_name,
                        &krate,
                        &jkey,
                        &content_key,
                        capture_insta_refs,
                        paths,
                        l1_state,
                    )?;
                }
                L2Plan::Resume(plan) => {
                    l2_handled.insert(krate.clone());
                    self.execute_l2_resumed_nextest_crate(
                        step_name,
                        suite_name,
                        junit_rel,
                        &krate,
                        &plan,
                        (chunked_rust, capture_insta_refs),
                        extra_env,
                        paths,
                        state,
                        l1_state,
                    )?;
                }
            }
        }
        Ok((fresh_crates, l2_handled))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "materializing a completed L2 nextest journal needs step, crate, journal coordinates, insta-ref flag, paths, and L1 state"
    )]
    fn materialize_completed_l2_nextest(
        &self,
        step_name: &str,
        krate: &str,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
        capture_insta_refs: bool,
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let slug = format!("resumed-nextest-{}", krate.replace('/', "_"));
        let ev_rel = self.next_evidence_dir_rel(step_name, Some(&slug));
        let ev_abs = self.root.join(&ev_rel);
        let refs_out = capture_insta_refs.then(|| {
            paths
                .t2_refs_dir
                .join(format!("resumed-{}.txt", krate.replace('/', "_")))
        });
        let test_records_out =
            (step_name == "pre-merge").then(|| self.root.join("target/test-records"));
        let merge_report = {
            let guard = self.subblock.lock().map_err(|_| FatalGateError {
                exit_code: 1,
                message: "sub-block session lock poisoned".to_owned(),
            })?;
            let Some(session) = guard.as_ref() else {
                return Ok(());
            };
            session
                .merge_subblock_journal(
                    jkey,
                    content_key,
                    JournalRunner::Nextest,
                    &ev_abs,
                    Some(&slug),
                    Some(&slug),
                    refs_out.as_deref(),
                    test_records_out.as_deref(),
                    Some(paths.docs_counts_dir),
                )
                .map_err(|err| FatalGateError {
                    exit_code: 1,
                    message: format!(
                        "failed merging completed Level 2 journal for nextest:{krate}: {err:#}"
                    ),
                })?
        };
        if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
            dirs.push(ev_rel.clone());
        }
        if merge_report.merged_junit_path.is_file() {
            let _ = std::fs::copy(
                &merge_report.merged_junit_path,
                paths
                    .t2_junit_dir
                    .join(format!("resumed-{}.xml", krate.replace('/', "_"))),
            );
        }
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: resumed L2 sub-block nextest:{krate} (complete from prior journal)"
            ),
        );
        if merge_report.l1_promotion_allowed {
            l1_state.ran_nextest_chunks.push(RanNextestChunk {
                crates: vec![krate.to_owned()],
                only_binaries: BTreeMap::new(),
                ev_dir: ev_rel,
                refs_file: refs_out,
                reused_at: Some(merge_report.earliest_at),
            });
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "running L2 nextest batches needs step coordinates, crate/journal keys, batch env list, chunk flags, log path, and shared state"
    )]
    fn run_l2_nextest_batches(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        (spec, jkey, content_key): (
            &super::subblock_key::SubblockSpec,
            &super::journal::JournalKey,
            &super::subblock_key::ContentKey,
        ),
        invocations: &[Vec<(String, String)>],
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        log_path: &Path,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        let target = self.root.join("target");
        let krate_slug = krate.replace('/', "_");
        let test_records_dir = self.root.join("target/test-records");
        let mut last_status = 0_i32;
        let mut any_compile_error = false;
        for (idx, filter_env) in invocations.iter().enumerate() {
            if self.interrupted() {
                return Ok(None);
            }
            let attempt_label = format!("l2-{krate_slug}-b{idx}");
            let attempt_ev_rel = format!("target/t2-l2-attempts/{step_name}-{attempt_label}");
            let attempt_ev_abs = self.root.join(&attempt_ev_rel);
            let _ = std::fs::remove_dir_all(&attempt_ev_abs);
            let _ = std::fs::create_dir_all(&attempt_ev_abs);
            let _ = std::fs::remove_file(self.root.join(junit_rel));
            let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));

            let mut env_owned = build_rust_chunk_env(
                step_name,
                &attempt_label,
                &attempt_ev_rel,
                chunked_rust,
                capture_insta_refs,
                self.head_oid.as_deref(),
                extra_env,
                paths,
            );
            env_owned.push(("GOODFETCH_TEST_SKIP_DOCTESTS".to_owned(), "1".to_owned()));
            env_owned.push((
                "GOODFETCH_TEST_DEFER_UNREFERENCED".to_owned(),
                "1".to_owned(),
            ));
            env_owned.extend(filter_env.iter().cloned());
            let env_pairs: Vec<(&str, &str)> = env_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let args = vec!["test".to_owned(), suite_name.to_owned(), krate.to_owned()];
            let (batch_status, _) = self.run_timed(
                &format!("{step_name}-{attempt_label}"),
                None,
                &args,
                &env_pairs,
                Some(log_path),
            )?;
            let interrupted = self.interrupted();
            let xml_src = resolve_existing_xml(
                &attempt_ev_abs.join("nextest.xml"),
                Some(&self.root.join(junit_rel)),
            );
            let attempt_refs =
                capture_insta_refs.then(|| paths.t2_refs_dir.join(format!("{attempt_label}.txt")));
            if let Some(ref xml_path) = xml_src {
                self.record_l2_nextest_batch_attempt(
                    step_name,
                    (spec, jkey, content_key),
                    xml_path,
                    batch_status,
                    interrupted,
                    attempt_refs.as_deref(),
                    &test_records_dir,
                );
            }
            if let Some(ref p) = attempt_refs {
                let _ = std::fs::remove_file(p);
            }
            if interrupted {
                return Ok(None);
            }
            if batch_status != 0 && last_status == 0 {
                last_status = batch_status;
            }
            if batch_status != 0 && state.raw_overall == 0 {
                state.raw_overall = batch_status;
            }
            let non_junit =
                std::fs::read_to_string(target.join("non-junit-failure.txt")).unwrap_or_default();
            if !non_junit.trim().is_empty()
                || (batch_status != 0 && batch_status != 100 && xml_src.is_none())
            {
                any_compile_error = true;
            }
            if !self.check_worktree_clean(&format!("{step_name} {attempt_label}")) {
                if state.overall == 0 {
                    state.overall = if batch_status != 0 { batch_status } else { 1 };
                }
                state.halt_kind = HaltKind::DirtyWorktree;
                state.breaker_reason = self.is_dirty_halted();
                return Ok(None);
            }
        }
        Ok(Some((last_status, any_compile_error)))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recording one L2 nextest batch attempt binds step, journal keys, JUnit/side paths, and exit/interrupt flags"
    )]
    fn record_l2_nextest_batch_attempt(
        &self,
        step_name: &str,
        (spec, jkey, content_key): (
            &super::subblock_key::SubblockSpec,
            &super::journal::JournalKey,
            &super::subblock_key::ContentKey,
        ),
        xml_path: &Path,
        batch_status: i32,
        interrupted: bool,
        attempt_refs: Option<&Path>,
        test_records_dir: &Path,
    ) {
        let records_opt =
            (step_name == "pre-merge" && test_records_dir.is_dir()).then_some(test_records_dir);
        if let Ok(guard) = self.subblock.lock()
            && let Some(session) = guard.as_ref()
        {
            let _ = session.record_subblock_junit_attempt(
                spec,
                jkey,
                content_key,
                JournalRunner::Nextest,
                xml_path,
                batch_status,
                interrupted,
                AttemptSideFragments {
                    insta_refs: attempt_refs.filter(|p| p.is_file()),
                    test_records_dir: records_opt,
                    docs_samples_counts_dir: None,
                },
                SubblockSession::current_unix_secs(),
            );
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "executing a resumed L2 nextest crate runs batches, journals attempts, merges evidence, and updates ratchet/L1 state"
    )]
    fn execute_l2_resumed_nextest_crate(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        plan: &super::subblock_exec::L2ResumePlan,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        let krate_slug = krate.replace('/', "_");
        let batch_dir = target.join(format!("t2-l2-filters/nextest-{krate_slug}"));
        let invocations =
            materialize_filter_invocations(JournalRunner::Nextest, &plan.filter_plan, &batch_dir)
                .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed writing L2 filter files for nextest:{krate}: {err:#}"),
            })?;
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: resuming L2 sub-block nextest:{krate} ({} passed, running {} remaining in {} batch(es))",
                plan.passed_count,
                plan.remaining_count,
                invocations.len()
            ),
        );
        let log_path = target.join(format!("t2-logs/{step_name}-resume-{krate_slug}.log"));
        let prev_raw_overall = state.raw_overall;
        let Some((last_status, any_compile_error)) = self.run_l2_nextest_batches(
            step_name,
            suite_name,
            junit_rel,
            krate,
            (&plan.spec, &plan.jkey, &plan.content_key),
            &invocations,
            (chunked_rust, capture_insta_refs),
            extra_env,
            &log_path,
            paths,
            state,
        )?
        else {
            return Ok(());
        };
        let Some((last_status, any_compile_error)) = self.maybe_retry_resumed_nextest_crate(
            step_name,
            suite_name,
            junit_rel,
            krate,
            plan,
            (chunked_rust, capture_insta_refs),
            extra_env,
            &log_path,
            prev_raw_overall,
            (last_status, any_compile_error),
            paths,
            state,
        )?
        else {
            return Ok(());
        };
        let merged_slug = format!("resumed-nextest-{krate_slug}");
        let merged_ev_rel = self.next_evidence_dir_rel(step_name, Some(&merged_slug));
        let refs_out =
            capture_insta_refs.then(|| paths.t2_refs_dir.join(format!("resumed-{krate_slug}.txt")));
        let Some(merge_report) = self.merge_nextest_l2_evidence(
            step_name,
            krate,
            &plan.jkey,
            &plan.content_key,
            &merged_slug,
            &merged_ev_rel,
            refs_out.as_deref(),
            paths,
        )?
        else {
            return Ok(());
        };
        let merged_status = if !any_compile_error
            && last_status == 0
            && merge_report.failures == 0
            && merge_report.errors == 0
        {
            0
        } else if last_status != 0 {
            last_status
        } else {
            100
        };
        if !any_compile_error && merged_status == 0 && merge_report.l1_promotion_allowed {
            l1_state.ran_nextest_chunks.push(RanNextestChunk {
                crates: vec![krate.to_owned()],
                only_binaries: BTreeMap::new(),
                ev_dir: merged_ev_rel.clone(),
                refs_file: refs_out,
                reused_at: Some(merge_report.earliest_at),
            });
        }
        self.record_chunk_outcome(
            step_name,
            merged_status,
            &merged_ev_rel,
            &log_path,
            any_compile_error,
            false,
            paths,
            state,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "merging L2 nextest evidence into step_evidence_dirs and t2_junit_dir takes step, crate, journal keys, evidence/refs paths, and shared paths"
    )]
    fn merge_nextest_l2_evidence(
        &self,
        step_name: &str,
        krate: &str,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
        merged_slug: &str,
        merged_ev_rel: &str,
        refs_out: Option<&Path>,
        paths: &ChunkedPaths<'_>,
    ) -> Result<Option<super::journal::MergeJunitReport>, FatalGateError> {
        let test_records_out =
            (step_name == "pre-merge").then(|| self.root.join("target/test-records"));
        let merge_report = {
            let guard = self.subblock.lock().map_err(|_| FatalGateError {
                exit_code: 1,
                message: "sub-block session lock poisoned".to_owned(),
            })?;
            let Some(session) = guard.as_ref() else {
                return Ok(None);
            };
            session
                .merge_subblock_journal(
                    jkey,
                    content_key,
                    JournalRunner::Nextest,
                    &self.root.join(merged_ev_rel),
                    Some(merged_slug),
                    Some(merged_slug),
                    refs_out,
                    test_records_out.as_deref(),
                    Some(paths.docs_counts_dir),
                )
                .map_err(|err| FatalGateError {
                    exit_code: 1,
                    message: format!(
                        "failed merging resumed Level 2 journal for nextest:{krate}: {err:#}"
                    ),
                })?
        };
        if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
            dirs.push(merged_ev_rel.to_owned());
        }
        if merge_report.merged_junit_path.is_file() {
            let krate_slug = krate.replace('/', "_");
            let _ = std::fs::copy(
                &merge_report.merged_junit_path,
                paths.t2_junit_dir.join(format!("resumed-{krate_slug}.xml")),
            );
        }
        Ok(Some(merge_report))
    }

    fn prepare_suite_rust_setup(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        rust_crates: &[String],
        chunked_rust: bool,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<i32>, FatalGateError> {
        let status = if chunked_rust {
            Some(self.hoist_chunked_setup(
                step_name,
                paths.quarantine_file,
                paths.t2_metadata_dir,
            )?)
        } else if matches!(step_name, "t2-suite" | "pre-merge")
            && (!rust_crates.is_empty() || request.action == StepAction::Run)
        {
            Some(self.prepare_nextest_metadata(step_name, paths.t2_metadata_dir)?)
        } else {
            None
        };
        if let Some(code) = status {
            if self.interrupted() {
                return Ok(Some(code));
            }
            if code != 0 {
                state.suite_compile_failed = true;
                state.overall = code;
                state.raw_overall = code;
                state.halt_kind = HaltKind::CircuitBreaker;
            }
        }
        Ok(None)
    }

    fn execute_suite_chunked(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        rust_crates: &[String],
    ) -> Result<RawExecutionResult, FatalGateError> {
        let target = self.root.join("target");
        let docs_site_prebuilt = target.join("docs-site/build/sitemap.xml").is_file();
        let owned_paths = prepare_chunked_dirs(&target, step_name);
        let paths = owned_paths.as_paths();
        let l1_active = self.has_subblock_session();
        let subblock_suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
        let mut l1_state = SuiteL1State::default();
        let start = Instant::now();
        let started_epoch = jiff::Timestamp::now().as_second();
        let cg_dir = self
            .timing_file
            .is_some()
            .then(resolve_cgroup_dir)
            .flatten();
        let cg_before = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
        self.emit_line(
            None,
            &format!("Gate step {step_name}: started at {}", Self::utc_now()),
        );

        let (missing_rust_crates, missing_doctest_crates) = self.initial_suite_rust_partition(
            l1_active,
            step_name,
            subblock_suite,
            nextest_profile,
            rust_crates,
            &paths,
            &mut l1_state,
        )?;
        let all_rust_reused = !rust_crates.is_empty() && missing_rust_crates.is_empty();
        let chunked_rust =
            self.fail_fast && self.t2_chunk_size > 0 && rust_crates.len() > self.t2_chunk_size;
        let capture_insta_refs =
            step_name == "pre-merge" && (chunked_rust || (l1_active && !rust_crates.is_empty()));
        let extra_env: &[(&str, &str)] = if step_name == "t2-suite" {
            &[("GOODFETCH_TEST_KEEP_GOING", "1")]
        } else {
            &[]
        };
        if !chunked_rust
            && let Some(early) =
                self.ensure_docs_samples_extracted(step_name, &target, start, started_epoch)?
        {
            return Ok(early);
        }
        let mut state = ChunkedSuiteState::default();
        if let Some(code) = self.execute_suite_rust_phase(
            request,
            step_name,
            suite_name,
            junit_rel,
            rust_crates,
            &missing_rust_crates,
            missing_doctest_crates,
            (all_rust_reused, chunked_rust, capture_insta_refs),
            extra_env,
            &paths,
            &mut state,
            &mut l1_state,
        )? {
            return Ok(interrupted_result(
                code,
                start.elapsed().as_secs(),
                None,
                true,
            ));
        }
        let raw_non_rust_scope = self.non_rust_scope_for_suite(request, step_name);
        let non_rust_waived = self.execute_suite_non_rust_phase(
            step_name,
            suite_name,
            subblock_suite,
            nextest_profile,
            &raw_non_rust_scope,
            rust_crates,
            (l1_active, chunked_rust && !all_rust_reused),
            docs_site_prebuilt,
            extra_env,
            request.node.demand,
            &paths,
            &mut state,
            &mut l1_state,
        )?;
        self.run_t2_triggered_rust_extras(step_name, &mut state)?;
        self.finalize_chunked_suite(
            request,
            step_name,
            subblock_suite,
            nextest_profile,
            &paths,
            state,
            &l1_state,
            non_rust_waived,
            docs_site_prebuilt,
            start,
            started_epoch,
            cg_dir.as_deref(),
            cg_before,
        )
    }

    fn run_t2_c4_recipes(
        &self,
        step_name: &str,
    ) -> Result<(i32, Vec<&'static str>), FatalGateError> {
        if step_name != "t2-suite"
            || self.form != Form::T2
            || self.layer == "release"
            || self.interrupted()
        {
            return Ok((0, Vec::new()));
        }
        let tools_ready = self.root.join("target/test-tools.json").is_file();
        let extra_env: &[(&str, &str)] = if tools_ready {
            &[("GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY", "1")]
        } else {
            &[]
        };
        let mut c4_rc = 0;
        let mut failed_junits = Vec::new();
        for (enabled, recipe, junit_rel) in [
            (
                self.t2_flags.rust_browser_canary,
                "t2-browser-canary",
                "target/nextest/browser/junit.xml",
            ),
            (
                self.t2_flags.t2_docker_sinks,
                "t2-docker-sinks",
                "target/nextest/container/junit.xml",
            ),
        ] {
            if !enabled || self.interrupted() {
                continue;
            }
            let junit_abs = self.root.join(junit_rel);
            let _ = std::fs::remove_file(&junit_abs);
            let (rc, _elapsed) =
                self.run_timed(recipe, None, &[recipe.to_owned()], extra_env, None)?;
            if rc != 0 {
                if c4_rc == 0 {
                    c4_rc = rc;
                }
                if rc == 100 && junit_abs.is_file() {
                    failed_junits.push(junit_rel);
                } else {
                    let target = self.root.join("target");
                    let _ = std::fs::create_dir_all(&target);
                    if let Ok(mut file) = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(target.join("non-junit-failure.txt"))
                    {
                        let _ = writeln!(file, "{recipe}:{rc}");
                    }
                }
            }
        }
        Ok((c4_rc, failed_junits))
    }

    fn run_t2_triggered_rust_extras(
        &self,
        step_name: &str,
        state: &mut ChunkedSuiteState,
    ) -> Result<(), FatalGateError> {
        if state.halt_kind.is_halted() || (state.suite_compile_failed && self.fail_fast) {
            return Ok(());
        }
        let (c4_rc, failed_junits) = self.run_t2_c4_recipes(step_name)?;
        if c4_rc != 0 {
            if state.raw_overall == 0 {
                state.raw_overall = c4_rc;
            }
            if state.overall == 0 {
                state.overall = c4_rc;
            }
        }
        state.c4_failed_junits.extend(failed_junits);
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "helper forwards step/suite metadata, crate list, and L1 partition state"
    )]
    fn initial_suite_rust_partition(
        &self,
        l1_active: bool,
        step_name: &str,
        subblock_suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        rust_crates: &[String],
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<(Vec<String>, Vec<String>), FatalGateError> {
        if l1_active && !rust_crates.is_empty() {
            self.partition_suite_rust_subblocks(
                step_name,
                subblock_suite,
                nextest_profile,
                rust_crates,
                paths,
                l1_state,
            )
        } else {
            Ok((rust_crates.to_vec(), rust_crates.to_vec()))
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal non-Rust phase helper partitioning L1 hits and running the non-Rust DAG"
    )]
    fn execute_suite_non_rust_phase(
        &self,
        step_name: &str,
        suite_name: &str,
        subblock_suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        raw_scope: &NonRustScope,
        rust_crates: &[String],
        (l1_active, tools_already_built): (bool, bool),
        docs_site_prebuilt: bool,
        extra_env: &[(&str, &str)],
        parent_demand: ResourceDemand,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<bool, FatalGateError> {
        let non_rust_scope = if l1_active {
            self.partition_non_rust_scope(
                step_name,
                subblock_suite,
                nextest_profile,
                raw_scope,
                docs_site_prebuilt,
                paths,
                l1_state,
            )?
        } else {
            raw_scope.clone()
        };
        if !state.halt_kind.is_halted()
            && (!state.suite_compile_failed || !self.fail_fast)
            && !self.interrupted()
            && (non_rust_scope.has_runners() || !rust_crates.is_empty())
        {
            let nr = self.run_non_rust_dag(
                step_name,
                suite_name,
                &non_rust_scope,
                extra_env,
                state.doctests_failed,
                parent_demand,
                tools_already_built,
                docs_site_prebuilt,
                paths,
                Arc::clone(&l1_state.ran_non_rust),
                Arc::clone(&state.isolated_retry_budget),
            )?;
            return Ok(state.merge_non_rust(nr, self.is_dirty_halted()));
        }
        Ok(false)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal Rust phase helper orchestrating setup, chunks, doctests, and unreferenced snapshots"
    )]
    fn execute_suite_rust_phase(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        rust_crates: &[String],
        missing_rust_crates: &[String],
        missing_doctest_crates: Vec<String>,
        (all_rust_reused, chunked_rust, capture_insta_refs): (bool, bool, bool),
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<Option<i32>, FatalGateError> {
        if !all_rust_reused {
            if let Some(code) = self.prepare_suite_rust_setup(
                request,
                step_name,
                missing_rust_crates,
                chunked_rust,
                paths,
                state,
            )? {
                return Ok(Some(code));
            }
        } else if step_name == "pre-merge"
            && !paths.quarantine_file.is_file()
            && let Ok(out) = self
                .build_just_command(&["_quarantine-exclude".to_owned()], &[])
                .output()
            && out.status.success()
        {
            let _ = std::fs::write(paths.quarantine_file, &out.stdout);
        }

        let l2_handled = if !all_rust_reused && !state.halt_kind.is_halted() && !self.interrupted()
        {
            self.run_rust_chunks(
                request,
                suite_name,
                junit_rel,
                missing_rust_crates,
                chunked_rust,
                capture_insta_refs,
                extra_env,
                paths,
                state,
                l1_state,
            )?
        } else {
            BTreeSet::new()
        };

        let standalone_doctests: Vec<String> = if chunked_rust {
            missing_doctest_crates
        } else {
            let ran_fresh: Vec<String> = missing_rust_crates
                .iter()
                .filter(|k| !l2_handled.contains(k.as_str()))
                .cloned()
                .collect();
            let ran_set: BTreeSet<&str> = ran_fresh.iter().map(String::as_str).collect();
            let remaining: Vec<String> = missing_doctest_crates
                .into_iter()
                .filter(|k| !ran_set.contains(k.as_str()))
                .collect();
            if state.overall == 0 && !ran_fresh.is_empty() {
                l1_state.ran_rustdoc_crates.extend(ran_fresh);
            }
            remaining
        };
        let run_doctests =
            !standalone_doctests.is_empty() && (chunked_rust || !rust_crates.is_empty());
        if run_doctests || capture_insta_refs {
            self.run_post_chunk_rust_checks(
                step_name,
                rust_crates,
                &standalone_doctests,
                run_doctests,
                capture_insta_refs,
                paths,
                state,
                l1_state,
            )?;
        }
        Ok(None)
    }

    fn emit_step_end_and_timing(
        &self,
        step_name: &str,
        start: Instant,
        started_epoch: i64,
        exit_status: i32,
        cg_dir: Option<&Path>,
        cg_before: Option<crate::budgets::timings::CgroupSnapshot>,
    ) -> u64 {
        let elapsed = start.elapsed().as_secs();
        let ended_epoch = jiff::Timestamp::now().as_second();
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: ended at {} after {elapsed} s, exit status {exit_status}",
                Self::utc_now()
            ),
        );
        if self.timing_file.is_some() {
            let cg_after = cg_dir.and_then(sample_cgroup_snapshot);
            let cg_json = format_step_cgroup(cg_before, cg_after);
            self.append_timing(
                step_name,
                elapsed,
                exit_status,
                started_epoch,
                ended_epoch,
                &cg_json,
            );
        }
        elapsed
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal chunked suite finalizer recording timing, inventory, L1 cache, dedup, and evidence"
    )]
    fn finalize_chunked_suite(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        subblock_suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        paths: &ChunkedPaths<'_>,
        mut state: ChunkedSuiteState,
        l1_state: &SuiteL1State,
        non_rust_waived: bool,
        docs_site_prebuilt: bool,
        start: Instant,
        started_epoch: i64,
        cg_dir: Option<&Path>,
        cg_before: Option<crate::budgets::timings::CgroupSnapshot>,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let (suite_audit_failed, next_overall) = self.run_chunked_features_audit(
            step_name,
            state.halt_kind.is_halted() || state.suite_compile_failed,
            state.overall,
        )?;
        state.overall = next_overall;
        if suite_audit_failed && state.raw_overall == 0 {
            state.raw_overall = state.overall;
        }

        let ev_dirs_snapshot = paths
            .step_evidence_dirs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut inv_failed = false;
        if !state.halt_kind.is_halted()
            && !state.suite_compile_failed
            && !self.interrupted()
            && !self.inventory_check(
                step_name,
                request.plan_members_raw.as_deref(),
                &ev_dirs_snapshot,
                Some(docs_site_prebuilt),
            )
        {
            inv_failed = true;
            if state.overall == 0 {
                state.overall = 1;
            }
            if step_name == "t2-suite" {
                let _ = self.evaluate_t2_ratchet(step_name, state.overall, None, true)?;
            }
        }

        if !state.halt_kind.is_halted()
            && !state.suite_compile_failed
            && !suite_audit_failed
            && !inv_failed
            && !self.interrupted()
        {
            self.record_suite_l1_subblocks(
                step_name,
                subblock_suite,
                nextest_profile,
                docs_site_prebuilt,
                paths,
                &state,
                l1_state,
            );
        }

        let timing_exit = if state.raw_overall != 0 {
            state.raw_overall
        } else {
            state.overall
        };
        let elapsed = self.emit_step_end_and_timing(
            step_name,
            start,
            started_epoch,
            timing_exit,
            cg_dir,
            cg_before,
        );
        if self.interrupted() {
            return Ok(interrupted_result(timing_exit, elapsed, None, true));
        }

        Ok(self.build_chunked_final_result(
            step_name,
            paths,
            state,
            l1_state,
            &ev_dirs_snapshot,
            (non_rust_waived, suite_audit_failed, inv_failed),
            timing_exit,
            elapsed,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper assembling the final RawExecutionResult for a chunked suite"
    )]
    fn build_chunked_final_result(
        &self,
        step_name: &str,
        paths: &ChunkedPaths<'_>,
        state: ChunkedSuiteState,
        l1_state: &SuiteL1State,
        ev_dirs_snapshot: &[String],
        (non_rust_waived, suite_audit_failed, inv_failed): (bool, bool, bool),
        timing_exit: i32,
        elapsed: u64,
    ) -> RawExecutionResult {
        let halted = state.halt_kind.is_halted();
        let record_status = if state.overall != 0 || halted || inv_failed {
            RecordStatus::Fail
        } else if state.any_waived {
            RecordStatus::Waived
        } else {
            RecordStatus::Pass
        };
        let effective_status = effective_exit(record_status, state.overall);
        if step_name == "t2-suite" {
            self.capture_t2_smoke_evidence(
                record_status,
                non_rust_waived,
                halted,
                inv_failed,
                ev_dirs_snapshot,
            );
        }
        let faults = SuiteFaults {
            audit_failed: suite_audit_failed,
            compile_failed: state.suite_compile_failed,
            inventory_failed: inv_failed,
        };
        let mut evidence = chunked_record_evidence(
            &self.root,
            paths.t2_junit_dir,
            record_status,
            state.suite_nextest_status,
            faults,
            halted,
            ev_dirs_snapshot,
        );
        if record_status != RecordStatus::Pass
            && !faults.audit_failed
            && !faults.compile_failed
            && !faults.inventory_failed
        {
            for c4_junit in &state.c4_failed_junits {
                evidence.push("--junit".to_owned());
                evidence.push((*c4_junit).to_owned());
            }
        }
        if !l1_state.reused_ts.is_empty() {
            evidence.extend(l1_state.reused_ts.to_record_args());
        }
        RawExecutionResult {
            raw_exit_status: timing_exit,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(effective_status, record_status, halted),
            log_path: None,
            junit_path: None,
            halt_kind: state.halt_kind,
            breaker_reason: state.breaker_reason,
            record_evidence: evidence,
            ran_test_step: true,
            interrupted: false,
        }
    }

    fn run_chunked_features_audit(
        &self,
        step_name: &str,
        halted: bool,
        overall: i32,
    ) -> Result<(bool, i32), FatalGateError> {
        if step_name == "pre-merge"
            && !halted
            && !self.interrupted()
            && (overall == 0 || overall == 100)
        {
            let (audit_status, _) = self.run_timed(
                &format!("{step_name}-features-audit"),
                None,
                &["features-audit".to_owned()],
                &[],
                None,
            )?;
            if audit_status != 0 {
                return Ok((true, audit_status));
            }
        }
        Ok((false, overall))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal suite chunk runner receiving resolved step context, L1/L2 state, and shared evidence dirs"
    )]
    fn run_rust_chunks(
        &self,
        request: &StepExecutionRequest,
        suite_name: &str,
        junit_rel: &str,
        rust_crates: &[String],
        chunked_rust: bool,
        capture_insta_refs: bool,
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<BTreeSet<String>, FatalGateError> {
        let step_name = request.node.name.as_str();
        let (remaining_fresh, l2_handled) =
            if !rust_crates.is_empty() && self.has_subblock_session() {
                self.run_l2_resumed_nextest_crates(
                    step_name,
                    suite_name,
                    junit_rel,
                    rust_crates,
                    chunked_rust,
                    capture_insta_refs,
                    extra_env,
                    paths,
                    state,
                    l1_state,
                )?
            } else {
                (rust_crates.to_vec(), BTreeSet::new())
            };
        if state.halt_kind.is_halted()
            || (state.suite_compile_failed && self.fail_fast)
            || self.interrupted()
        {
            return Ok(l2_handled);
        }
        let batches: Vec<Vec<String>> = if !remaining_fresh.is_empty() {
            let mut partial_batches: Vec<Vec<String>> = Vec::new();
            let mut full_crates: Vec<String> = Vec::new();
            for krate in remaining_fresh {
                if l1_state.partial_crate_binaries.contains_key(&krate) {
                    partial_batches.push(vec![krate]);
                } else {
                    full_crates.push(krate);
                }
            }
            if !full_crates.is_empty() {
                if chunked_rust {
                    let env_results = std::env::var_os("GOODFETCH_RESULTS_DIR").map(PathBuf::from);
                    let durations = nextest_plan::load_nextest_durations(
                        &self.root,
                        None,
                        env_results.as_deref(),
                    );
                    partial_batches.extend(nextest_plan::lpt_balance_crate_chunks(
                        &full_crates,
                        self.t2_chunk_size,
                        &durations,
                    ));
                } else {
                    partial_batches.push(full_crates);
                }
            }
            partial_batches
        } else if rust_crates.is_empty() && request.action == StepAction::Run {
            vec![vec!["--rust-only".to_owned()]]
        } else {
            Vec::new()
        };

        for (idx, chunk) in batches.iter().enumerate() {
            if state.halt_kind.is_halted()
                || (state.suite_compile_failed && self.fail_fast)
                || self.interrupted()
            {
                continue;
            }
            self.run_one_rust_chunk(
                step_name,
                suite_name,
                junit_rel,
                idx + 1,
                chunk,
                chunked_rust,
                capture_insta_refs,
                extra_env,
                paths,
                state,
                l1_state,
            )?;
        }
        Ok(l2_handled)
    }

    fn maybe_attach_l1_binary_filter_env(
        target: &Path,
        chunk: &[String],
        partial_crate_binaries: &BTreeMap<String, Vec<String>>,
        env_owned: &mut Vec<(String, String)>,
    ) {
        if let [single_crate] = chunk
            && let Some(missing_bins) = partial_crate_binaries.get(single_crate)
            && !missing_bins.is_empty()
        {
            let filter_dir = target.join("t2-l2-filters");
            let _ = std::fs::create_dir_all(&filter_dir);
            let filter_file = filter_dir.join(format!(
                "l1-binaries-{}.txt",
                single_crate.replace(['/', ':'], "_")
            ));
            let lines: Vec<String> = missing_bins
                .iter()
                .map(|bin| {
                    format!(
                        "binary_id(={})",
                        crate::junit::nextest_binary_id(single_crate, bin)
                    )
                })
                .collect();
            if std::fs::write(&filter_file, format!("{}\n", lines.join("\n"))).is_ok() {
                env_owned.push((
                    ENV_RESUME_FILTER_FILE.to_owned(),
                    filter_file.display().to_string(),
                ));
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal single Rust chunk executor updating shared chunked suite and L1 state"
    )]
    fn run_one_rust_chunk(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        chunk_num: usize,
        chunk: &[String],
        chunked_rust: bool,
        capture_insta_refs: bool,
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        let chunk_label = format!("chunk-{chunk_num}");
        let chunk_log = target.join(format!("t2-logs/{step_name}-{chunk_label}.log"));
        let chunk_ev_dir = self.allocate_evidence_dir(step_name, Some(&chunk_label));
        if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
            dirs.push(chunk_ev_dir.clone());
        }
        let _ = std::fs::remove_file(self.root.join(junit_rel));
        let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));

        let mut env_owned = build_rust_chunk_env(
            step_name,
            &chunk_label,
            &chunk_ev_dir,
            chunked_rust,
            capture_insta_refs,
            self.head_oid.as_deref(),
            extra_env,
            paths,
        );
        Self::maybe_attach_l1_binary_filter_env(
            &target,
            chunk,
            &l1_state.partial_crate_binaries,
            &mut env_owned,
        );
        let env_pairs: Vec<(&str, &str)> = env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let mut args = vec!["test".to_owned(), suite_name.to_owned()];
        args.extend(chunk.iter().cloned());
        let (mut chunk_status, _) = self.run_timed(
            &format!("{step_name}-{chunk_label}"),
            None,
            &args,
            &env_pairs,
            Some(&chunk_log),
        )?;
        let chunk_crates: Vec<String> = chunk
            .iter()
            .filter(|a| !a.starts_with('-'))
            .cloned()
            .collect();
        let refs_file =
            capture_insta_refs.then(|| paths.t2_refs_dir.join(format!("{chunk_label}.txt")));
        let junit_abs = self.root.join(junit_rel);
        let journal_xml = resolve_existing_xml(
            &self.root.join(&chunk_ev_dir).join("nextest.xml"),
            Some(&junit_abs),
        );
        if self.interrupted() {
            if let Some(ref xml_path) = journal_xml {
                self.record_nextest_chunk_journal_attempt(
                    step_name,
                    &chunk_crates,
                    xml_path,
                    chunk_status,
                    true,
                    refs_file.as_deref(),
                );
            }
            return Ok(());
        }
        let (chunk_compile_error, chunk_manifest_missing) = self.inspect_rust_chunk_artifacts(
            step_name,
            &chunk_label,
            &chunk_ev_dir,
            &junit_abs,
            &mut chunk_status,
            paths,
            state,
        );
        if !self.check_worktree_clean(&format!("{step_name} {chunk_label}")) {
            if chunk_status != 0 && state.raw_overall == 0 {
                state.raw_overall = chunk_status;
            }
            if state.overall == 0 {
                state.overall = if chunk_status == 0 { 1 } else { chunk_status };
            }
            state.halt_kind = HaltKind::DirtyWorktree;
            state.breaker_reason = self.is_dirty_halted();
            return Ok(());
        }
        self.finish_rust_chunk_with_optional_retry(
            step_name,
            suite_name,
            junit_rel,
            (&chunk_label, &chunk_ev_dir, &chunk_log),
            &chunk_crates,
            chunk_status,
            (chunk_compile_error, chunk_manifest_missing),
            journal_xml.as_deref(),
            refs_file,
            (chunked_rust, capture_insta_refs),
            extra_env,
            paths,
            state,
            l1_state,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "finalizing a rust chunk delegates to L1/L2 journaling, optional isolated retry, or normal chunk outcome recording"
    )]
    fn finish_rust_chunk_with_optional_retry(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        (chunk_label, chunk_ev_dir, chunk_log): (&str, &str, &Path),
        chunk_crates: &[String],
        chunk_status: i32,
        (chunk_compile_error, chunk_manifest_missing): (bool, bool),
        journal_xml: Option<&Path>,
        refs_file: Option<PathBuf>,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        self.record_chunk_l1_and_l2(
            step_name,
            chunk_crates,
            chunk_ev_dir,
            chunk_status,
            (chunk_compile_error, chunk_manifest_missing),
            journal_xml,
            refs_file,
            l1_state,
        );
        if step_name == "t2-suite"
            && chunk_status != 0
            && !chunk_compile_error
            && !chunk_manifest_missing
            && let Some(xml_path) = journal_xml
            && self.maybe_retry_isolated_nextest_chunk(
                step_name,
                suite_name,
                junit_rel,
                chunk_label,
                chunk_ev_dir,
                chunk_crates,
                xml_path,
                (chunked_rust, capture_insta_refs),
                extra_env,
                paths,
                state,
                l1_state,
            )?
        {
            return Ok(());
        }
        if chunk_status != 0 && state.raw_overall == 0 {
            state.raw_overall = chunk_status;
        }
        self.record_chunk_outcome(
            step_name,
            chunk_status,
            chunk_ev_dir,
            chunk_log,
            chunk_compile_error,
            chunk_manifest_missing,
            paths,
            state,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "retrying an L2-resumed nextest crate forwards step coordinates, prior plan, batch flags, and state"
    )]
    fn maybe_retry_resumed_nextest_crate(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        plan: &super::subblock_exec::L2ResumePlan,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        log_path: &Path,
        prev_raw_overall: i32,
        current: (i32, bool),
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        if step_name != "t2-suite" || current.0 == 0 || current.1 || self.interrupted() {
            return Ok(Some(current));
        }
        let target = self.root.join("target");
        let Some(retry_plan) = self.inspect_nextest_journal_retry(
            &plan.spec,
            &plan.jkey,
            &plan.content_key,
            krate,
            &target,
            &state.retried_subblocks,
        ) else {
            return Ok(Some(current));
        };
        if !try_reserve_retry_budget(&state.isolated_retry_budget, retry_plan.new_failures.len()) {
            return Ok(Some(current));
        }
        state.retried_subblocks.insert(format!("nextest:{krate}"));
        let test_list = retry_plan.new_failures.join(", ");
        output::error(&format!(
            "t2-suite: isolated new-failure ({} test(s)) in nextest:{krate} [{test_list}]; retrying 1x via L2 filter",
            retry_plan.new_failures.len()
        ));
        let krate_slug = krate.replace('/', "_");
        let retry_batch_dir = target.join(format!("t2-l2-filters/retry-nextest-{krate_slug}"));
        let Ok(retry_invocations) = materialize_filter_invocations(
            JournalRunner::Nextest,
            &retry_plan.filter_plan,
            &retry_batch_dir,
        ) else {
            return Ok(Some(current));
        };
        state.raw_overall = prev_raw_overall;
        let Some((retry_status, retry_compile_error)) = self.run_l2_nextest_batches(
            step_name,
            suite_name,
            junit_rel,
            krate,
            (&retry_plan.spec, &retry_plan.jkey, &retry_plan.content_key),
            &retry_invocations,
            (chunked_rust, capture_insta_refs),
            extra_env,
            log_path,
            paths,
            state,
        )?
        else {
            return Ok(None);
        };
        if !retry_compile_error && retry_status == 0 {
            output::error(&format!(
                "t2-suite: 1x targeted retry PASSED for nextest:{krate} [{test_list}] (logged as flaky-candidate in resume-audit.tsv & raw-attempts/; L1 cache promotion blocked)"
            ));
        } else {
            output::error(&format!(
                "t2-suite: 1x targeted retry FAILED (stayed red) for nextest:{krate} [{test_list}]; failing immediately"
            ));
        }
        Ok(Some((retry_status, retry_compile_error)))
    }

    fn inspect_nextest_journal_retry(
        &self,
        spec: &super::subblock_key::SubblockSpec,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
        krate: &str,
        target: &Path,
        retried_subblocks: &BTreeSet<String>,
    ) -> Option<IsolatedRetryPlan> {
        let already = retried_subblocks.contains(&format!("nextest:{krate}"));
        let guard = self.subblock.lock().ok()?;
        let session = guard.as_ref()?;
        let filter_dir = target.join(format!(
            "t2-l2-filters/retry-nextest-{}",
            krate.replace('/', "_")
        ));
        session
            .inspect_journal_isolated_retry(
                spec.clone(),
                jkey,
                content_key,
                JournalRunner::Nextest,
                Some(krate),
                &[],
                &filter_dir,
                already,
            )
            .ok()
            .flatten()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "retrying an isolated t2-suite nextest chunk coordinates chunk metadata, XML, L2 retry batches, evidence replacement, and ratchet/L1 state"
    )]
    fn maybe_retry_isolated_nextest_chunk(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        chunk_label: &str,
        chunk_ev_dir: &str,
        chunk_crates: &[String],
        xml_path: &Path,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<bool, FatalGateError> {
        let target = self.root.join("target");
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let filter_root = target.join("t2-l2-filters");
        let retry_plan = {
            let Ok(guard) = self.subblock.lock() else {
                return Ok(false);
            };
            let Some(session) = guard.as_ref() else {
                return Ok(false);
            };
            match session.inspect_nextest_chunk_isolated_retries(
                step_name,
                suite,
                "t2",
                chunk_crates,
                xml_path,
                &filter_root,
                &state.retried_subblocks,
            ) {
                Ok(Some(plan)) => plan,
                Ok(None) | Err(_) => return Ok(false),
            }
        };
        let total_new: usize = retry_plan
            .retries
            .iter()
            .map(|(_, p)| p.new_failures.len())
            .sum();
        if !try_reserve_retry_budget(&state.isolated_retry_budget, total_new) {
            return Ok(false);
        }

        // Replace the raw attempt-1 chunk dir with clean sibling dirs + merged retry dirs
        // so inventory, ratchet, circuit breaker, and results ingest read only canonical evidence.
        if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
            dirs.retain(|d| d != chunk_ev_dir);
        }
        let _ = std::fs::remove_dir_all(self.root.join(chunk_ev_dir));
        let _ = std::fs::remove_file(paths.t2_junit_dir.join(format!("{chunk_label}.xml")));

        self.stage_nextest_retry_siblings(
            step_name,
            chunk_label,
            &retry_plan.siblings,
            paths,
            state,
            l1_state,
        )?;
        for (krate, plan) in &retry_plan.retries {
            self.run_one_isolated_nextest_retry(
                step_name,
                suite_name,
                junit_rel,
                krate,
                plan,
                &filter_root,
                (chunked_rust, capture_insta_refs),
                extra_env,
                paths,
                state,
            )?;
            if self.interrupted() {
                return Ok(true);
            }
        }
        Ok(true)
    }

    fn stage_nextest_retry_siblings(
        &self,
        step_name: &str,
        chunk_label: &str,
        siblings: &[super::subblock_exec::SiblingCrateEvidence],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        for sibling in siblings {
            let slug = format!("kept-nextest-{}", sibling.krate.replace('/', "_"));
            let ev_rel = self.next_evidence_dir_rel(step_name, Some(&slug));
            let ev_abs = self.root.join(&ev_rel);
            let status = if sibling.had_failure { 100 } else { 0 };
            stage_single_runner_evidence_with_status(
                &ev_abs,
                step_name,
                &slug,
                "nextest",
                &sibling.xml,
                status,
            )
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!(
                    "failed staging sibling evidence for {}: {err:#}",
                    sibling.krate
                ),
            })?;
            if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
                dirs.push(ev_rel.clone());
            }
            let _ = std::fs::copy(
                ev_abs.join("nextest.xml"),
                paths.t2_junit_dir.join(format!("{slug}.xml")),
            );
            if sibling.had_failure {
                let sibling_log = target.join(format!("t2-logs/{step_name}-{chunk_label}.log"));
                self.record_chunk_outcome(
                    step_name,
                    status,
                    &ev_rel,
                    &sibling_log,
                    false,
                    false,
                    paths,
                    state,
                )?;
            } else {
                l1_state.ran_nextest_chunks.push(RanNextestChunk {
                    crates: vec![sibling.krate.clone()],
                    only_binaries: BTreeMap::new(),
                    ev_dir: ev_rel,
                    refs_file: None,
                    reused_at: None,
                });
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "executing a single isolated nextest retry runs the 1x filtered batch, merges raw attempts, and records outcome"
    )]
    fn run_one_isolated_nextest_retry(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        plan: &IsolatedRetryPlan,
        filter_root: &Path,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        state.retried_subblocks.insert(format!("nextest:{krate}"));
        let krate_slug = krate.replace('/', "_");
        let test_list = plan.new_failures.join(", ");
        output::error(&format!(
            "t2-suite: isolated new-failure ({} test(s)) in nextest:{krate} [{test_list}]; retrying 1x via L2 filter",
            plan.new_failures.len()
        ));
        let batch_dir = filter_root.join(format!("retry-nextest-{krate_slug}"));
        let invocations =
            materialize_filter_invocations(JournalRunner::Nextest, &plan.filter_plan, &batch_dir)
                .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!(
                    "failed writing isolated retry filter files for nextest:{krate}: {err:#}"
                ),
            })?;
        let retry_log = target.join(format!("t2-logs/{step_name}-retry-{krate_slug}.log"));
        let Some((retry_status, retry_compile_error)) = self.run_l2_nextest_batches(
            step_name,
            suite_name,
            junit_rel,
            krate,
            (&plan.spec, &plan.jkey, &plan.content_key),
            &invocations,
            (chunked_rust, capture_insta_refs),
            extra_env,
            &retry_log,
            paths,
            state,
        )?
        else {
            return Ok(());
        };
        let merged_slug = format!("retried-nextest-{krate_slug}");
        let merged_ev_rel = self.next_evidence_dir_rel(step_name, Some(&merged_slug));
        let Some(merge_report) = self.merge_nextest_l2_evidence(
            step_name,
            krate,
            &plan.jkey,
            &plan.content_key,
            &merged_slug,
            &merged_ev_rel,
            None,
            paths,
        )?
        else {
            return Ok(());
        };
        let merged_status = if !retry_compile_error
            && retry_status == 0
            && merge_report.failures == 0
            && merge_report.errors == 0
        {
            0
        } else if !retry_compile_error && retry_status == 0 && merge_report.errors == 0 {
            100
        } else if retry_status != 0 {
            retry_status
        } else {
            100
        };
        if !retry_compile_error && retry_status == 0 {
            output::error(&format!(
                "t2-suite: 1x targeted retry PASSED for nextest:{krate} [{test_list}] (logged as flaky-candidate in resume-audit.tsv & raw-attempts/; L1 cache promotion blocked)"
            ));
        } else {
            output::error(&format!(
                "t2-suite: 1x targeted retry FAILED (stayed red) for nextest:{krate} [{test_list}]; failing immediately"
            ));
        }
        // Never push retried crate to `l1_state.ran_nextest_chunks` (ADR 0064).
        self.record_chunk_outcome(
            step_name,
            merged_status,
            &merged_ev_rel,
            &retry_log,
            retry_compile_error,
            false,
            paths,
            state,
        )?;
        if merged_status != 0 && state.raw_overall == 0 {
            state.raw_overall = merged_status;
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "inspecting chunk artifacts reads non-junit failures, copies JUnit, and verifies the evidence manifest"
    )]
    fn inspect_rust_chunk_artifacts(
        &self,
        step_name: &str,
        chunk_label: &str,
        chunk_ev_dir: &str,
        junit_abs: &Path,
        chunk_status: &mut i32,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> (bool, bool) {
        let non_junit_text =
            std::fs::read_to_string(self.root.join("target/non-junit-failure.txt"))
                .unwrap_or_default();
        if non_junit_text.lines().any(|l| l.starts_with("doctests:")) {
            state.doctests_failed = true;
        }
        if junit_abs.is_file() {
            let _ = std::fs::copy(
                junit_abs,
                paths.t2_junit_dir.join(format!("{chunk_label}.xml")),
            );
        }
        let chunk_compile_error = !non_junit_text.trim().is_empty()
            || (*chunk_status != 0 && *chunk_status != 100 && !junit_abs.is_file());
        let chunk_manifest_missing = !self.require_evidence_manifest(step_name, chunk_ev_dir);
        if chunk_manifest_missing && *chunk_status == 0 {
            *chunk_status = 1;
        }
        (chunk_compile_error, chunk_manifest_missing)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recording chunk L1/L2 state receives step, crate list, evidence dir, exit status, flags, XML/refs paths, and L1 state"
    )]
    fn record_chunk_l1_and_l2(
        &self,
        step_name: &str,
        chunk_crates: &[String],
        chunk_ev_dir: &str,
        chunk_status: i32,
        (chunk_compile_error, chunk_manifest_missing): (bool, bool),
        journal_xml: Option<&Path>,
        refs_file: Option<PathBuf>,
        l1_state: &mut SuiteL1State,
    ) {
        if chunk_compile_error || chunk_manifest_missing {
            return;
        }
        if let Some(xml_path) = journal_xml {
            self.record_nextest_chunk_journal_attempt(
                step_name,
                chunk_crates,
                xml_path,
                chunk_status,
                false,
                refs_file.as_deref(),
            );
        }
        if chunk_status == 0 && !chunk_crates.is_empty() {
            let mut only_binaries = BTreeMap::new();
            for krate in chunk_crates {
                if let Some(bins) = l1_state.partial_crate_binaries.get(krate) {
                    only_binaries.insert(krate.clone(), bins.iter().cloned().collect());
                }
            }
            l1_state.ran_nextest_chunks.push(RanNextestChunk {
                crates: chunk_crates.to_vec(),
                only_binaries,
                ev_dir: chunk_ev_dir.to_owned(),
                refs_file,
                reused_at: None,
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal chunk ratchet and circuit-breaker evaluator"
    )]
    fn record_chunk_outcome(
        &self,
        step_name: &str,
        chunk_status: i32,
        chunk_ev_dir: &str,
        chunk_log: &Path,
        chunk_compile_error: bool,
        chunk_manifest_missing: bool,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<(), FatalGateError> {
        let mut chunk_record = if chunk_status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        if step_name == "t2-suite" && !chunk_compile_error && !chunk_manifest_missing {
            let outcome = self.evaluate_t2_ratchet(
                step_name,
                chunk_status,
                Some(&self.root.join(chunk_ev_dir)),
                false,
            )?;
            chunk_record = ratchet_to_record_status(outcome);
        }
        let ev_dirs_now = paths
            .step_evidence_dirs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        if chunk_record == RecordStatus::Waived {
            if let Some(reason) = self.check_t2_circuit_breaker(
                step_name,
                chunk_status,
                Some(chunk_log),
                None,
                &ev_dirs_now,
            ) {
                chunk_record = RecordStatus::Fail;
                state.breaker_reason = Some(reason);
                state.halt_kind = HaltKind::CircuitBreaker;
            } else {
                state.any_waived = true;
            }
        }
        if chunk_record == RecordStatus::Fail {
            if state.overall == 0 {
                state.overall = if chunk_status != 0 { chunk_status } else { 1 };
            }
            if state.suite_nextest_status == 0 || chunk_status != 100 {
                state.suite_nextest_status = chunk_status;
            }
            if !state.halt_kind.is_halted()
                && self.fail_fast
                && let Some(reason) = self.check_t2_circuit_breaker(
                    step_name,
                    chunk_status,
                    Some(chunk_log),
                    None,
                    &ev_dirs_now,
                )
            {
                state.breaker_reason = Some(reason);
                state.halt_kind = HaltKind::CircuitBreaker;
            }
            if chunk_compile_error {
                state.suite_compile_failed = true;
                if self.fail_fast && !state.halt_kind.is_halted() {
                    state.halt_kind = HaltKind::CircuitBreaker;
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal split non-Rust DAG runner receiving parent budget demand, L1 tracker, and shared paths"
    )]
    fn run_non_rust_dag(
        &self,
        step_name: &str,
        suite_name: &str,
        scope: &NonRustScope,
        extra_env: &[(&str, &str)],
        doctests_failed: bool,
        parent_demand: ResourceDemand,
        tools_already_built: bool,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        ran_non_rust: Arc<Mutex<Vec<RanNonRustUnit>>>,
        isolated_retry_budget: Arc<AtomicUsize>,
    ) -> Result<NonRustOutcome, FatalGateError> {
        let target = self.root.join("target");
        clear_non_rust_junit_dir(&target.join("junit"));
        let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));

        if scope.has_runners() && suite_name != "quick" && !tools_already_built {
            let tools_status = self.run_non_rust_tools_setup(step_name, &target)?;
            if self.interrupted() || tools_status != 0 {
                return Ok(NonRustOutcome {
                    status: tools_status,
                    raw_status: tools_status,
                    any_waived: false,
                    halt_kind: HaltKind::None,
                    breaker_reason: None,
                });
            }
        }

        let nodes = build_non_rust_dag(
            suite_name,
            self.budget_cores,
            self.budget_memory_gib,
            None,
            doctests_failed,
            scope,
        );
        let sub_config = SchedulerConfig {
            total_cpu: self.budget_cores,
            total_memory_gib: self.budget_memory_gib,
            fail_fast: self.fail_fast,
            only: None,
            plan: None,
            plan_header: PlanHeader::default(),
        };
        let sub_exec: Arc<dyn StepExecutor> = Arc::new(NonRustSubExecutor {
            parent: self.clone(),
            step_name: step_name.to_owned(),
            docs_site_prebuilt,
            extra_env: build_non_rust_extra_env(extra_env, paths, docs_site_prebuilt),
            step_evidence_dirs: Arc::clone(paths.step_evidence_dirs),
            scope: scope.clone(),
            ran_non_rust,
            retried_subblocks: Arc::new(Mutex::new(BTreeSet::new())),
            isolated_retry_budget,
        });
        let _compute_lease = ComputeLeaseGuard::new(Arc::clone(&self.shared_pool), parent_demand);
        let summary = schedule_dag_with_pool(
            &nodes,
            &sub_config,
            &sub_exec,
            Arc::clone(&self.shared_pool),
        )?;
        if summary.interrupted_signal.is_some() {
            return Ok(NonRustOutcome {
                status: 143,
                raw_status: 143,
                any_waived: false,
                halt_kind: HaltKind::None,
                breaker_reason: None,
            });
        }
        let status = summary.first_red_status.unwrap_or(0);
        let raw_status = summary
            .outcomes
            .iter()
            .find_map(|o| o.raw_exit_status.filter(|&c| c != 0))
            .unwrap_or(status);
        let any_waived = summary
            .outcomes
            .iter()
            .any(|o| o.failure_class == FailureClass::RatchetWaived);
        let breaker = summary
            .outcomes
            .iter()
            .find_map(|o| o.halted.then(|| o.reason.clone()).flatten());
        let halt_kind = if self.is_dirty_halted().is_some() {
            HaltKind::DirtyWorktree
        } else if breaker.is_some() {
            HaltKind::CircuitBreaker
        } else {
            HaltKind::None
        };
        Ok(NonRustOutcome {
            status,
            raw_status,
            any_waived,
            halt_kind,
            breaker_reason: breaker,
        })
    }

    fn run_non_rust_tools_setup(
        &self,
        step_name: &str,
        target: &Path,
    ) -> Result<i32, FatalGateError> {
        let mut tool_args = vec!["_test-tools".to_owned()];
        if let Ok(engine) = std::env::var("GOODFETCH_TEST_ENGINE")
            && !engine.is_empty()
        {
            tool_args.push("--engine".to_owned());
            tool_args.push(engine);
        }
        let tools_log = target.join(format!("t2-logs/{step_name}-test-tools.log"));
        let (tools_status, _) = self.run_timed(
            &format!("{step_name}-test-tools"),
            None,
            &tool_args,
            &[],
            Some(&tools_log),
        )?;
        Ok(tools_status)
    }
}

struct OwnedChunkedPaths {
    t2_junit_dir: PathBuf,
    t2_refs_dir: PathBuf,
    t2_metadata_dir: PathBuf,
    docs_counts_dir: PathBuf,
    docs_run_id: String,
    quarantine_file: PathBuf,
    tools_manifest: PathBuf,
    step_evidence_dirs: Arc<Mutex<Vec<String>>>,
}

impl OwnedChunkedPaths {
    fn as_paths(&self) -> ChunkedPaths<'_> {
        ChunkedPaths {
            t2_junit_dir: &self.t2_junit_dir,
            t2_refs_dir: &self.t2_refs_dir,
            t2_metadata_dir: &self.t2_metadata_dir,
            docs_counts_dir: &self.docs_counts_dir,
            docs_run_id: &self.docs_run_id,
            quarantine_file: &self.quarantine_file,
            tools_manifest: &self.tools_manifest,
            step_evidence_dirs: &self.step_evidence_dirs,
        }
    }
}

fn prepare_chunked_dirs(target: &Path, step_name: &str) -> OwnedChunkedPaths {
    let t2_junit_dir = target.join("t2-junit");
    let t2_refs_dir = target.join("t2-references");
    let t2_metadata_dir = target.join("t2-metadata");
    let docs_counts_dir = target.join("docs-samples-counts");
    let quarantine_file = target.join("t2-quarantine.json");
    let tools_manifest = target.join("test-tools.json");
    let _ = std::fs::remove_dir_all(&t2_junit_dir);
    let _ = std::fs::remove_dir_all(target.join("t2-smoke-evidence"));
    let _ = std::fs::remove_dir_all(&t2_refs_dir);
    let _ = std::fs::remove_dir_all(&t2_metadata_dir);
    let _ = std::fs::remove_dir_all(&docs_counts_dir);
    let _ = std::fs::remove_file(&quarantine_file);
    let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
    let _ = std::fs::create_dir_all(&t2_junit_dir);
    let _ = std::fs::create_dir_all(&t2_refs_dir);
    let _ = std::fs::create_dir_all(&t2_metadata_dir);
    let _ = std::fs::create_dir_all(&docs_counts_dir);
    let docs_run_id = format!(
        "gate-{}-{}-{step_name}",
        jiff::Timestamp::now().strftime("%Y%m%dT%H%M%SZ"),
        std::process::id()
    );
    OwnedChunkedPaths {
        t2_junit_dir,
        t2_refs_dir,
        t2_metadata_dir,
        docs_counts_dir,
        docs_run_id,
        quarantine_file,
        tools_manifest,
        step_evidence_dirs: Arc::new(Mutex::new(Vec::new())),
    }
}

fn append_prebuilt_nextest_env(
    metadata_dir: &Path,
    expected_head: Option<&str>,
    required_profile: Option<&str>,
    env_owned: &mut Vec<(String, String)>,
) {
    let Some(expected_head) = expected_head.filter(|head| !head.is_empty()) else {
        return;
    };
    let bin_meta = metadata_dir.join("binaries-metadata.json");
    let cargo_meta = metadata_dir.join("cargo-metadata.json");
    if !bin_meta.is_file() || !cargo_meta.is_file() {
        return;
    }
    let Ok(stamped_head) = std::fs::read_to_string(metadata_dir.join("head.txt")) else {
        return;
    };
    if stamped_head.trim() != expected_head {
        return;
    }
    let Ok(profile) = std::fs::read_to_string(metadata_dir.join("profile.txt")) else {
        return;
    };
    let built_profile = profile.trim();
    if built_profile.is_empty() {
        return;
    }
    if let Some(required) = required_profile
        && !matches!(built_profile, "ci" | "default" | "t3")
        && built_profile != required
    {
        return;
    }
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA".to_owned(),
        bin_meta.display().to_string(),
    ));
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA".to_owned(),
        cargo_meta.display().to_string(),
    ));
    let lpt_cfg = metadata_dir.join("lpt-priority.toml");
    if std::fs::metadata(&lpt_cfg).is_ok_and(|meta| meta.is_file() && meta.len() > 0) {
        env_owned.push((
            "GOODFETCH_GATE_RUNTIME_NEXTEST_LPT_CONFIG".to_owned(),
            lpt_cfg.display().to_string(),
        ));
    }
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE".to_owned(),
        built_profile.to_owned(),
    ));
    if let Ok(cargo_profile) = std::fs::read_to_string(metadata_dir.join("cargo-profile.txt")) {
        let trimmed = cargo_profile.trim();
        if !trimmed.is_empty() {
            env_owned.push((
                "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE".to_owned(),
                trimmed.to_owned(),
            ));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal chunk environment builder takes step, chunk, evidence, flags, head, extra env, and shared paths"
)]
fn build_rust_chunk_env(
    step_name: &str,
    chunk_label: &str,
    chunk_ev_dir: &str,
    chunked_rust: bool,
    capture_insta_refs: bool,
    expected_head: Option<&str>,
    extra_env: &[(&str, &str)],
    paths: &ChunkedPaths<'_>,
) -> Vec<(String, String)> {
    let mut env_owned: Vec<(String, String)> = extra_env
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    env_owned.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), chunk_ev_dir.to_owned()));
    env_owned.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), step_name.to_owned()));
    env_owned.push((
        "GOODFETCH_EVIDENCE_CHUNK".to_owned(),
        chunk_label.to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
        "1".to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_DEFER_CHECK".to_owned(),
        "1".to_owned(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_COUNTS_DIR".to_owned(),
        paths.docs_counts_dir.display().to_string(),
    ));
    env_owned.push((
        "GOODFETCH_DOCS_SAMPLES_RUN_ID".to_owned(),
        paths.docs_run_id.to_owned(),
    ));
    if chunked_rust {
        env_owned.push((
            "GOODFETCH_TEST_UNIFIED_WORKSPACE".to_owned(),
            "1".to_owned(),
        ));
        env_owned.push((
            "GOODFETCH_TEST_TOOLS".to_owned(),
            paths.tools_manifest.display().to_string(),
        ));
        env_owned.push(("GOODFETCH_TEST_TOOLS_PREPARED".to_owned(), "1".to_owned()));
        env_owned.push((
            "GOODFETCH_TEST_QUARANTINE_FILE".to_owned(),
            paths.quarantine_file.display().to_string(),
        ));
        env_owned.push(("GOODFETCH_TEST_SKIP_DOCTESTS".to_owned(), "1".to_owned()));
        env_owned.push((
            "GOODFETCH_TEST_DEFER_UNREFERENCED".to_owned(),
            "1".to_owned(),
        ));
    }
    if capture_insta_refs {
        if !chunked_rust {
            env_owned.push((
                "GOODFETCH_TEST_DEFER_UNREFERENCED".to_owned(),
                "1".to_owned(),
            ));
        }
        env_owned.push((
            "INSTA_SNAPSHOT_REFERENCES_FILE".to_owned(),
            paths
                .t2_refs_dir
                .join(format!("{chunk_label}.txt"))
                .display()
                .to_string(),
        ));
    }
    let required_profile = if step_name == "t2-suite" { "t2" } else { "ci" };
    append_prebuilt_nextest_env(
        paths.t2_metadata_dir,
        expected_head,
        Some(required_profile),
        &mut env_owned,
    );
    env_owned
}

fn build_non_rust_extra_env(
    extra_env: &[(&str, &str)],
    paths: &ChunkedPaths<'_>,
    docs_site_prebuilt: bool,
) -> Vec<(String, String)> {
    let mut sub_extra: Vec<(String, String)> = extra_env
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if paths.tools_manifest.is_file() {
        sub_extra.push((
            "GOODFETCH_TEST_TOOLS".to_owned(),
            paths.tools_manifest.display().to_string(),
        ));
        sub_extra.push(("GOODFETCH_TEST_TOOLS_PREPARED".to_owned(), "1".to_owned()));
    }
    if paths.quarantine_file.is_file() {
        sub_extra.push((
            "GOODFETCH_TEST_QUARANTINE_FILE".to_owned(),
            paths.quarantine_file.display().to_string(),
        ));
    }
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_DEFER_CHECK".to_owned(),
        "1".to_owned(),
    ));
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_COUNTS_DIR".to_owned(),
        paths.docs_counts_dir.display().to_string(),
    ));
    sub_extra.push((
        "GOODFETCH_DOCS_SAMPLES_RUN_ID".to_owned(),
        paths.docs_run_id.to_owned(),
    ));
    sub_extra.push(("GOODFETCH_DOCS_AXE_SEPARATE".to_owned(), "1".to_owned()));
    sub_extra.push(("GOODFETCH_DOCS_LINKS_SEPARATE".to_owned(), "1".to_owned()));
    sub_extra.push((
        "GOODFETCH_DOCS_SITE_PREBUILT".to_owned(),
        if docs_site_prebuilt { "1" } else { "0" }.to_owned(),
    ));
    sub_extra
}

fn append_non_junit_failure(target: &Path, line: &str) {
    let _ = std::fs::create_dir_all(target);
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(target.join("non-junit-failure.txt"))
    {
        let _ = writeln!(file, "{line}");
    }
}

fn record_doctest_failure(target: &Path, doc_status: i32, state: &mut ChunkedSuiteState) {
    append_non_junit_failure(target, &format!("doctests:{doc_status}"));
    state.doctests_failed = true;
    state.suite_compile_failed = true;
    state.overall = doc_status;
    if state.raw_overall == 0 {
        state.raw_overall = doc_status;
    }
}

fn resolve_existing_xml(primary: &Path, fallback: Option<&Path>) -> Option<PathBuf> {
    if primary.is_file() {
        Some(primary.to_path_buf())
    } else {
        fallback.filter(|p| p.is_file()).map(Path::to_path_buf)
    }
}

fn effective_exit(record_status: RecordStatus, raw_or_status: i32) -> i32 {
    match record_status {
        RecordStatus::Pass | RecordStatus::Waived => 0,
        RecordStatus::Fail => {
            if raw_or_status != 0 {
                raw_or_status
            } else {
                1
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SuiteFaults {
    audit_failed: bool,
    compile_failed: bool,
    inventory_failed: bool,
}

struct ChunkedPaths<'a> {
    t2_junit_dir: &'a Path,
    t2_refs_dir: &'a Path,
    t2_metadata_dir: &'a Path,
    docs_counts_dir: &'a Path,
    docs_run_id: &'a str,
    quarantine_file: &'a Path,
    tools_manifest: &'a Path,
    step_evidence_dirs: &'a Arc<Mutex<Vec<String>>>,
}

fn clean_rustdoc_siblings(
    crates: Vec<String>,
    log_text: &str,
    retried_subblocks: &BTreeSet<String>,
) -> Vec<String> {
    crates
        .into_iter()
        .filter(|krate| {
            !retried_subblocks.contains(&format!("rustdoc:{krate}"))
                && !parse_rustdoc_outcomes_for_crate(log_text, krate)
                    .iter()
                    .any(|o| o.outcome == TestOutcome::Fail)
        })
        .collect()
}

fn try_reserve_retry_budget(budget: &AtomicUsize, needed: usize) -> bool {
    if needed == 0 {
        return false;
    }
    budget
        .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
            remaining.checked_sub(needed)
        })
        .is_ok()
}

fn try_reserve_retry_budget_for_plans<K>(
    budget: &AtomicUsize,
    plans: &[(K, IsolatedRetryPlan)],
) -> bool {
    let total_new: usize = plans.iter().map(|(_, p)| p.new_failures.len()).sum();
    try_reserve_retry_budget(budget, total_new)
}

struct ChunkedSuiteState {
    overall: i32,
    raw_overall: i32,
    suite_nextest_status: i32,
    suite_compile_failed: bool,
    halt_kind: HaltKind,
    any_waived: bool,
    breaker_reason: Option<String>,
    doctests_failed: bool,
    retried_subblocks: BTreeSet<String>,
    isolated_retry_budget: Arc<AtomicUsize>,
    c4_failed_junits: Vec<&'static str>,
}

impl Default for ChunkedSuiteState {
    fn default() -> Self {
        Self {
            overall: 0,
            raw_overall: 0,
            suite_nextest_status: 0,
            suite_compile_failed: false,
            halt_kind: HaltKind::default(),
            any_waived: false,
            breaker_reason: None,
            doctests_failed: false,
            retried_subblocks: BTreeSet::new(),
            isolated_retry_budget: Arc::new(AtomicUsize::new(ISOLATED_RETRY_MAX_NEW_FAILURES)),
            c4_failed_junits: Vec::new(),
        }
    }
}

impl ChunkedSuiteState {
    fn merge_non_rust(&mut self, nr: NonRustOutcome, dirty: Option<String>) -> bool {
        if nr.status != 0 && self.overall == 0 {
            self.overall = nr.status;
        }
        if nr.raw_status != 0 && self.raw_overall == 0 {
            self.raw_overall = nr.raw_status;
        }
        if nr.any_waived {
            self.any_waived = true;
        }
        if nr.halt_kind.is_halted() {
            self.halt_kind = nr.halt_kind;
            self.breaker_reason = nr.breaker_reason.or(dirty);
        }
        nr.any_waived
    }
}

struct NonRustOutcome {
    status: i32,
    raw_status: i32,
    any_waived: bool,
    halt_kind: HaltKind,
    breaker_reason: Option<String>,
}

struct RanNextestChunk {
    crates: Vec<String>,
    /// Optional per-crate subset of canonical binary suffixes executed in this
    /// chunk (empty means all binaries of the crate ran).
    only_binaries: BTreeMap<String, BTreeSet<String>>,
    ev_dir: String,
    refs_file: Option<PathBuf>,
    /// Earliest contributing timestamp from an L2 journal promotion (`X-36`),
    /// clamped via `clamp_reused_at` so L2 -> L1 promotion never resets `MAX_AGE`.
    reused_at: Option<u64>,
}

struct RanNonRustUnit {
    runner: Runner,
    packages: Option<Vec<String>>,
    ev_dir: String,
    /// Earliest contributing timestamp from an L2 journal promotion (`X-36`).
    reused_at: Option<u64>,
}

#[derive(Default)]
struct SuiteL1State {
    reused_ts: ReusedTimestamps,
    /// Multi-integration-binary crates with partial L1 binary reuse: maps
    /// `krate` -> missing canonical binary suffixes to run via nextest filter.
    partial_crate_binaries: BTreeMap<String, Vec<String>>,
    ran_nextest_chunks: Vec<RanNextestChunk>,
    ran_rustdoc_crates: Vec<String>,
    reused_rustdoc_ats: BTreeMap<String, u64>,
    ran_non_rust: Arc<Mutex<Vec<RanNonRustUnit>>>,
}

#[derive(Default)]
struct QuickPartition {
    step_evidence_dirs: Vec<String>,
    reused_ts: ReusedTimestamps,
    missing_members: Vec<String>,
    missing_rust: Vec<String>,
    missing_vitest: Vec<String>,
    missing_pytest: Vec<String>,
    reused_any: bool,
}

#[derive(Default)]
struct SmokePartition {
    step_evidence_dirs: Vec<String>,
    reused_ts: ReusedTimestamps,
    missing_selection: BTreeMap<Runner, (Vec<String>, BTreeSet<String>)>,
    reused_any: bool,
}

#[derive(Default)]
struct StressPartition {
    reused_ts: ReusedTimestamps,
    missing_groups: BTreeMap<(Runner, String), Vec<(u32, String)>>,
    reused_any: bool,
}

struct NonRustSubExecutor {
    parent: ProcessStepExecutor,
    step_name: String,
    docs_site_prebuilt: bool,
    extra_env: Vec<(String, String)>,
    step_evidence_dirs: Arc<Mutex<Vec<String>>>,
    scope: NonRustScope,
    ran_non_rust: Arc<Mutex<Vec<RanNonRustUnit>>>,
    retried_subblocks: Arc<Mutex<BTreeSet<String>>>,
    isolated_retry_budget: Arc<AtomicUsize>,
}

enum NonRustL1Record {
    Skip,
    Scope,
    Explicit {
        packages: Option<Vec<String>>,
        reused_at: Option<u64>,
    },
}

impl NonRustSubExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for a single split non-Rust DAG unit"
    )]
    fn finalize_unit(
        &self,
        request: &StepExecutionRequest,
        unit: &str,
        label: &str,
        ev_dir: Option<&str>,
        log_path: PathBuf,
        junit_abs: Option<&Path>,
        raw_status: i32,
        elapsed: u64,
        l1_record: NonRustL1Record,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let mut status = raw_status;
        let manifest_missing =
            ev_dir.is_some_and(|dir| !self.parent.require_evidence_manifest(&self.step_name, dir));
        if manifest_missing && status == 0 {
            status = 1;
        }
        let dirty_tree = !self
            .parent
            .check_worktree_clean(&format!("{} {unit}", self.step_name));
        if dirty_tree && status == 0 {
            status = 1;
        }

        let mut record_status = if status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        if unit == "docs-samples-check" {
            if raw_status != 0 {
                append_non_junit_failure(
                    &self.parent.root.join("target"),
                    &format!("docs-samples-check:{raw_status}"),
                );
            }
        } else if self.step_name == "t2-suite" && !manifest_missing && !dirty_tree {
            let explicit_path = ev_dir
                .map(|d| self.parent.root.join(d))
                .or_else(|| junit_abs.map(Path::to_path_buf));
            let outcome =
                self.parent
                    .evaluate_t2_ratchet(label, status, explicit_path.as_deref(), false)?;
            record_status = ratchet_to_record_status(outcome);
        }

        let ev_dirs_now = self
            .step_evidence_dirs
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let (halt_kind, breaker_reason) = if dirty_tree {
            (HaltKind::DirtyWorktree, self.parent.is_dirty_halted())
        } else if record_status != RecordStatus::Pass
            && let Some(reason) = self.parent.check_t2_circuit_breaker(
                label,
                raw_status,
                Some(&log_path),
                junit_abs,
                &ev_dirs_now,
            )
        {
            record_status = RecordStatus::Fail;
            (HaltKind::CircuitBreaker, Some(reason))
        } else {
            (HaltKind::None, None)
        };
        let effective_status = effective_exit(record_status, status);
        if raw_status == 0
            && !manifest_missing
            && !dirty_tree
            && let Some(dir) = ev_dir
            && let Some(runner) = Runner::from_name(unit)
        {
            let packages_opt = match l1_record {
                NonRustL1Record::Skip => None,
                NonRustL1Record::Scope => Some((self.scope_packages_for(runner), None)),
                NonRustL1Record::Explicit {
                    packages,
                    reused_at,
                } => Some((packages, reused_at)),
            };
            if let Some((packages, reused_at)) = packages_opt
                && let Ok(mut guard) = self.ran_non_rust.lock()
            {
                guard.push(RanNonRustUnit {
                    runner,
                    packages,
                    ev_dir: dir.to_owned(),
                    reused_at,
                });
            }
        }

        Ok(RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(effective_status, record_status, halt_kind.is_halted()),
            log_path: Some(log_path),
            junit_path: request.node.junit_path.clone(),
            halt_kind,
            breaker_reason,
            record_evidence: Vec::new(),
            ran_test_step: unit != "docs-samples-check",
            interrupted: false,
        })
    }
    fn scope_packages_for(&self, runner: Runner) -> Option<Vec<String>> {
        match &self.scope {
            NonRustScope::ShuffledAll => None,
            NonRustScope::Members {
                vitest,
                playwright,
                pytest,
            } => match runner {
                Runner::Vitest => Some(vitest.clone()),
                Runner::Playwright => Some(playwright.clone()),
                Runner::Pytest => Some(pytest.clone()),
                Runner::Nextest => None,
            },
        }
    }

    fn record_non_rust_journal_attempt(
        &self,
        runner: Runner,
        packages: Option<&[String]>,
        xml_path: &Path,
        exit_status: i32,
        interrupted: bool,
    ) {
        let suite = subblock_suite_for(&self.step_name, self.parent.form, self.parent.layer_enum());
        let nextest_profile = if self.step_name == "t2-suite" {
            "t2"
        } else {
            "ci"
        };
        let docs_counts_dir = self.parent.root.join("target/docs-samples-counts");
        if let Ok(guard) = self.parent.subblock.lock()
            && let Some(session) = guard.as_ref()
            && let Err(err) = session.record_non_rust_journal(
                &self.step_name,
                suite,
                nextest_profile,
                runner,
                packages,
                Some(self.docs_site_prebuilt),
                xml_path,
                exit_status,
                interrupted,
                &docs_counts_dir,
                SubblockSession::current_unix_secs(),
            )
        {
            output::error(&format!(
                "warning: failed recording Level 2 {} journal for {}: {err:#}",
                runner.name(),
                self.step_name
            ));
        }
    }

    fn non_rust_target_packages(
        &self,
        session: &SubblockSession,
        runner: Runner,
    ) -> Vec<Option<String>> {
        match self.scope_packages_for(runner) {
            Some(explicit) => explicit
                .into_iter()
                .map(|p| {
                    (!is_unowned_sentinel(&p))
                        .then(|| crate::affected::strip_runner_prefix(&p).to_owned())
                })
                .collect(),
            None => session
                .ecosystem_packages(runner)
                .into_iter()
                .map(Some)
                .chain(std::iter::once(None))
                .collect(),
        }
    }

    fn non_rust_l2_spec(
        &self,
        session: &SubblockSession,
        runner: Runner,
        pkg_opt: Option<String>,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
    ) -> super::subblock_key::SubblockSpec {
        session
            .spec_for(
                &self.step_name,
                non_rust_kind(runner, pkg_opt),
                suite,
                Some(nextest_profile),
            )
            .with_docs_site_prebuilt(Some(self.docs_site_prebuilt))
    }

    fn empty_expected_prior_journal_blocks_resume(
        &self,
        session: &SubblockSession,
        runner: Runner,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        inspect_pkgs: &[Option<String>],
        listing: &super::subblock_exec::RunnerListing,
    ) -> bool {
        let jrunner = JournalRunner::from(runner);
        for pkg_opt in inspect_pkgs {
            if listing
                .by_member
                .get(pkg_opt)
                .is_none_or(BTreeSet::is_empty)
            {
                let spec =
                    self.non_rust_l2_spec(session, runner, pkg_opt.clone(), suite, nextest_profile);
                match session.load_valid_prior_journal(&spec, jrunner) {
                    Ok(Some((jkey, _, prior)))
                        if session.prior_journal_blocks_empty_expected(&jkey, &prior) =>
                    {
                        return true;
                    }
                    Ok(_) => {}
                    Err(_) => return true,
                }
            }
        }
        false
    }

    fn plan_non_rust_l2(&self, runner: Runner) -> Option<Vec<(Option<String>, L2Plan)>> {
        let suite = subblock_suite_for(&self.step_name, self.parent.form, self.parent.layer_enum());
        let nextest_profile = if self.step_name == "t2-suite" {
            "t2"
        } else {
            "ci"
        };
        let jrunner = JournalRunner::from(runner);
        let guard = self.parent.subblock.lock().ok()?;
        let session = guard.as_ref()?;
        let target_pkgs = self.non_rust_target_packages(session, runner);
        let mut inspect_pkgs = target_pkgs.clone();
        if !inspect_pkgs.iter().any(Option::is_none) {
            inspect_pkgs.push(None);
        }
        let any_prior = inspect_pkgs.iter().any(|pkg_opt| {
            let spec =
                self.non_rust_l2_spec(session, runner, pkg_opt.clone(), suite, nextest_profile);
            session
                .load_valid_prior_journal(&spec, jrunner)
                .ok()
                .flatten()
                .is_some()
        });
        if !any_prior {
            return None;
        }
        let listing = match session.list_expected_for_runner(
            runner,
            &self.step_name,
            Some(nextest_profile),
            &[],
        ) {
            Ok(l) => l,
            Err(err) => {
                output::error(&format!(
                    "warning: Level 2 {} listing unavailable for {} ({err:#}); running fresh",
                    runner.name(),
                    self.step_name
                ));
                return None;
            }
        };
        if self.empty_expected_prior_journal_blocks_resume(
            session,
            runner,
            suite,
            nextest_profile,
            &inspect_pkgs,
            &listing,
        ) {
            return None;
        }
        let mut out = Vec::with_capacity(target_pkgs.len());
        for pkg_opt in target_pkgs {
            if listing
                .by_member
                .get(&pkg_opt)
                .is_none_or(BTreeSet::is_empty)
            {
                continue;
            }
            let spec =
                self.non_rust_l2_spec(session, runner, pkg_opt.clone(), suite, nextest_profile);
            let pkg_slug = pkg_opt.as_deref().unwrap_or("unowned").replace('/', "_");
            let filter_dir = self
                .parent
                .root
                .join("target/t2-l2-filters")
                .join(format!("{}-{pkg_slug}", runner.name()));
            let pkg_paths: Vec<String> = pkg_opt.iter().cloned().collect();
            let plan = session
                .plan_l2_for_subblock(
                    spec,
                    jrunner,
                    &listing,
                    pkg_opt.as_deref(),
                    pkg_opt.as_deref(),
                    &pkg_paths,
                    &filter_dir,
                )
                .unwrap_or(L2Plan::RunFresh);
            out.push((pkg_opt, plan));
        }
        if !out.iter().any(|(_, p)| !matches!(p, L2Plan::RunFresh))
            || out
                .iter()
                .any(|(pkg, plan)| pkg.is_none() && matches!(plan, L2Plan::RunFresh))
        {
            return None;
        }
        Some(out)
    }

    fn materialize_completed_non_rust_l2(
        &self,
        runner: Runner,
        pkg_opt: Option<String>,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
        prefix: Option<&str>,
    ) -> Result<(), FatalGateError> {
        let jrunner = JournalRunner::from(runner);
        let docs_counts_dir = self.parent.root.join("target/docs-samples-counts");
        let pkg_slug = pkg_opt.as_deref().unwrap_or("unowned").replace('/', "_");
        let slug = format!("resumed-{}-{pkg_slug}", runner.name());
        let ev_rel = self
            .parent
            .next_evidence_dir_rel(&self.step_name, Some(&slug));
        let ev_abs = self.parent.root.join(&ev_rel);
        let report = {
            let guard = self.parent.subblock.lock().map_err(|_| FatalGateError {
                exit_code: 1,
                message: "sub-block session lock poisoned".to_owned(),
            })?;
            let Some(session) = guard.as_ref() else {
                return Ok(());
            };
            session
                .merge_subblock_journal(
                    jkey,
                    content_key,
                    jrunner,
                    &ev_abs,
                    Some(&slug),
                    Some(&slug),
                    None,
                    None,
                    Some(&docs_counts_dir),
                )
                .map_err(|err| FatalGateError {
                    exit_code: 1,
                    message: format!(
                        "failed merging completed L2 {} journal: {err:#}",
                        runner.name()
                    ),
                })?
        };
        if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
            dirs.push(ev_rel.clone());
        }
        self.parent.emit_line(
            prefix,
            &format!(
                "Gate step {}: resumed L2 sub-block {}:{} (complete from prior journal)",
                self.step_name,
                runner.name(),
                pkg_opt.as_deref().unwrap_or("::unowned")
            ),
        );
        if report.l1_promotion_allowed
            && let Ok(mut guard) = self.ran_non_rust.lock()
        {
            guard.push(RanNonRustUnit {
                runner,
                packages: Some(vec![pkg_opt.unwrap_or_else(|| "::unowned".to_owned())]),
                ev_dir: ev_rel,
                reused_at: Some(report.earliest_at),
            });
        }
        Ok(())
    }

    fn run_non_rust_l2_batches(
        &self,
        runner: Runner,
        pkg_opt: Option<&str>,
        (spec, jkey, content_key): (
            &super::subblock_key::SubblockSpec,
            &super::journal::JournalKey,
            &super::subblock_key::ContentKey,
        ),
        invocations: &[Vec<(String, String)>],
        base_env: &[(String, String)],
        (label, log_path, junit_abs, prefix): (&str, &Path, Option<&Path>, Option<&str>),
    ) -> Result<Option<i32>, FatalGateError> {
        let jrunner = JournalRunner::from(runner);
        let docs_counts_dir = self.parent.root.join("target/docs-samples-counts");
        let suite_arg = if self.step_name == "t2-suite" {
            "t2"
        } else {
            "pre-merge"
        };
        let only_flag = format!("--{}-only", runner.name());
        let pkg_slug = pkg_opt.unwrap_or("unowned").replace('/', "_");
        let mut batch_failed = 0_i32;
        for (idx, filter_env) in invocations.iter().enumerate() {
            if self.parent.interrupted() {
                return Ok(None);
            }
            let attempt_slug = format!("l2-{}-{pkg_slug}-b{idx}", runner.name());
            let attempt_ev_rel = format!("target/t2-l2-attempts/{}-{attempt_slug}", self.step_name);
            let attempt_ev_abs = self.parent.root.join(&attempt_ev_rel);
            let _ = std::fs::remove_dir_all(&attempt_ev_abs);
            let _ = std::fs::create_dir_all(&attempt_ev_abs);

            let mut env_owned = base_env.to_vec();
            env_owned.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), attempt_ev_rel));
            env_owned.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), self.step_name.clone()));
            env_owned.push(("GOODFETCH_EVIDENCE_CHUNK".to_owned(), attempt_slug));
            env_owned.extend(filter_env.iter().cloned());
            let env_pairs: Vec<(&str, &str)> = env_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();

            let mut cmd_args = vec!["test".to_owned(), suite_arg.to_owned(), only_flag.clone()];
            if let Some(pkg) = pkg_opt {
                cmd_args.push(pkg.to_owned());
            }
            let (rc, _) = self.parent.run_timed(
                &format!("{label}-{pkg_slug}-b{idx}"),
                prefix,
                &cmd_args,
                &env_pairs,
                Some(log_path),
            )?;
            let interrupted = self.parent.interrupted();
            let xml_src = resolve_existing_xml(
                &attempt_ev_abs.join(format!("{}.xml", runner.name())),
                junit_abs,
            );
            if let Some(ref xml_path) = xml_src
                && let Ok(guard) = self.parent.subblock.lock()
                && let Some(session) = guard.as_ref()
            {
                let _ = session.record_subblock_junit_attempt(
                    spec,
                    jkey,
                    content_key,
                    jrunner,
                    xml_path,
                    rc,
                    interrupted,
                    AttemptSideFragments {
                        insta_refs: None,
                        test_records_dir: None,
                        docs_samples_counts_dir: docs_counts_dir
                            .is_dir()
                            .then_some(docs_counts_dir.as_path()),
                    },
                    SubblockSession::current_unix_secs(),
                );
            }
            if interrupted {
                return Ok(None);
            }
            if rc != 0 && batch_failed == 0 {
                batch_failed = rc;
            }
        }
        Ok(Some(batch_failed))
    }

    fn run_resumed_non_rust_package(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        pkg_opt: Option<&str>,
        plan: &super::subblock_exec::L2ResumePlan,
        base_env: &[(String, String)],
        io: (&str, &Path, Option<&Path>, Option<&str>),
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let (label, log_path, junit_abs, prefix) = io;
        let jrunner = JournalRunner::from(runner);
        let docs_counts_dir = self.parent.root.join("target/docs-samples-counts");
        let pkg_slug = pkg_opt.unwrap_or("unowned").replace('/', "_");
        let batch_dir = self
            .parent
            .root
            .join("target/t2-l2-filters")
            .join(format!("{}-{pkg_slug}", runner.name()));
        let invocations = materialize_filter_invocations(jrunner, &plan.filter_plan, &batch_dir)
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed writing L2 {} filter files: {err:#}", runner.name()),
            })?;
        self.parent.emit_line(
            prefix,
            &format!(
                "Gate step {}: resuming L2 sub-block {}:{} ({} passed, running {} remaining in {} batch(es))",
                self.step_name,
                runner.name(),
                pkg_opt.unwrap_or("::unowned"),
                plan.passed_count,
                plan.remaining_count,
                invocations.len()
            ),
        );
        let Some(batch_failed) = self.run_non_rust_l2_batches(
            runner,
            pkg_opt,
            (&plan.spec, &plan.jkey, &plan.content_key),
            &invocations,
            base_env,
            io,
        )?
        else {
            return Ok(None);
        };
        let Some((batch_failed, did_isolated_retry)) = self.maybe_retry_resumed_non_rust_package(
            runner,
            pkg_opt,
            plan,
            base_env,
            io,
            batch_failed,
        )?
        else {
            return Ok(None);
        };
        let merged_slug = format!("resumed-{}-{pkg_slug}", runner.name());
        let merged_ev_rel = self
            .parent
            .next_evidence_dir_rel(&self.step_name, Some(&merged_slug));
        let Some(report) = self.merge_non_rust_journal_evidence(
            runner,
            &plan.jkey,
            &plan.content_key,
            &merged_slug,
            &merged_ev_rel,
            &docs_counts_dir,
        )?
        else {
            return Ok(None);
        };
        let merged_rc = if batch_failed == 0 && report.failures == 0 && report.errors == 0 {
            0
        } else if batch_failed != 0 {
            batch_failed
        } else {
            1
        };
        let l1_record = if report.l1_promotion_allowed && !did_isolated_retry {
            NonRustL1Record::Explicit {
                packages: Some(vec![pkg_opt.unwrap_or("::unowned").to_owned()]),
                reused_at: Some(report.earliest_at),
            }
        } else {
            NonRustL1Record::Skip
        };
        let unit_res = self.finalize_unit(
            request,
            runner.name(),
            label,
            Some(&merged_ev_rel),
            log_path.to_path_buf(),
            junit_abs,
            merged_rc,
            0,
            l1_record,
        )?;
        Ok(Some(unit_res))
    }

    fn merge_non_rust_journal_evidence(
        &self,
        runner: Runner,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
        merged_slug: &str,
        merged_ev_rel: &str,
        docs_counts_dir: &Path,
    ) -> Result<Option<super::journal::MergeJunitReport>, FatalGateError> {
        let report = {
            let guard = self.parent.subblock.lock().map_err(|_| FatalGateError {
                exit_code: 1,
                message: "sub-block session lock poisoned".to_owned(),
            })?;
            let Some(session) = guard.as_ref() else {
                return Ok(None);
            };
            session
                .merge_subblock_journal(
                    jkey,
                    content_key,
                    JournalRunner::from(runner),
                    &self.parent.root.join(merged_ev_rel),
                    Some(merged_slug),
                    Some(merged_slug),
                    None,
                    None,
                    Some(docs_counts_dir),
                )
                .map_err(|err| FatalGateError {
                    exit_code: 1,
                    message: format!(
                        "failed merging resumed L2 {} journal: {err:#}",
                        runner.name()
                    ),
                })?
        };
        if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
            dirs.push(merged_ev_rel.to_owned());
        }
        Ok(Some(report))
    }

    fn maybe_retry_resumed_non_rust_package(
        &self,
        runner: Runner,
        pkg_opt: Option<&str>,
        plan: &super::subblock_exec::L2ResumePlan,
        base_env: &[(String, String)],
        io: (&str, &Path, Option<&Path>, Option<&str>),
        current_rc: i32,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        if self.step_name != "t2-suite" || current_rc == 0 || self.parent.interrupted() {
            return Ok(Some((current_rc, false)));
        }
        let Some(retry_plan) = self.inspect_non_rust_journal_retry(
            runner,
            pkg_opt,
            &plan.spec,
            &plan.jkey,
            &plan.content_key,
        ) else {
            return Ok(Some((current_rc, false)));
        };
        if !try_reserve_retry_budget(&self.isolated_retry_budget, retry_plan.new_failures.len()) {
            return Ok(Some((current_rc, false)));
        }
        self.mark_retried(runner, pkg_opt);
        let jrunner = JournalRunner::from(runner);
        let pkg_display = pkg_opt.unwrap_or("::unowned");
        let pkg_slug = pkg_opt.unwrap_or("unowned").replace('/', "_");
        let test_list = retry_plan.new_failures.join(", ");
        output::error(&format!(
            "t2-suite: isolated new-failure ({} test(s)) in {}:{pkg_display} [{test_list}]; retrying 1x via L2 filter",
            retry_plan.new_failures.len(),
            runner.name()
        ));
        let retry_batch_dir = self
            .parent
            .root
            .join("target/t2-l2-filters")
            .join(format!("retry-{}-{pkg_slug}", runner.name()));
        let Ok(retry_invocations) =
            materialize_filter_invocations(jrunner, &retry_plan.filter_plan, &retry_batch_dir)
        else {
            return Ok(Some((current_rc, true)));
        };
        let Some(retry_rc) = self.run_non_rust_l2_batches(
            runner,
            pkg_opt,
            (&retry_plan.spec, &retry_plan.jkey, &retry_plan.content_key),
            &retry_invocations,
            base_env,
            io,
        )?
        else {
            return Ok(None);
        };
        if retry_rc == 0 {
            output::error(&format!(
                "t2-suite: 1x targeted retry PASSED for {}:{pkg_display} [{test_list}] (logged as flaky-candidate in resume-audit.tsv & raw-attempts/; L1 cache promotion blocked)",
                runner.name()
            ));
        } else {
            output::error(&format!(
                "t2-suite: 1x targeted retry FAILED (stayed red) for {}:{pkg_display} [{test_list}]; failing immediately",
                runner.name()
            ));
        }
        Ok(Some((retry_rc, true)))
    }

    fn mark_retried(&self, runner: Runner, pkg_opt: Option<&str>) {
        if let Ok(mut set) = self.retried_subblocks.lock() {
            set.insert(format!(
                "{}:{}",
                runner.name(),
                pkg_opt.unwrap_or("::unowned")
            ));
        }
    }

    fn inspect_non_rust_journal_retry(
        &self,
        runner: Runner,
        pkg_opt: Option<&str>,
        spec: &super::subblock_key::SubblockSpec,
        jkey: &super::journal::JournalKey,
        content_key: &super::subblock_key::ContentKey,
    ) -> Option<IsolatedRetryPlan> {
        let key = format!("{}:{}", runner.name(), pkg_opt.unwrap_or("::unowned"));
        let already = self
            .retried_subblocks
            .lock()
            .is_ok_and(|set| set.contains(&key));
        let guard = self.parent.subblock.lock().ok()?;
        let session = guard.as_ref()?;
        let pkg_slug = pkg_opt.unwrap_or("unowned").replace('/', "_");
        let filter_dir = self
            .parent
            .root
            .join("target/t2-l2-filters")
            .join(format!("retry-{}-{pkg_slug}", runner.name()));
        let pkg_paths: Vec<String> = pkg_opt.map(str::to_owned).into_iter().collect();
        session
            .inspect_journal_isolated_retry(
                spec.clone(),
                jkey,
                content_key,
                JournalRunner::from(runner),
                pkg_opt,
                &pkg_paths,
                &filter_dir,
                already,
            )
            .ok()
            .flatten()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "retrying isolated t2-suite non-Rust failures coordinates runner, packages, evidence dir replacement, XML, base env, and IO"
    )]
    fn maybe_retry_isolated_non_rust(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        packages: Option<&[String]>,
        ev_dir: &str,
        xml_path: &Path,
        base_env: &[(String, String)],
        io: (&str, &Path, Option<&Path>, Option<&str>),
        elapsed: u64,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        if self.step_name != "t2-suite"
            || !self
                .parent
                .require_evidence_manifest(&self.step_name, ev_dir)
            || !self
                .parent
                .check_worktree_clean(&format!("{} {}", self.step_name, runner.name()))
        {
            return Ok(None);
        }
        match crate::junit::manifest::read_manifest(&self.parent.root.join(ev_dir)) {
            Ok(manifest) if manifest.non_test_failures.is_empty() => {}
            _ => return Ok(None),
        }
        let (label, log_path, junit_abs, prefix) = io;
        let suite = subblock_suite_for(&self.step_name, self.parent.form, self.parent.layer_enum());
        let filter_root = self.parent.root.join("target/t2-l2-filters");
        let retried_snapshot = self
            .retried_subblocks
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let retry_plan = {
            let Ok(guard) = self.parent.subblock.lock() else {
                return Ok(None);
            };
            let Some(session) = guard.as_ref() else {
                return Ok(None);
            };
            match session.inspect_non_rust_isolated_retries(
                &self.step_name,
                suite,
                "t2",
                runner,
                packages,
                Some(self.docs_site_prebuilt),
                xml_path,
                &filter_root,
                &retried_snapshot,
            ) {
                Ok(Some(plan)) => plan,
                Ok(None) | Err(_) => return Ok(None),
            }
        };
        let total_new: usize = retry_plan
            .retries
            .iter()
            .map(|(_, p)| p.new_failures.len())
            .sum();
        if !try_reserve_retry_budget(&self.isolated_retry_budget, total_new) {
            return Ok(None);
        }

        // Replace raw attempt-1 evidence dir with clean sibling dirs + merged retry dirs.
        if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
            dirs.retain(|d| d != ev_dir);
        }
        let _ = std::fs::remove_dir_all(self.parent.root.join(ev_dir));

        let mut acc = NonRustL2Acc::default();
        self.stage_non_rust_retry_siblings(
            request,
            runner,
            &retry_plan.siblings,
            (label, log_path, junit_abs),
            &mut acc,
        )?;
        for (pkg_opt, plan) in &retry_plan.retries {
            let Some(unit_res) = self.run_one_isolated_non_rust_retry(
                request,
                runner,
                pkg_opt.as_deref(),
                plan,
                &filter_root,
                base_env,
                (label, log_path, junit_abs, prefix),
            )?
            else {
                return Ok(Some(interrupted_result(143, elapsed, Some(log_path), true)));
            };
            acc.merge(unit_res);
        }

        Ok(Some(acc.finish(
            elapsed,
            log_path,
            request.node.junit_path.clone(),
        )))
    }

    fn stage_non_rust_retry_siblings(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        siblings: &[super::subblock_exec::SiblingPackageEvidence],
        (label, log_path, junit_abs): (&str, &Path, Option<&Path>),
        acc: &mut NonRustL2Acc,
    ) -> Result<(), FatalGateError> {
        for sibling in siblings {
            let pkg_slug = sibling
                .package
                .as_deref()
                .unwrap_or("unowned")
                .replace('/', "_");
            let slug = format!("kept-{}-{pkg_slug}", runner.name());
            let kept_rel = self
                .parent
                .next_evidence_dir_rel(&self.step_name, Some(&slug));
            let kept_abs = self.parent.root.join(&kept_rel);
            let status = i32::from(sibling.had_failure);
            stage_single_runner_evidence_with_status(
                &kept_abs,
                &self.step_name,
                &slug,
                runner.name(),
                &sibling.xml,
                status,
            )
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!(
                    "failed staging sibling {} evidence for {}: {err:#}",
                    runner.name(),
                    sibling.package.as_deref().unwrap_or("::unowned")
                ),
            })?;
            if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
                dirs.push(kept_rel.clone());
            }
            let l1_record = if sibling.had_failure {
                NonRustL1Record::Skip
            } else {
                NonRustL1Record::Explicit {
                    packages: Some(vec![
                        sibling
                            .package
                            .clone()
                            .unwrap_or_else(|| "::unowned".to_owned()),
                    ]),
                    reused_at: None,
                }
            };
            let sib_res = self.finalize_unit(
                request,
                runner.name(),
                label,
                Some(&kept_rel),
                log_path.to_path_buf(),
                junit_abs,
                status,
                0,
                l1_record,
            )?;
            acc.merge(sib_res);
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "executing a single isolated non-Rust retry runs the 1x filtered batch, merges raw attempts, and finalizes unit"
    )]
    fn run_one_isolated_non_rust_retry(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        pkg_opt: Option<&str>,
        plan: &IsolatedRetryPlan,
        filter_root: &Path,
        base_env: &[(String, String)],
        (label, log_path, junit_abs, prefix): (&str, &Path, Option<&Path>, Option<&str>),
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let jrunner = JournalRunner::from(runner);
        let docs_counts_dir = self.parent.root.join("target/docs-samples-counts");
        self.mark_retried(runner, pkg_opt);
        let pkg_display = pkg_opt.unwrap_or("::unowned");
        let pkg_slug = pkg_opt.unwrap_or("unowned").replace('/', "_");
        let test_list = plan.new_failures.join(", ");
        output::error(&format!(
            "t2-suite: isolated new-failure ({} test(s)) in {}:{pkg_display} [{test_list}]; retrying 1x via L2 filter",
            plan.new_failures.len(),
            runner.name()
        ));
        let batch_dir = filter_root.join(format!("retry-{}-{pkg_slug}", runner.name()));
        let invocations = materialize_filter_invocations(jrunner, &plan.filter_plan, &batch_dir)
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!(
                    "failed writing isolated retry {} filter files: {err:#}",
                    runner.name()
                ),
            })?;
        let Some(retry_rc) = self.run_non_rust_l2_batches(
            runner,
            pkg_opt,
            (&plan.spec, &plan.jkey, &plan.content_key),
            &invocations,
            base_env,
            (label, log_path, junit_abs, prefix),
        )?
        else {
            return Ok(None);
        };
        let merged_slug = format!("retried-{}-{pkg_slug}", runner.name());
        let merged_ev_rel = self
            .parent
            .next_evidence_dir_rel(&self.step_name, Some(&merged_slug));
        let Some(report) = self.merge_non_rust_journal_evidence(
            runner,
            &plan.jkey,
            &plan.content_key,
            &merged_slug,
            &merged_ev_rel,
            &docs_counts_dir,
        )?
        else {
            return Ok(None);
        };
        let merged_rc = if retry_rc == 0 && report.failures == 0 && report.errors == 0 {
            0
        } else if retry_rc != 0 {
            retry_rc
        } else {
            1
        };
        if retry_rc == 0 {
            output::error(&format!(
                "t2-suite: 1x targeted retry PASSED for {}:{pkg_display} [{test_list}] (logged as flaky-candidate in resume-audit.tsv & raw-attempts/; L1 cache promotion blocked)",
                runner.name()
            ));
        } else {
            output::error(&format!(
                "t2-suite: 1x targeted retry FAILED (stayed red) for {}:{pkg_display} [{test_list}]; failing immediately",
                runner.name()
            ));
        }
        // Never promote retried package into L1 cache (ADR 0064).
        let unit_res = self.finalize_unit(
            request,
            runner.name(),
            label,
            Some(&merged_ev_rel),
            log_path.to_path_buf(),
            junit_abs,
            merged_rc,
            0,
            NonRustL1Record::Skip,
        )?;
        Ok(Some(unit_res))
    }

    fn record_fresh_non_rust_attempt(
        &self,
        unit: &str,
        ev_dir: Option<&str>,
        junit_abs: Option<&Path>,
        raw_status: i32,
        interrupted: bool,
    ) -> Option<PathBuf> {
        let runner = Runner::from_name(unit)?;
        if !self.parent.has_subblock_session() {
            return None;
        }
        let ev_xml = ev_dir.map(|d| {
            self.parent
                .root
                .join(d)
                .join(format!("{}.xml", runner.name()))
        });
        let xml_path = ev_xml
            .as_deref()
            .filter(|p| p.is_file())
            .or_else(|| junit_abs.filter(|p| p.is_file()))?;
        let packages = self.scope_packages_for(runner);
        self.record_non_rust_journal_attempt(
            runner,
            packages.as_deref(),
            xml_path,
            raw_status,
            interrupted,
        );
        Some(xml_path.to_path_buf())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "helper isolates fresh non-Rust retry env setup from NonRustSubExecutor::execute"
    )]
    fn maybe_retry_fresh_non_rust_unit(
        &self,
        request: &StepExecutionRequest,
        unit: &str,
        raw_status: i32,
        ev_dir: Option<&str>,
        xml_src: Option<&Path>,
        io: (&str, &Path, Option<&Path>, Option<&str>),
        elapsed: u64,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        if self.step_name != "t2-suite" || raw_status == 0 {
            return Ok(None);
        }
        let (Some(runner), Some(ev_dir_str), Some(xml_path)) =
            (Runner::from_name(unit), ev_dir, xml_src)
        else {
            return Ok(None);
        };
        let packages = self.scope_packages_for(runner);
        let mut retry_base_env = self.extra_env.clone();
        retry_base_env.extend(request.node.env_overrides.iter().cloned());
        self.parent
            .t2_flags
            .append_t2_env(Some(runner), &mut retry_base_env);
        self.maybe_retry_isolated_non_rust(
            request,
            runner,
            packages.as_deref(),
            ev_dir_str,
            xml_path,
            &retry_base_env,
            io,
            elapsed,
        )
    }

    fn run_fresh_non_rust_packages(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        fresh_pkgs: &[Option<String>],
        base_env: &[(String, String)],
        (label, log_path, junit_abs, prefix): (&str, &Path, Option<&Path>, Option<&str>),
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let suite_arg = if self.step_name == "t2-suite" {
            "t2"
        } else {
            "pre-merge"
        };
        let (cmd_args, pkg_slice) = build_fresh_non_rust_args(suite_arg, runner, fresh_pkgs);
        let ev_dir = self
            .parent
            .allocate_evidence_dir(&self.step_name, Some(runner.name()));
        if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
            dirs.push(ev_dir.clone());
        }
        let mut env_owned = base_env.to_vec();
        env_owned.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), ev_dir.clone()));
        env_owned.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), self.step_name.clone()));
        env_owned.push((
            "GOODFETCH_EVIDENCE_CHUNK".to_owned(),
            runner.name().to_owned(),
        ));
        let env_pairs: Vec<(&str, &str)> = env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let (raw_status, elapsed) =
            self.parent
                .run_timed(label, prefix, &cmd_args, &env_pairs, Some(log_path))?;
        let xml_src = resolve_existing_xml(
            &self
                .parent
                .root
                .join(&ev_dir)
                .join(format!("{}.xml", runner.name())),
            junit_abs,
        );
        if let Some(ref xml_path) = xml_src {
            self.record_non_rust_journal_attempt(
                runner,
                pkg_slice.as_deref(),
                xml_path,
                raw_status,
                self.parent.interrupted(),
            );
        }
        if self.parent.interrupted() {
            return Ok(None);
        }
        if self.step_name == "t2-suite"
            && raw_status != 0
            && let Some(ref xml_path) = xml_src
            && let Some(retried) = self.maybe_retry_isolated_non_rust(
                request,
                runner,
                pkg_slice.as_deref(),
                &ev_dir,
                xml_path,
                base_env,
                (label, log_path, junit_abs, prefix),
                elapsed,
            )?
        {
            return Ok(Some(retried));
        }
        self.finalize_unit(
            request,
            runner.name(),
            label,
            Some(&ev_dir),
            log_path.to_path_buf(),
            junit_abs,
            raw_status,
            elapsed,
            NonRustL1Record::Explicit {
                packages: pkg_slice,
                reused_at: None,
            },
        )
        .map(Some)
    }

    fn try_execute_with_l2(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        label: &str,
        log_path: &Path,
        junit_abs: Option<&Path>,
        prefix: Option<&str>,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let Some(plans) = self.plan_non_rust_l2(runner) else {
            return Ok(None);
        };
        let start = Instant::now();
        let mut acc = NonRustL2Acc::default();
        let mut fresh_pkgs: Vec<Option<String>> = Vec::new();
        let mut base_env = self.extra_env.clone();
        base_env.extend(request.node.env_overrides.iter().cloned());
        if self.step_name == "t2-suite" {
            self.parent
                .t2_flags
                .append_t2_env(Some(runner), &mut base_env);
        }

        for (pkg_opt, plan) in plans {
            if self.parent.interrupted() || acc.is_halted() {
                break;
            }
            match plan {
                L2Plan::RunFresh => fresh_pkgs.push(pkg_opt),
                L2Plan::Complete {
                    jkey, content_key, ..
                } => {
                    self.materialize_completed_non_rust_l2(
                        runner,
                        pkg_opt,
                        &jkey,
                        &content_key,
                        prefix,
                    )?;
                }
                L2Plan::Resume(plan) => {
                    let Some(unit_res) = self.run_resumed_non_rust_package(
                        request,
                        runner,
                        pkg_opt.as_deref(),
                        &plan,
                        &base_env,
                        (label, log_path, junit_abs, prefix),
                    )?
                    else {
                        return Ok(Some(interrupted_result(
                            143,
                            start.elapsed().as_secs(),
                            Some(log_path),
                            true,
                        )));
                    };
                    acc.merge(unit_res);
                }
            }
        }

        if !fresh_pkgs.is_empty() && !self.parent.interrupted() && !acc.is_halted() {
            let Some(unit_res) = self.run_fresh_non_rust_packages(
                request,
                runner,
                &fresh_pkgs,
                &base_env,
                (label, log_path, junit_abs, prefix),
            )?
            else {
                return Ok(Some(interrupted_result(
                    143,
                    start.elapsed().as_secs(),
                    Some(log_path),
                    true,
                )));
            };
            acc.merge(unit_res);
        }

        Ok(Some(acc.finish(
            start.elapsed().as_secs(),
            log_path,
            request.node.junit_path.clone(),
        )))
    }
}

struct DoctestL2Plan {
    krate: String,
    passed_count: usize,
    remaining_count: usize,
    filter_plan: super::journal::ResumeFilterPlan,
}

#[derive(Default)]
struct NonRustL2Acc {
    overall_raw: i32,
    any_waived: bool,
    halt_kind: HaltKind,
    breaker_reason: Option<String>,
}

impl NonRustL2Acc {
    fn is_halted(&self) -> bool {
        self.halt_kind.is_halted()
    }

    fn merge(&mut self, unit_res: RawExecutionResult) {
        if unit_res.record_status == RecordStatus::Waived {
            self.any_waived = true;
        } else if unit_res.effective_status != 0 && self.overall_raw == 0 {
            self.overall_raw = unit_res.effective_status;
        }
        if unit_res.halt_kind.is_halted() {
            self.halt_kind = unit_res.halt_kind;
            self.breaker_reason = unit_res.breaker_reason;
        }
    }

    fn finish(
        self,
        elapsed: u64,
        log_path: &Path,
        junit_path: Option<PathBuf>,
    ) -> RawExecutionResult {
        let record_status = if self.overall_raw != 0 || self.halt_kind.is_halted() {
            RecordStatus::Fail
        } else if self.any_waived {
            RecordStatus::Waived
        } else {
            RecordStatus::Pass
        };
        let effective_status = effective_exit(record_status, self.overall_raw);
        RawExecutionResult {
            raw_exit_status: self.overall_raw,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(
                effective_status,
                record_status,
                self.halt_kind.is_halted(),
            ),
            log_path: Some(log_path.to_path_buf()),
            junit_path,
            halt_kind: self.halt_kind,
            breaker_reason: self.breaker_reason,
            record_evidence: Vec::new(),
            ran_test_step: true,
            interrupted: false,
        }
    }
}

impl StepExecutor for NonRustSubExecutor {
    fn execute(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let unit = request.node.name.as_str();
        let label = format!("{}-{unit}", self.step_name);
        let log_path = self.parent.root.join(format!("target/t2-logs/{label}.log"));
        let junit_abs = request
            .node
            .junit_path
            .as_ref()
            .map(|rel| self.parent.root.join(rel));
        let prefix = (self.parent.budget_cores >= NON_RUST_OVERLAP_MIN_CORES
            && unit != "docs-samples-check")
            .then_some(unit);

        if let Some(runner) = Runner::from_name(unit)
            && self.parent.has_subblock_session()
            && let Some(l2_result) = self.try_execute_with_l2(
                request,
                runner,
                &label,
                &log_path,
                junit_abs.as_deref(),
                prefix,
            )?
        {
            return Ok(l2_result);
        }

        let mut env_owned = self.extra_env.clone();
        env_owned.extend(request.node.env_overrides.iter().cloned());
        if self.step_name == "t2-suite" {
            self.parent
                .t2_flags
                .append_t2_env(Runner::from_name(unit), &mut env_owned);
        }
        let ev_dir = (unit != "docs-samples-check").then(|| {
            let dir = self
                .parent
                .allocate_evidence_dir(&self.step_name, Some(unit));
            if let Ok(mut dirs) = self.step_evidence_dirs.lock() {
                dirs.push(dir.clone());
            }
            env_owned.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), dir.clone()));
            env_owned.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), self.step_name.clone()));
            env_owned.push(("GOODFETCH_EVIDENCE_CHUNK".to_owned(), unit.to_owned()));
            dir
        });
        let env_pairs: Vec<(&str, &str)> = env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let just_args = sanitize_non_rust_just_args(&request.node.just);
        let (raw_status, elapsed) =
            self.parent
                .run_timed(&label, prefix, &just_args, &env_pairs, Some(&log_path))?;
        let interrupted = self.parent.interrupted();
        let fresh_xml_src = self.record_fresh_non_rust_attempt(
            unit,
            ev_dir.as_deref(),
            junit_abs.as_deref(),
            raw_status,
            interrupted,
        );
        if interrupted {
            return Ok(interrupted_result(
                raw_status,
                elapsed,
                Some(&log_path),
                unit != "docs-samples-check",
            ));
        }
        if let Some(retried) = self.maybe_retry_fresh_non_rust_unit(
            request,
            unit,
            raw_status,
            ev_dir.as_deref(),
            fresh_xml_src.as_deref(),
            (&label, &log_path, junit_abs.as_deref(), prefix),
            elapsed,
        )? {
            return Ok(retried);
        }

        self.finalize_unit(
            request,
            unit,
            &label,
            ev_dir.as_deref(),
            log_path,
            junit_abs.as_deref(),
            raw_status,
            elapsed,
            NonRustL1Record::Scope,
        )
    }

    fn terminate_active(&self) {
        self.parent.active_groups.terminate_all();
    }

    fn stop_signal(&self) -> Option<i32> {
        let sig = STOP_SIGNAL.load(Ordering::SeqCst);
        (sig != 0).then_some(sig)
    }

    fn on_non_executed(&self, outcome: &StepOutcome) {
        self.parent.on_non_executed(outcome);
    }
}

impl ProcessStepExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for standard gate step outcomes"
    )]
    fn finalize_standard_step(
        &self,
        request: &StepExecutionRequest,
        step: &str,
        ev_dir: Option<&str>,
        log_opt: Option<&Path>,
        raw_status: i32,
        elapsed: u64,
        started_epoch: i64,
        ran_test: bool,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let mut status = raw_status;
        let step_evidence_dirs: Vec<String> = ev_dir.map(str::to_owned).into_iter().collect();
        let manifest_missing = ev_dir.is_some_and(|dir| !self.require_evidence_manifest(step, dir));
        if manifest_missing && status == 0 {
            status = 1;
        }
        let dirty_tree = !self.check_worktree_clean(step);
        if dirty_tree && status == 0 {
            status = 1;
        }
        let inv_failed = ev_dir.is_some()
            && !manifest_missing
            && !dirty_tree
            && !self.inventory_check(
                step,
                request.plan_members_raw.as_deref(),
                &step_evidence_dirs,
                None,
            );
        if inv_failed && status == 0 {
            status = 1;
        }

        let mut record_status = if status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        if self.form == Form::T2
            && request.node.stage == Stage::T2Integration
            && step == "smoke-journeys"
            && !manifest_missing
            && !dirty_tree
        {
            let ev_path = ev_dir.map(|d| self.root.join(d));
            let outcome = self.evaluate_t2_ratchet(step, status, ev_path.as_deref(), inv_failed)?;
            record_status = ratchet_to_record_status(outcome);
        }

        let (halt_kind, breaker_reason) = if dirty_tree {
            (
                HaltKind::DirtyWorktree,
                self.is_dirty_halted()
                    .or_else(|| Some(format!("worktree dirtied by {step}"))),
            )
        } else if record_status != RecordStatus::Pass
            && request.node.stage == Stage::T2Integration
            && self.fail_fast
            && let Some(reason) =
                self.check_t2_circuit_breaker(step, raw_status, log_opt, None, &step_evidence_dirs)
        {
            record_status = RecordStatus::Fail;
            (HaltKind::CircuitBreaker, Some(reason))
        } else {
            (HaltKind::None, None)
        };
        let effective_status = effective_exit(record_status, status);
        let evidence = if record_status != RecordStatus::Pass && step == "stress" {
            stress_record_evidence(&self.root, started_epoch)
        } else {
            Vec::new()
        };

        Ok(RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(effective_status, record_status, halt_kind.is_halted()),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halt_kind,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: ran_test,
            interrupted: false,
        })
    }

    fn capture_gate_variables(&self) -> String {
        let script = self.root.join("ci/gate-variables.sh");
        if script.is_file() {
            let mut cmd = Command::new("bash");
            cmd.arg(&script).current_dir(&self.root);
            host::strip_launcher_internal_vars(&mut cmd);
            if let Ok(out) = cmd.output()
                && out.status.success()
            {
                return String::from_utf8_lossy(&out.stdout).into_owned();
            }
        }
        let mut pairs: Vec<String> = std::env::vars()
            .filter(|(k, _)| is_fallback_gate_variable(k))
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        pairs.sort();
        pairs.join("\n")
    }

    fn lookup_planned_docs_site_axe(
        &self,
        missing_rel: &str,
        missing_abs: &Path,
    ) -> Result<DocsAxePlan, FatalGateError> {
        let variables = self.capture_gate_variables();
        let now = jiff::Timestamp::now().as_second().to_string();
        let mut lookup_args = vec![
            "_gate-docs-axe".to_owned(),
            "lookup".to_owned(),
            "--records".to_owned(),
            self.records.clone(),
            "--head".to_owned(),
            self.planned_head.clone(),
            "--form".to_owned(),
            self.form_str().to_owned(),
            "--layer".to_owned(),
            self.layer.clone(),
            "--now".to_owned(),
            now,
            "--environment".to_owned(),
            variables,
            "--write-missing-pages".to_owned(),
            missing_rel.to_owned(),
        ];
        if self.cache_env.full || self.cache_env.no_resume {
            lookup_args.push("--full".to_owned());
        }
        if self.observe_t2 {
            lookup_args.push("--observe-t2".to_owned());
        }
        if std::env::var_os("GOODFETCH_T3_MODE").is_some_and(|v| !v.is_empty()) {
            lookup_args.push("--t3-mode".to_owned());
        }
        let out = self
            .build_just_command(&lookup_args, &[])
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_gate-docs-axe lookup`: {err}"),
            })?;
        if !out.status.success() {
            if !out.stderr.is_empty() {
                output::error(&String::from_utf8_lossy(&out.stderr));
            }
            let code = out.status.code().unwrap_or(1);
            return Ok(DocsAxePlan::Early(docs_axe_failed_result(code, 0, true)));
        }
        let kv = KeyValues::parse(&String::from_utf8_lossy(&out.stdout));
        let key = kv.require("content_key")?.to_owned();
        let seed = kv.require("seed")?.to_owned();
        let hit = kv.require("hit")?;
        let reason = kv.require("reason")?;
        let total_pages: usize = kv.require("total_pages")?.parse().unwrap_or(0);
        let reused_pages: usize = kv.require("reused_pages")?.parse().unwrap_or(0);
        let missing_pages: usize = kv.require("missing_pages")?.parse().unwrap_or(0);
        if hit == "true" {
            return self.reused_docs_site_axe_plan(&kv, key, reason, total_pages, reused_pages);
        }
        let use_incremental =
            missing_pages > 0 && missing_pages < total_pages && missing_abs.is_file();
        if use_incremental {
            self.emit_line(
                None,
                &format!(
                    "Gate step docs-site-axe: auditing {missing_pages}/{total_pages} changed/added/expired next page(s) ({reused_pages} reused from signed ledger)"
                ),
            );
        }
        Ok(DocsAxePlan::Audit {
            key,
            seed,
            use_incremental,
        })
    }

    fn reused_docs_site_axe_plan(
        &self,
        kv: &KeyValues,
        key: String,
        reason: &str,
        total_pages: usize,
        reused_pages: usize,
    ) -> Result<DocsAxePlan, FatalGateError> {
        let origin = kv.require("origin")?.to_owned();
        let tree = kv.require("tree")?.to_owned();
        let at = kv.require("at")?.to_owned();
        let by = kv.require("by")?.to_owned();
        let key_short = &key[..key.len().min(12)];
        let origin_short = &origin[..origin.len().min(10)];
        self.emit_line(
            None,
            &format!(
                "Gate step docs-site-axe: reused signed accessibility passes ({reused_pages}/{total_pages} pages, {key_short}) from {origin_short} ({reason})"
            ),
        );
        Ok(DocsAxePlan::Early(RawExecutionResult {
            raw_exit_status: 0,
            effective_status: 0,
            record_status: RecordStatus::Pass,
            elapsed_secs: 0,
            failure_class: FailureClass::None,
            log_path: None,
            junit_path: None,
            halt_kind: HaltKind::None,
            breaker_reason: None,
            record_evidence: vec![
                "--content-key".to_owned(),
                key,
                "--reused-origin".to_owned(),
                origin,
                "--reused-tree".to_owned(),
                tree,
                "--reused-at".to_owned(),
                at,
                "--reused-by".to_owned(),
                by,
            ],
            ran_test_step: true,
            interrupted: false,
        }))
    }

    fn resolve_docs_site_axe_plan(
        &self,
        missing_rel: &str,
        missing_abs: &Path,
    ) -> Result<DocsAxePlan, FatalGateError> {
        if self.run_mode.is_planned() && self.planned_head != "none" {
            return self.lookup_planned_docs_site_axe(missing_rel, missing_abs);
        }
        let out = self
            .build_just_command(&["_gate-docs-axe".to_owned(), "key".to_owned()], &[])
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_gate-docs-axe key`: {err}"),
            })?;
        if !out.status.success() {
            if !out.stderr.is_empty() {
                output::error(&String::from_utf8_lossy(&out.stderr));
            }
            let code = out.status.code().unwrap_or(1);
            return Ok(DocsAxePlan::Early(docs_axe_failed_result(code, 0, true)));
        }
        let kv = KeyValues::parse(&String::from_utf8_lossy(&out.stdout));
        Ok(DocsAxePlan::Audit {
            key: kv.require("content_key")?.to_owned(),
            seed: kv.require("seed")?.to_owned(),
            use_incremental: false,
        })
    }

    fn execute_docs_site_axe(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let sitemap = self.root.join("target/docs-site/build/sitemap.xml");
        if !sitemap.is_file() && self.docs_site_build_reused {
            let (build_status, build_elapsed) = self.run_timed(
                "docs-site-axe",
                None,
                &["docs-site-build".to_owned()],
                &[],
                None,
            )?;
            if self.interrupted() {
                return Ok(interrupted_result(build_status, build_elapsed, None, false));
            }
            if build_status != 0 {
                return Ok(docs_axe_failed_result(build_status, build_elapsed, false));
            }
        }
        if !sitemap.is_file() {
            return self.execute_standard_step(request);
        }
        self.clear_evidence("docs-site-axe");
        let missing_rel = "target/docs-site/axe-missing-pages.json";
        let missing_abs = self.root.join(missing_rel);
        let _ = std::fs::remove_file(&missing_abs);

        let (key, seed, use_incremental) =
            match self.resolve_docs_site_axe_plan(missing_rel, &missing_abs)? {
                DocsAxePlan::Early(result) => return Ok(result),
                DocsAxePlan::Audit {
                    key,
                    seed,
                    use_incremental,
                } => (key, seed, use_incremental),
            };

        let mut extra_env = vec![
            ("GOODFETCH_DOCS_SITE_PREBUILT", "1"),
            ("GOODFETCH_DOCS_AXE_SEED", seed.as_str()),
        ];
        if use_incremental {
            extra_env.push(("GOODFETCH_DOCS_AXE_PAGES_FILE", missing_rel));
        }
        let log_path = self.root.join("target/t2-logs/docs-site-axe.log");
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let (raw_status, elapsed) = self.run_timed(
            "docs-site-axe",
            None,
            &["docs-site-axe".to_owned()],
            &extra_env,
            log_opt,
        )?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, true));
        }
        let dirty_tree = !self.check_worktree_clean("docs-site-axe");
        Ok(self.finalize_docs_site_axe(
            key,
            use_incremental,
            missing_rel,
            log_opt,
            raw_status,
            elapsed,
            dirty_tree,
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for docs-site-axe outcome and observe-t2 guard"
    )]
    fn finalize_docs_site_axe(
        &self,
        key: String,
        use_incremental: bool,
        missing_rel: &str,
        log_opt: Option<&Path>,
        raw_status: i32,
        elapsed: u64,
        dirty_tree: bool,
    ) -> RawExecutionResult {
        let mut status = if dirty_tree && raw_status == 0 {
            1
        } else {
            raw_status
        };
        if self.form == Form::T2 && status != 0 && self.observe_t2 && !dirty_tree {
            output::error(&format!(
                "note[observe-t2] gate step docs-site-axe exited {status} during --observe-t2 ramp (non-blocking)"
            ));
            status = 0;
        }
        let (record_status, record_evidence) = if dirty_tree || status != 0 {
            (RecordStatus::Fail, Vec::new())
        } else if self.form == Form::T2 && self.observe_t2 {
            // Never record a reusable green docs-site-axe pass during --observe-t2.
            // Record `fail` so plan.rs never reuses it; `gate verify --observe-t2`
            // allows it only when `--observe-t2` is explicitly active on verify.
            (RecordStatus::Fail, Vec::new())
        } else {
            let mut ev = vec![
                "--content-key".to_owned(),
                key,
                "--junit".to_owned(),
                "target/junit/playwright-docs-axe.xml".to_owned(),
            ];
            if use_incremental {
                ev.push("--pages-file".to_owned());
                ev.push(missing_rel.to_owned());
            }
            (RecordStatus::Pass, ev)
        };
        let (halt_kind, breaker_reason) = if dirty_tree {
            (
                HaltKind::DirtyWorktree,
                self.is_dirty_halted()
                    .or_else(|| Some("worktree dirtied by docs-site-axe".to_owned())),
            )
        } else {
            (HaltKind::None, None)
        };
        RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status: status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(status, record_status, halt_kind.is_halted()),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halt_kind,
            breaker_reason,
            record_evidence,
            ran_test_step: true,
            interrupted: false,
        }
    }

    fn has_subblock_session(&self) -> bool {
        self.subblock.lock().is_ok_and(|g| g.is_some())
    }

    fn emit_l1_reuse(&self, step_name: &str, entry: &super::subblock_cache::SubblockEntry) {
        let key_short = &entry.content_key.as_str()[..12];
        let origin_short = &entry.origin[..entry.origin.len().min(10)];
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: reused L1 sub-block {} ({key_short}) from {origin_short}",
                entry.subblock_id
            ),
        );
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 nextest sub-block lookup and materialization helper"
    )]
    fn try_reuse_nextest_subblock(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        krate: &str,
        binary: Option<&str>,
        test_records_dest: &Path,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<bool, FatalGateError> {
        let nextest_spec = session.spec_for(
            step_name,
            SubblockKind::Nextest {
                krate: krate.to_owned(),
                binary: binary.map(str::to_owned),
            },
            suite,
            Some(nextest_profile),
        );
        let krate_slug = krate.replace('/', "_");
        let suffix = match binary {
            Some(bin) => format!("{krate_slug}-{}", bin.replace(['/', ':'], "_")),
            None => krate_slug,
        };
        let ev_rel =
            self.next_evidence_dir_rel(step_name, Some(&format!("reused-nextest-{suffix}")));
        let ev_abs = self.root.join(&ev_rel);
        let refs_dest = (step_name == "pre-merge")
            .then(|| paths.t2_refs_dir.join(format!("reused-{suffix}.txt")));
        let sides = SideDestinations {
            insta_refs_dest: refs_dest.as_deref(),
            test_records_dest: (step_name == "pre-merge").then_some(test_records_dest),
            docs_samples_counts_dest: Some(paths.docs_counts_dir),
            docs_samples_run_id: Some(paths.docs_run_id),
        };
        match session.lookup_and_materialize(&nextest_spec, &ev_abs, &sides, now) {
            Ok(Some(mat)) => {
                if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
                    dirs.push(ev_rel);
                }
                let xml_src = ev_abs.join("nextest.xml");
                if xml_src.is_file() {
                    let _ = std::fs::copy(
                        &xml_src,
                        paths.t2_junit_dir.join(format!("reused-{suffix}.xml")),
                    );
                }
                reused_ts.record_member(krate.to_owned(), mat.entry.at);
                self.emit_l1_reuse(step_name, &mat.entry);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => {
                let label = match binary {
                    Some(bin) => format!("nextest:{krate}::{bin}"),
                    None => format!("nextest:{krate}"),
                };
                Err(FatalGateError {
                    exit_code: 1,
                    message: format!("Level 1 sub-block cache lookup failed for {label}: {err:#}"),
                })
            }
        }
    }

    fn partition_suite_rust_subblocks(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        rust_crates: &[String],
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<(Vec<String>, Vec<String>), FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let test_records_dest = self.root.join("target/test-records");
        let mut missing_nextest = Vec::new();
        let mut missing_doctests = Vec::new();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok((rust_crates.to_vec(), rust_crates.to_vec()));
        };

        for krate in rust_crates {
            if let Some(binaries) = session.split_binaries_for_crate(step_name, suite, krate) {
                let mut missing_bins = Vec::new();
                for bin in &binaries {
                    if !self.try_reuse_nextest_subblock(
                        session,
                        step_name,
                        suite,
                        nextest_profile,
                        krate,
                        Some(bin.as_str()),
                        &test_records_dest,
                        paths,
                        &mut l1_state.reused_ts,
                        now,
                    )? {
                        missing_bins.push(bin.clone());
                    }
                }
                if !missing_bins.is_empty() {
                    if missing_bins.len() < binaries.len() {
                        l1_state
                            .partial_crate_binaries
                            .insert(krate.clone(), missing_bins);
                    }
                    missing_nextest.push(krate.clone());
                }
            } else if !self.try_reuse_nextest_subblock(
                session,
                step_name,
                suite,
                nextest_profile,
                krate,
                None,
                &test_records_dest,
                paths,
                &mut l1_state.reused_ts,
                now,
            )? {
                missing_nextest.push(krate.clone());
            }

            let rustdoc_spec = session.spec_for(
                step_name,
                SubblockKind::Rustdoc {
                    krate: krate.clone(),
                },
                suite,
                Some(nextest_profile),
            );
            let doc_slug = format!("reused-rustdoc-{}", krate.replace('/', "_"));
            let doc_ev_abs = self
                .root
                .join(self.next_evidence_dir_rel(step_name, Some(&doc_slug)));
            let doc_sides = SideDestinations {
                docs_samples_counts_dest: Some(paths.docs_counts_dir),
                docs_samples_run_id: Some(paths.docs_run_id),
                ..SideDestinations::default()
            };
            match session.lookup_and_materialize(&rustdoc_spec, &doc_ev_abs, &doc_sides, now) {
                Ok(Some(mat)) => {
                    l1_state
                        .reused_ts
                        .record_member(krate.clone(), mat.entry.at);
                    self.emit_l1_reuse(step_name, &mat.entry);
                }
                Ok(None) => missing_doctests.push(krate.clone()),
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block cache lookup failed for rustdoc:{krate}: {err:#}"
                        ),
                    });
                }
            }
        }
        Ok((missing_nextest, missing_doctests))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 non-Rust lookup helper"
    )]
    fn try_reuse_non_rust_subblock(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        runner: Runner,
        pkg: Option<&str>,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<bool, FatalGateError> {
        let sides = SideDestinations {
            docs_samples_counts_dest: Some(paths.docs_counts_dir),
            docs_samples_run_id: Some(paths.docs_run_id),
            ..SideDestinations::default()
        };
        let spec = session
            .spec_for(
                step_name,
                non_rust_kind(runner, pkg.map(str::to_owned)),
                suite,
                Some(nextest_profile),
            )
            .with_docs_site_prebuilt(Some(docs_site_prebuilt));
        let pkg_slug = pkg.unwrap_or("unowned").replace(['/', ':'], "_");
        let slug = format!("reused-{}-{pkg_slug}", runner.name());
        let ev_rel = self.next_evidence_dir_rel(step_name, Some(&slug));
        let ev_abs = self.root.join(&ev_rel);
        match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
            Ok(Some(mat)) => {
                if let Ok(mut dirs) = paths.step_evidence_dirs.lock() {
                    dirs.push(ev_rel);
                }
                match pkg {
                    Some(p) => reused_ts.record_member(p.to_owned(), mat.entry.at),
                    None => {
                        reused_ts.record_member(crate::affected::UNOWNED.to_owned(), mat.entry.at);
                    }
                }
                self.emit_l1_reuse(step_name, &mat.entry);
                Ok(true)
            }
            Ok(None) => Ok(false),
            Err(err) => Err(FatalGateError {
                exit_code: 1,
                message: format!(
                    "Level 1 sub-block lookup failed for {}: {err:#}",
                    runner.name()
                ),
            }),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 non-Rust scope partitioner threads step coordinates, latched docs-site prebuilt flag, and evidence paths"
    )]
    fn partition_non_rust_scope(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        scope: &NonRustScope,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<NonRustScope, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(scope.clone());
        };
        match scope {
            NonRustScope::Members {
                vitest,
                playwright,
                pytest,
            } => {
                let mut filter_runner =
                    |runner: Runner, members: &[String]| -> Result<Vec<String>, FatalGateError> {
                        let mut missing = Vec::new();
                        for member in members {
                            let pkg = (!is_unowned_sentinel(member)).then_some(member.as_str());
                            if !self.try_reuse_non_rust_subblock(
                                session,
                                step_name,
                                suite,
                                nextest_profile,
                                runner,
                                pkg,
                                docs_site_prebuilt,
                                paths,
                                &mut l1_state.reused_ts,
                                now,
                            )? {
                                missing.push(member.clone());
                            }
                        }
                        Ok(missing)
                    };
                Ok(NonRustScope::Members {
                    vitest: filter_runner(Runner::Vitest, vitest)?,
                    playwright: filter_runner(Runner::Playwright, playwright)?,
                    pytest: filter_runner(Runner::Pytest, pytest)?,
                })
            }
            NonRustScope::ShuffledAll => self.partition_shuffled_all_non_rust(
                session,
                step_name,
                suite,
                nextest_profile,
                docs_site_prebuilt,
                paths,
                &mut l1_state.reused_ts,
                now,
            ),
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 ShuffledAll non-Rust partitioner"
    )]
    fn partition_shuffled_all_non_rust(
        &self,
        session: &SubblockSession,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        reused_ts: &mut ReusedTimestamps,
        now: u64,
    ) -> Result<NonRustScope, FatalGateError> {
        let mut missing_by_runner: BTreeMap<Runner, Option<Vec<String>>> = BTreeMap::new();
        let mut any_runner_narrowed = false;
        for runner in [Runner::Vitest, Runner::Playwright, Runner::Pytest] {
            if !self.try_reuse_non_rust_subblock(
                session,
                step_name,
                suite,
                nextest_profile,
                runner,
                None,
                docs_site_prebuilt,
                paths,
                reused_ts,
                now,
            )? {
                missing_by_runner.insert(runner, None);
                continue;
            }
            let mut missing_pkgs = Vec::new();
            for pkg in session.ecosystem_packages(runner) {
                if !self.try_reuse_non_rust_subblock(
                    session,
                    step_name,
                    suite,
                    nextest_profile,
                    runner,
                    Some(pkg.as_str()),
                    docs_site_prebuilt,
                    paths,
                    reused_ts,
                    now,
                )? {
                    missing_pkgs.push(pkg);
                }
            }
            any_runner_narrowed = true;
            missing_by_runner.insert(runner, Some(missing_pkgs));
        }
        if !any_runner_narrowed {
            return Ok(NonRustScope::ShuffledAll);
        }
        let to_vec = |r: Runner| -> Vec<String> {
            match missing_by_runner.get(&r) {
                Some(Some(v)) => v.clone(),
                _ => shuffled_all_fallback_packages(session.ecosystem_packages(r)),
            }
        };
        Ok(NonRustScope::Members {
            vitest: to_vec(Runner::Vitest),
            playwright: to_vec(Runner::Playwright),
            pytest: to_vec(Runner::Pytest),
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal L1 suite recorder threads step coordinates, latched docs-site prebuilt flag, paths, and L1 state"
    )]
    fn record_suite_l1_subblocks(
        &self,
        step_name: &str,
        suite: super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        docs_site_prebuilt: bool,
        paths: &ChunkedPaths<'_>,
        state: &ChunkedSuiteState,
        l1_state: &SuiteL1State,
    ) {
        let Ok(mut guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        if !l1_state.ran_nextest_chunks.is_empty() {
            session.refresh_rust_inputs();
        }
        let now = SubblockSession::current_unix_secs();
        let test_records_dir = self.root.join("target/test-records");
        let records_opt = (step_name == "pre-merge" && test_records_dir.is_dir())
            .then_some(test_records_dir.as_path());
        for chunk in &l1_state.ran_nextest_chunks {
            let chunk_at = super::subblock_cache::clamp_reused_at(chunk.reused_at, now);
            if let Err(err) = session.record_passing_nextest_chunk(
                step_name,
                suite,
                nextest_profile,
                &chunk.crates,
                &chunk.only_binaries,
                &self.root.join(&chunk.ev_dir),
                chunk.refs_file.as_deref(),
                records_opt,
                chunk_at,
            ) {
                output::error(&format!(
                    "warning: failed recording Level 1 nextest sub-blocks for {step_name}: {err:#}"
                ));
            }
        }
        if !state.doctests_failed && state.overall == 0 && !l1_state.ran_rustdoc_crates.is_empty() {
            for krate in &l1_state.ran_rustdoc_crates {
                let crate_at = super::subblock_cache::clamp_reused_at(
                    l1_state.reused_rustdoc_ats.get(krate).copied(),
                    now,
                );
                if let Err(err) = session.record_passing_rustdoc_crates(
                    step_name,
                    suite,
                    nextest_profile,
                    std::slice::from_ref(krate),
                    paths.docs_counts_dir,
                    crate_at,
                ) {
                    output::error(&format!(
                        "warning: failed recording Level 1 rustdoc sub-blocks for {step_name}: {err:#}"
                    ));
                }
            }
        }
        let non_rust_units = l1_state
            .ran_non_rust
            .lock()
            .map(|g| {
                g.iter()
                    .map(|u| (u.runner, u.packages.clone(), u.ev_dir.clone(), u.reused_at))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for (runner, packages, ev_dir, reused_at) in non_rust_units {
            let unit_at = super::subblock_cache::clamp_reused_at(reused_at, now);
            if let Err(err) = session.record_passing_non_rust(
                step_name,
                suite,
                nextest_profile,
                runner,
                packages.as_deref(),
                Some(docs_site_prebuilt),
                &self.root.join(&ev_dir),
                paths.docs_counts_dir,
                unit_at,
            ) {
                output::error(&format!(
                    "warning: failed recording Level 1 {} sub-blocks for {step_name}: {err:#}",
                    runner.name()
                ));
            }
        }
    }

    fn partition_quick_subblocks(
        &self,
        planned_members: &[String],
        suite: super::subblock_key::SubblockSuite,
    ) -> Result<Option<QuickPartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let mut part = QuickPartition::default();
        let sides = SideDestinations::default();
        for member in planned_members {
            if member == "-" {
                continue;
            }
            if is_unowned_sentinel(member) {
                part.missing_members.push(member.clone());
                continue;
            }
            let kind = if self.is_rust_crate(member) {
                SubblockKind::Nextest {
                    krate: member.clone(),
                    binary: None,
                }
            } else if member.starts_with("pytest:")
                || self.root.join(member).join("pyproject.toml").is_file()
                || Path::new(member)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
            {
                let package = (!self.root.join(member).is_file()).then(|| member.clone());
                SubblockKind::Pytest { package }
            } else if self.root.join(member).is_file() {
                SubblockKind::Vitest { package: None }
            } else {
                SubblockKind::Vitest {
                    package: Some(member.clone()),
                }
            };
            let spec = session.spec_for("quick", kind.clone(), suite, Some("quick"));
            let slug = format!("reused-{}", member.replace(['/', ':'], "_"));
            let ev_rel = self.next_evidence_dir_rel("quick", Some(&slug));
            let ev_abs = self.root.join(&ev_rel);
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    part.step_evidence_dirs.push(ev_rel);
                    part.reused_ts.record_member(member.clone(), mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("quick", &mat.entry);
                }
                Ok(None) => {
                    part.missing_members.push(member.clone());
                    match kind {
                        SubblockKind::Nextest { krate, .. } => part.missing_rust.push(krate),
                        SubblockKind::Vitest { package: Some(p) } => part.missing_vitest.push(p),
                        SubblockKind::Pytest { package: Some(p) } => part.missing_pytest.push(p),
                        _ => {}
                    }
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for quick/{member}: {err:#}"
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }

    fn record_quick_journal_attempts(
        &self,
        suite: super::subblock_key::SubblockSuite,
        part: &QuickPartition,
        args: &[String],
        ev_dir: &str,
        raw_status: i32,
        interrupted: bool,
    ) {
        let Ok(guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_ref() else {
            return;
        };
        let now = SubblockSession::current_unix_secs();
        let ev_abs = self.root.join(ev_dir);
        if !part.missing_rust.is_empty()
            && let Some(xml_path) = resolve_existing_xml(
                &ev_abs.join("nextest.xml"),
                Some(&self.root.join("target/nextest/quick/junit.xml")),
            )
        {
            let _ = session.record_nextest_chunk_journal(
                "quick",
                suite,
                "quick",
                &part.missing_rust,
                &xml_path,
                raw_status,
                interrupted,
                None,
                None,
                now,
            );
        }
        let docs_dir = self.root.join("target/docs-samples-counts");
        for (runner, pkgs) in [
            (Runner::Vitest, &part.missing_vitest),
            (Runner::Pytest, &part.missing_pytest),
        ] {
            let record_pkgs = match quick_non_rust_record_scope(pkgs, args, &part.missing_members) {
                QuickNonRustRecordScope::Skip => continue,
                QuickNonRustRecordScope::SplitAll => None,
                QuickNonRustRecordScope::Scoped(scoped) => Some(scoped),
            };
            if let Some(xml_path) = resolve_existing_xml(
                &ev_abs.join(format!("{}.xml", runner.name())),
                Some(
                    &self
                        .root
                        .join(format!("target/junit/{}.xml", runner.name())),
                ),
            ) {
                let _ = session.record_non_rust_journal(
                    "quick",
                    suite,
                    "quick",
                    runner,
                    record_pkgs,
                    None,
                    &xml_path,
                    raw_status,
                    interrupted,
                    &docs_dir,
                    now,
                );
            }
        }
    }

    fn execute_quick_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let planned_members: &[String] = if request.action == StepAction::Part {
            &request.members
        } else {
            &request.all_plan_members
        };
        if planned_members.is_empty() {
            return self.execute_standard_step(request);
        }
        self.clear_evidence("quick");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("quick", self.form, self.layer_enum());
        let Some(mut part) = self.partition_quick_subblocks(planned_members, suite)? else {
            return self.execute_standard_step(request);
        };
        if part.missing_members.is_empty() && part.reused_any {
            return self.finalize_standard_step_with_evidence(
                request,
                "quick",
                None,
                &part.step_evidence_dirs,
                &part.reused_ts,
                None,
                0,
                0,
                started_epoch,
                true,
            );
        }

        let ev_dir = self.allocate_evidence_dir("quick", None);
        part.step_evidence_dirs.push(ev_dir.clone());
        let args = if part.reused_any {
            build_quick_partial_args(&part.missing_members)
        } else {
            standard_step_args(request, &self.records)
        };
        let extra_env = [
            ("GOODFETCH_EVIDENCE_DIR", ev_dir.as_str()),
            ("GOODFETCH_EVIDENCE_STEP", "quick"),
        ];
        let (raw_status, elapsed) = self.run_timed("quick", None, &args, &extra_env, None)?;
        let interrupted = self.interrupted();
        self.record_quick_journal_attempts(suite, &part, &args, &ev_dir, raw_status, interrupted);
        if interrupted {
            return Ok(interrupted_result(raw_status, elapsed, None, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "quick",
            Some(&ev_dir),
            &part.step_evidence_dirs,
            &part.reused_ts,
            None,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
        {
            self.record_quick_l1_subblocks(suite, &part, &args, &ev_dir);
        }
        Ok(result)
    }

    fn record_quick_l1_subblocks(
        &self,
        suite: super::subblock_key::SubblockSuite,
        part: &QuickPartition,
        args: &[String],
        ev_dir: &str,
    ) {
        let Ok(mut guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        if !part.missing_rust.is_empty() {
            session.refresh_rust_inputs();
            let empty_binaries = BTreeMap::new();
            let _ = session.record_passing_nextest_chunk(
                "quick",
                suite,
                "quick",
                &part.missing_rust,
                &empty_binaries,
                &self.root.join(ev_dir),
                None,
                None,
                SubblockSession::current_unix_secs(),
            );
        }
        let docs_dir = self.root.join("target/docs-samples-counts");
        for (runner, pkgs) in [
            (Runner::Vitest, &part.missing_vitest),
            (Runner::Pytest, &part.missing_pytest),
        ] {
            let record_pkgs = match quick_non_rust_record_scope(pkgs, args, &part.missing_members) {
                QuickNonRustRecordScope::Skip => continue,
                QuickNonRustRecordScope::SplitAll => None,
                QuickNonRustRecordScope::Scoped(scoped) => Some(scoped),
            };
            let _ = session.record_passing_non_rust(
                "quick",
                suite,
                "quick",
                runner,
                record_pkgs,
                None,
                &self.root.join(ev_dir),
                &docs_dir,
                SubblockSession::current_unix_secs(),
            );
        }
    }

    fn partition_smoke_subblocks(
        &self,
        selection_text: &str,
        suite: super::subblock_key::SubblockSuite,
    ) -> Result<Option<SmokePartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let grouped = session.parse_smoke_selection(selection_text);
        if grouped.is_empty() {
            return Ok(None);
        }
        let mut part = SmokePartition::default();
        let sides = SideDestinations::default();
        for (runner, (lines, owners)) in grouped {
            let spec = session.spec_for(
                "smoke-journeys",
                SubblockKind::Smoke {
                    runner,
                    selection_lines: lines.clone(),
                    owning_members: owners.clone(),
                },
                suite,
                Some("ci"),
            );
            let slug = format!("reused-smoke-{}", runner.name());
            let ev_rel = self.next_evidence_dir_rel("smoke-journeys", Some(&slug));
            let ev_abs = self.root.join(&ev_rel);
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    let _ = std::fs::write(
                        ev_abs.join("selection.tsv"),
                        format!("{}\n", lines.join("\n")),
                    );
                    part.step_evidence_dirs.push(ev_rel);
                    part.reused_ts.record_step(mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("smoke-journeys", &mat.entry);
                }
                Ok(None) => {
                    part.missing_selection.insert(runner, (lines, owners));
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for smoke:{}: {err:#}",
                            runner.name()
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }

    fn select_smoke_journeys(&self) -> Option<String> {
        let mut select_args = vec![
            "journeys".to_owned(),
            "select".to_owned(),
            "--smoke".to_owned(),
        ];
        if self.form == Form::T2
            && let Some(smoke_ev) = self.t2_smoke_evidence.lock().ok().and_then(|g| g.clone())
        {
            select_args.push("--t2-evidence".to_owned());
            select_args.push(smoke_ev);
        }
        let sel_out = self.build_xtask_command(&select_args).output().ok()?;
        let selection_text = String::from_utf8_lossy(&sel_out.stdout).into_owned();
        (sel_out.status.success() && !selection_text.trim().is_empty()).then_some(selection_text)
    }

    fn execute_smoke_journeys_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let Some(selection_text) = self.select_smoke_journeys() else {
            return self.execute_standard_step(request);
        };

        self.clear_evidence("smoke-journeys");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("smoke-journeys", self.form, self.layer_enum());
        let Some(mut part) = self.partition_smoke_subblocks(&selection_text, suite)? else {
            return self.execute_standard_step(request);
        };
        if part.missing_selection.is_empty() && part.reused_any {
            return self.finalize_standard_step_with_evidence(
                request,
                "smoke-journeys",
                None,
                &part.step_evidence_dirs,
                &part.reused_ts,
                None,
                0,
                0,
                started_epoch,
                true,
            );
        }

        let ev_dir = self.allocate_evidence_dir("smoke-journeys", None);
        part.step_evidence_dirs.push(ev_dir.clone());
        let mut extra_env_owned: Vec<(String, String)> = vec![
            ("GOODFETCH_EVIDENCE_DIR".to_owned(), ev_dir.clone()),
            (
                "GOODFETCH_EVIDENCE_STEP".to_owned(),
                "smoke-journeys".to_owned(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
                "1".to_owned(),
            ),
        ];
        if self.form == Form::T2 {
            extra_env_owned.push(("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned()));
        }
        let args = if part.reused_any {
            let missing_lines: Vec<String> = part
                .missing_selection
                .values()
                .flat_map(|(lines, _)| lines.iter().cloned())
                .collect();
            let sel_path = self.root.join(&ev_dir).join("selection.tsv");
            let _ = std::fs::write(&sel_path, format!("{}\n", missing_lines.join("\n")));
            extra_env_owned.push((
                "GOODFETCH_TEST_SELECTION".to_owned(),
                sel_path.display().to_string(),
            ));
            extra_env_owned.push(("GOODFETCH_JOURNEYS_PARALLEL".to_owned(), "1".to_owned()));
            vec!["test".to_owned(), "pre-merge".to_owned()]
        } else {
            if self.form == Form::T2
                && let Some(smoke_ev) = self.t2_smoke_evidence.lock().ok().and_then(|g| g.clone())
            {
                extra_env_owned.push(("GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(), smoke_ev));
            }
            standard_step_args(request, &self.records)
        };
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let log_path = self.root.join("target/t2-logs/smoke-journeys.log");
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let (raw_status, elapsed) =
            self.run_timed("smoke-journeys", None, &args, &extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "smoke-journeys",
            Some(&ev_dir),
            &part.step_evidence_dirs,
            &part.reused_ts,
            log_opt,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
        {
            self.record_smoke_l1_subblocks(suite, &ev_dir, &part.missing_selection);
        }
        Ok(result)
    }

    fn record_smoke_l1_subblocks(
        &self,
        suite: super::subblock_key::SubblockSuite,
        ev_dir: &str,
        missing_selection: &BTreeMap<Runner, (Vec<String>, BTreeSet<String>)>,
    ) {
        if let Ok(mut guard) = self.subblock.lock()
            && let Some(session) = guard.as_mut()
        {
            if missing_selection.contains_key(&Runner::Nextest) {
                session.refresh_rust_inputs();
            }
            let _ = session.record_passing_smoke(
                suite,
                &self.root.join(ev_dir),
                missing_selection,
                SubblockSession::current_unix_secs(),
            );
        }
    }

    fn select_stress_tests(
        &self,
        request: &StepExecutionRequest,
        tier: StressTier,
    ) -> Option<String> {
        let base_out = Command::new("git")
            .args(["merge-base", "origin/main", "HEAD"])
            .current_dir(&self.root)
            .output()
            .ok()?;
        let base = String::from_utf8_lossy(&base_out.stdout).trim().to_owned();
        if !base_out.status.success() || base.is_empty() {
            return None;
        }
        let saved_dir =
            resolve_stress_saved_dir(&self.root, std::env::var_os("CARGO_TARGET_DIR").as_deref());
        let select_args = build_stress_select_args(&base, tier, &saved_dir, request, &self.records);
        let mut select_cmd = self.build_xtask_command(&select_args);
        select_cmd.env("GOODFETCH_TEST_SUITE", "pre-merge");
        let tools_manifest = self.root.join("target/test-tools.json");
        if tools_manifest.is_file() {
            select_cmd.env("GOODFETCH_TEST_TOOLS", &tools_manifest);
        }
        let sel_out = select_cmd.output().ok()?;
        let text = String::from_utf8_lossy(&sel_out.stdout).into_owned();
        (sel_out.status.success() && !text.trim().is_empty()).then_some(text)
    }

    fn partition_stress_subblocks(
        &self,
        selection_text: &str,
        suite: super::subblock_key::SubblockSuite,
        tier: StressTier,
    ) -> Result<Option<StressPartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let groups = session.parse_stress_selection(selection_text);
        if groups.is_empty() {
            return Ok(None);
        }
        let mut part = StressPartition::default();
        let sides = SideDestinations::default();
        for ((runner, member), selected_tests) in groups {
            let spec = session.spec_for(
                "stress",
                SubblockKind::Stress {
                    tier,
                    runner,
                    member: member.clone(),
                    selected_tests: selected_tests.clone(),
                },
                suite,
                Some("ci"),
            );
            let slug = format!(
                "reused-stress-{}-{}",
                runner.name(),
                member.replace(['/', ':'], "_")
            );
            let ev_abs = self
                .root
                .join(self.next_evidence_dir_rel("stress", Some(&slug)));
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    part.reused_ts.record_member(member.clone(), mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("stress", &mat.entry);
                }
                Ok(None) => {
                    part.missing_groups.insert((runner, member), selected_tests);
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for stress:{}:{}:{member}: {err:#}",
                            tier.as_str(),
                            runner.name()
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }

    fn build_stress_run_args(
        &self,
        request: &StepExecutionRequest,
        part: &StressPartition,
    ) -> Vec<String> {
        if !part.reused_any {
            return standard_step_args(request, &self.records);
        }
        let earned_rel = request
            .earned_file
            .clone()
            .unwrap_or_else(|| format!("{}.earned", request.planned_head));
        let earned = format!("{}/{earned_rel}", self.records);
        let since = if request.action == StepAction::Part {
            request.previous.clone()
        } else {
            String::new()
        };
        let mut a = vec![
            "stress".to_owned(),
            String::new(),
            since,
            if request.action == StepAction::Part {
                earned
            } else {
                String::new()
            },
            String::new(),
        ];
        let missing_members: BTreeSet<String> =
            part.missing_groups.keys().map(|(_, m)| m.clone()).collect();
        a.extend(missing_members);
        a
    }

    fn execute_stress_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let tier = if self
            .stress_tier
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("t3"))
        {
            StressTier::T3
        } else {
            StressTier::T2
        };
        let Some(selection_text) = self.select_stress_tests(request, tier) else {
            return self.execute_standard_step(request);
        };
        self.clear_evidence("stress");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("stress", self.form, self.layer_enum());
        let Some(part) = self.partition_stress_subblocks(&selection_text, suite, tier)? else {
            return self.execute_standard_step(request);
        };

        if part.missing_groups.is_empty() && part.reused_any {
            let target = self.root.join("target");
            let _ = std::fs::create_dir_all(&target);
            let _ = std::fs::write(target.join("stress-selection.tsv"), &selection_text);
            return Ok(RawExecutionResult {
                raw_exit_status: 0,
                effective_status: 0,
                record_status: RecordStatus::Pass,
                elapsed_secs: 0,
                failure_class: FailureClass::None,
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: part.reused_ts.to_record_args(),
                ran_test_step: true,
                interrupted: false,
            });
        }

        let args = self.build_stress_run_args(request, &part);
        let mut extra_env_owned: Vec<(String, String)> = Vec::new();
        append_prebuilt_nextest_env(
            &self.root.join("target/t2-metadata"),
            self.head_oid.as_deref(),
            Some("ci"),
            &mut extra_env_owned,
        );
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let log_path = self.root.join("target/t2-logs/stress.log");
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let (raw_status, elapsed) = self.run_timed("stress", None, &args, &extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "stress",
            None,
            &[],
            &part.reused_ts,
            log_opt,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
            && let Ok(mut guard) = self.subblock.lock()
            && let Some(session) = guard.as_mut()
        {
            if part
                .missing_groups
                .keys()
                .any(|(r, _)| *r == Runner::Nextest)
            {
                session.refresh_rust_inputs();
            }
            let _ = session.record_passing_stress_groups(
                suite,
                tier,
                &part.missing_groups,
                &self.root.join("target/junit"),
                SubblockSession::current_unix_secs(),
            );
        }
        Ok(result)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for standard and L1-backed gate step outcomes"
    )]
    fn finalize_standard_step_with_evidence(
        &self,
        request: &StepExecutionRequest,
        step: &str,
        fresh_ev_dir: Option<&str>,
        step_evidence_dirs: &[String],
        reused_ts: &ReusedTimestamps,
        log_opt: Option<&Path>,
        raw_status: i32,
        elapsed: u64,
        started_epoch: i64,
        ran_test: bool,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let mut status = raw_status;
        let manifest_missing =
            fresh_ev_dir.is_some_and(|dir| !self.require_evidence_manifest(step, dir));
        if manifest_missing && status == 0 {
            status = 1;
        }
        let dirty_tree = !self.check_worktree_clean(step);
        if dirty_tree && status == 0 {
            status = 1;
        }
        let inv_failed = !step_evidence_dirs.is_empty()
            && !manifest_missing
            && !dirty_tree
            && !self.inventory_check(
                step,
                request.plan_members_raw.as_deref(),
                step_evidence_dirs,
                None,
            );
        if inv_failed && status == 0 {
            status = 1;
        }

        let mut record_status = if status == 0 {
            RecordStatus::Pass
        } else {
            RecordStatus::Fail
        };
        if self.form == Form::T2
            && request.node.stage == Stage::T2Integration
            && step == "smoke-journeys"
            && !manifest_missing
            && !dirty_tree
        {
            let explicit = if step_evidence_dirs.len() == 1 {
                Some(self.root.join(&step_evidence_dirs[0]))
            } else {
                fresh_ev_dir.map(|d| self.root.join(d))
            };
            let outcome =
                self.evaluate_t2_ratchet(step, status, explicit.as_deref(), inv_failed)?;
            record_status = ratchet_to_record_status(outcome);
        }

        let (halt_kind, breaker_reason) = if dirty_tree {
            (
                HaltKind::DirtyWorktree,
                self.is_dirty_halted()
                    .or_else(|| Some(format!("worktree dirtied by {step}"))),
            )
        } else if record_status != RecordStatus::Pass
            && request.node.stage == Stage::T2Integration
            && self.fail_fast
            && let Some(reason) =
                self.check_t2_circuit_breaker(step, raw_status, log_opt, None, step_evidence_dirs)
        {
            record_status = RecordStatus::Fail;
            (HaltKind::CircuitBreaker, Some(reason))
        } else {
            (HaltKind::None, None)
        };
        let effective_status = effective_exit(record_status, status);
        let mut evidence = if record_status != RecordStatus::Pass && step == "stress" {
            stress_record_evidence(&self.root, started_epoch)
        } else {
            Vec::new()
        };
        if !reused_ts.is_empty() {
            evidence.extend(reused_ts.to_record_args());
        }

        Ok(RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status,
            record_status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(effective_status, record_status, halt_kind.is_halted()),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halt_kind,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: ran_test,
            interrupted: false,
        })
    }

    fn execute_standard_step(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let node = &request.node;
        let step = node.name.as_str();
        let prefix = matches!(node.kind, Kind::Beside | Kind::After).then_some(step);
        let ran_test = Self::is_test_step(step);
        if node.kind == Kind::Step {
            self.clear_evidence(step);
        }
        let started_epoch = jiff::Timestamp::now().as_second();
        let args = standard_step_args(request, &self.records);
        let ev_dir = (node.kind == Kind::Step && Self::step_requires_evidence(step))
            .then(|| self.allocate_evidence_dir(step, None));
        let t2_smoke_evidence = (self.form == Form::T2 && step == "smoke-journeys")
            .then(|| self.t2_smoke_evidence.lock().ok().and_then(|g| g.clone()))
            .flatten();
        let mut extra_env_owned = standard_step_env(
            self.form,
            step,
            ev_dir.as_deref(),
            t2_smoke_evidence.as_deref(),
        );
        if step == "stress" {
            append_prebuilt_nextest_env(
                &self.root.join("target/t2-metadata"),
                self.head_oid.as_deref(),
                Some("ci"),
                &mut extra_env_owned,
            );
        }
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let log_path = self.root.join(format!("target/t2-logs/{step}.log"));
        let capture_log = matches!(node.kind, Kind::Beside | Kind::After)
            || (node.stage == Stage::T2Integration && self.fail_fast);
        let log_opt = capture_log.then_some(log_path.as_path());

        let (raw_status, elapsed) = self.run_timed(step, prefix, &args, &extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, ran_test));
        }

        self.finalize_standard_step(
            request,
            step,
            ev_dir.as_deref(),
            log_opt,
            raw_status,
            elapsed,
            started_epoch,
            ran_test,
        )
    }
}

enum DocsAxePlan {
    Early(RawExecutionResult),
    Audit {
        key: String,
        seed: String,
        use_incremental: bool,
    },
}

fn docs_axe_failed_result(status: i32, elapsed: u64, ran_test_step: bool) -> RawExecutionResult {
    RawExecutionResult {
        raw_exit_status: status,
        effective_status: status,
        record_status: RecordStatus::Fail,
        elapsed_secs: elapsed,
        failure_class: FailureClass::StepFailed,
        log_path: None,
        junit_path: None,
        halt_kind: HaltKind::None,
        breaker_reason: None,
        record_evidence: Vec::new(),
        ran_test_step,
        interrupted: false,
    }
}

impl StepExecutor for ProcessStepExecutor {
    fn execute(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let node = &request.node;
        let step = node.name.as_str();
        if matches!(step, "pre-merge" | "t2-suite") && node.kind == Kind::Step {
            return self.execute_suite(request);
        }
        if step == "docs-site-axe" && node.kind == Kind::Step {
            return self.execute_docs_site_axe(request);
        }
        if node.kind == Kind::Step && self.has_subblock_session() {
            match step {
                "quick" => return self.execute_quick_with_l1(request),
                "smoke-journeys" => return self.execute_smoke_journeys_with_l1(request),
                "stress" => return self.execute_stress_with_l1(request),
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

fn wait_with_pipes(
    child: &mut Child,
    prefix: Option<&str>,
    stderr_log: Option<&Path>,
) -> std::io::Result<std::process::ExitStatus> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mark = prefix.map(str::to_owned);
    let log_path = stderr_log.map(Path::to_path_buf);

    if let Some(ref lp) = log_path {
        if let Some(parent) = lp.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = File::create(lp);
    }

    let out_mark = mark.clone();
    let out_thread = std::thread::spawn(move || {
        if let Some(pipe) = stdout {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                match &out_mark {
                    Some(m) => output::line(&format!("[{m}] {line}")),
                    None => output::line(&line),
                }
            }
        }
    });
    let err_thread = std::thread::spawn(move || {
        if let Some(pipe) = stderr {
            let mut log_file = log_path
                .as_deref()
                .and_then(|p| OpenOptions::new().create(true).append(true).open(p).ok());
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if let Some(ref mut f) = log_file {
                    let _ = writeln!(f, "{line}");
                }
                match &mark {
                    Some(m) => output::line(&format!("[{m}] {line}")),
                    None => output::error(&line),
                }
            }
        }
    });
    let exit = child.wait();
    let _ = out_thread.join();
    let _ = err_thread.join();
    exit
}

fn collect_ratchet_junits(
    target: &Path,
    step: &str,
    explicit_junit: Option<&Path>,
    args: &mut Vec<String>,
) -> bool {
    let mut has_junit = false;
    if let Some(explicit) = explicit_junit {
        if explicit.exists() {
            args.push("--junit".to_owned());
            args.push(explicit.display().to_string());
            has_junit = true;
        }
    } else if step == "smoke-journeys" {
        for xml in sorted_xml_files(&target.join("smoke-junit")) {
            args.push("--junit".to_owned());
            args.push(xml.display().to_string());
            has_junit = true;
        }
    } else {
        let t2_xml = target.join("nextest/t2/junit.xml");
        if t2_xml.is_file() {
            args.push("--junit".to_owned());
            args.push(t2_xml.display().to_string());
            has_junit = true;
        }
        for xml in sorted_xml_files(&target.join("junit")) {
            args.push("--junit".to_owned());
            args.push(xml.display().to_string());
            has_junit = true;
        }
    }
    has_junit
}

fn suite_command_args(request: &StepExecutionRequest, suite_name: &str) -> Vec<String> {
    if request.action == StepAction::Part {
        let mut a = vec![
            "test".to_owned(),
            suite_name.to_owned(),
            "--shuffled-all".to_owned(),
        ];
        a.extend(request.members.iter().cloned());
        a
    } else {
        request.node.just.clone()
    }
}

fn ratchet_to_record_status(outcome: RatchetOutcome) -> RecordStatus {
    match outcome {
        RatchetOutcome::Pass => RecordStatus::Pass,
        RatchetOutcome::Waived => RecordStatus::Waived,
        RatchetOutcome::Fail => RecordStatus::Fail,
    }
}

fn expected_docs_products(args: &[String]) -> &'static str {
    let mut has_shuffled_all = false;
    let mut has_collie = false;
    let mut has_foxhound = false;
    for arg in args {
        match arg.as_str() {
            "--shuffled-all" => has_shuffled_all = true,
            "goodfetch-collie" => has_collie = true,
            "goodfetch-foxhound" => has_foxhound = true,
            _ => {}
        }
    }
    if has_shuffled_all || (has_collie && has_foxhound) {
        ""
    } else if has_collie {
        "collie"
    } else if has_foxhound {
        "foxhound"
    } else {
        "none"
    }
}

/// Appends [`crate::affected::UNOWNED`] to a runner's full ecosystem package
/// list when `partition_shuffled_all_non_rust` falls back from narrowing that
/// runner, so unowned tests are never silently dropped.
fn shuffled_all_fallback_packages(mut ecosystem_packages: Vec<String>) -> Vec<String> {
    if !ecosystem_packages
        .iter()
        .any(|pkg| is_unowned_sentinel(pkg))
    {
        ecosystem_packages.push(crate::affected::UNOWNED.to_owned());
    }
    ecosystem_packages
}

/// Strips trailing package arguments after `--<runner>-only` whenever any
/// trailing argument is an unowned sentinel (`:unowned` / `::unowned`).
///
/// `ci/just/test.just` does not recognize unowned sentinels as package targets
/// (they fall through into `-p :unowned`), so running the full runner without
/// package filters preserves unowned tests without failing closed to a crash.
fn sanitize_non_rust_just_args(just_args: &[String]) -> Vec<String> {
    if let Some(only_idx) = just_args.iter().position(|arg| {
        matches!(
            arg.as_str(),
            "--vitest-only" | "--playwright-only" | "--pytest-only"
        )
    }) && just_args[only_idx + 1..]
        .iter()
        .any(|arg| is_unowned_sentinel(arg))
    {
        return just_args[..=only_idx].to_vec();
    }
    just_args.to_vec()
}

/// Builds the `just test` arguments and recording scope for fresh non-Rust
/// packages inside `run_fresh_non_rust_packages`.
///
/// Whenever `fresh_pkgs` contains `None` (unowned tests), strips all package
/// arguments so `just test <suite> --<runner>-only` runs the full runner
/// including unowned tests, and returns `None` for the recording package slice
/// so evidence splits across all packages and unowned.
fn build_fresh_non_rust_args(
    suite_arg: &str,
    runner: Runner,
    fresh_pkgs: &[Option<String>],
) -> (Vec<String>, Option<Vec<String>>) {
    let only_flag = format!("--{}-only", runner.name());
    let mut cmd_args = vec!["test".to_owned(), suite_arg.to_owned(), only_flag];
    if fresh_pkgs.iter().any(Option::is_none) {
        return (cmd_args, None);
    }
    let fresh_explicit: Vec<String> = fresh_pkgs.iter().filter_map(Clone::clone).collect();
    cmd_args.extend(fresh_explicit.iter().cloned());
    let pkg_slice = (!fresh_explicit.is_empty()).then_some(fresh_explicit);
    (cmd_args, pkg_slice)
}

/// Recording scope for non-Rust sub-blocks produced by `just test quick`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuickNonRustRecordScope<'a> {
    /// Neither concrete missing packages nor `:unowned` need recording.
    Skip,
    /// Runner executed full-workspace (`--shuffled-all` or `:unowned`), so XML
    /// must be split per owning package (`packages = None`).
    SplitAll,
    /// Runner executed strictly for the given concrete packages.
    Scoped(&'a [String]),
}

/// Determines whether to record non-Rust sub-blocks for a `quick` run and
/// whether XML must be split per owning package.
///
/// Whenever `quick` ran with `--shuffled-all` (or `missing_members` includes an
/// unowned sentinel), `just test quick` clears Vitest/pytest path filters and
/// emits full-workspace XML, so we return [`QuickNonRustRecordScope::SplitAll`]
/// instead of caching the whole workspace under a single package.
fn quick_non_rust_record_scope<'a>(
    pkgs: &'a [String],
    args: &[String],
    missing_members: &[String],
) -> QuickNonRustRecordScope<'a> {
    let has_unowned = missing_members.iter().any(|m| is_unowned_sentinel(m));
    if pkgs.is_empty() && !has_unowned {
        return QuickNonRustRecordScope::Skip;
    }
    let shuffled_all = args.iter().any(|arg| arg == "--shuffled-all");
    if shuffled_all || has_unowned {
        QuickNonRustRecordScope::SplitAll
    } else {
        QuickNonRustRecordScope::Scoped(pkgs)
    }
}

/// Builds `just test quick` arguments for a partial member list (`L-04`).
///
/// Unowned sentinels (`:unowned` / `::unowned`) cannot be passed verbatim to
/// `just test quick` because `ci/quick-nextest.sh` turns unknown tokens into
/// `package(=:unowned)` and crashes nextest.
///
/// Because `--shuffled-all` clears `vitest`/`pytest` path filters in
/// `ci/just/test.just:457-460` and runs all Vitest and pytest tests (including
/// unowned):
/// - If no concrete members remain (only unowned sentinels / `-`), emits
///   `["test", "quick", "--shuffled-all", "--non-rust-only"]` so all Vitest +
///   pytest (including unowned) run without re-running reused Rust crates.
/// - Otherwise emits `["test", "quick", "--shuffled-all", concrete...]` so
///   the missing concrete Rust crates and all Vitest + pytest (including
///   unowned) run cleanly.
fn build_quick_partial_args(members: &[String]) -> Vec<String> {
    let concrete: Vec<String> = members
        .iter()
        .filter(|m| m.as_str() != "-" && !is_unowned_sentinel(m))
        .cloned()
        .collect();
    let mut args = vec![
        "test".to_owned(),
        "quick".to_owned(),
        "--shuffled-all".to_owned(),
    ];
    if concrete.is_empty() {
        args.push("--non-rust-only".to_owned());
    } else {
        args.extend(concrete);
    }
    args
}

/// Resolves `<target_directory>/stress-listings` matching `ci/just/test.just`,
/// preferring `CARGO_TARGET_DIR`, then `metadata::target_directory`, falling
/// back to `<root>/target`.
fn resolve_stress_saved_dir(root: &Path, cargo_target_dir: Option<&std::ffi::OsStr>) -> PathBuf {
    let target = cargo_target_dir.filter(|v| !v.is_empty()).map_or_else(
        || {
            let cargo =
                std::env::var_os("CARGO").unwrap_or_else(|| std::ffi::OsString::from("cargo"));
            crate::metadata::target_directory(&cargo, root).unwrap_or_else(|_| root.join("target"))
        },
        |v| root.join(v),
    );
    target.join("stress-listings")
}

/// Builds `xtask stress select` arguments with `--saved <dir>` before
/// `--cargo-profile test` (matching `ci/just/test.just:1581-1583`).
fn build_stress_select_args(
    base: &str,
    tier: StressTier,
    saved_dir: &Path,
    request: &StepExecutionRequest,
    records: &str,
) -> Vec<String> {
    let mut select_args = vec![
        "stress".to_owned(),
        "select".to_owned(),
        "--base".to_owned(),
        base.to_owned(),
        "--tier".to_owned(),
        tier.as_str().to_owned(),
        "--saved".to_owned(),
        saved_dir.to_string_lossy().into_owned(),
        "--cargo-profile".to_owned(),
        "test".to_owned(),
    ];
    if request.action == StepAction::Part {
        for member in &request.members {
            select_args.push("--within".to_owned());
            select_args.push(member.clone());
        }
        if !request.previous.is_empty() && request.previous != "none" {
            select_args.push("--since".to_owned());
            select_args.push(request.previous.clone());
        }
        let earned_rel = request
            .earned_file
            .clone()
            .unwrap_or_else(|| format!("{}.earned", request.planned_head));
        let earned_path = format!("{records}/{earned_rel}");
        if Path::new(&earned_path).is_file() {
            select_args.push("--earned".to_owned());
            select_args.push(earned_path);
        }
    }
    select_args
}

pub(super) fn standard_step_args(request: &StepExecutionRequest, records: &str) -> Vec<String> {
    let mut args = match (request.node.name.as_str(), request.action) {
        ("stress", StepAction::Part) => {
            let earned_rel = request
                .earned_file
                .clone()
                .unwrap_or_else(|| format!("{}.earned", request.planned_head));
            let earned = format!("{records}/{earned_rel}");
            let mut a = vec![
                "stress".to_owned(),
                String::new(),
                request.previous.clone(),
                earned,
                String::new(),
            ];
            a.extend(request.members.iter().cloned());
            a
        }
        ("quick", StepAction::Part) => {
            if request.members.is_empty() {
                vec![
                    "test".to_owned(),
                    "quick".to_owned(),
                    "--shuffled-all".to_owned(),
                ]
            } else {
                build_quick_partial_args(&request.members)
            }
        }
        ("perf", _) => {
            let mut a = request.node.just.clone();
            if let Some(base) = &request.perf_base {
                a.push(base.clone());
            }
            a
        }
        ("cross-compile", StepAction::Run) => {
            let mut a = request.node.just.clone();
            if let Some(scope) = &request.scope
                && let StepScopeKind::CrossCompile {
                    packages,
                    features,
                    skip_benches_examples,
                } = &scope.kind
                && !packages.is_empty()
            {
                a.push("--packages".to_owned());
                a.extend(packages.iter().cloned());
                if !features.is_empty() {
                    a.push("--features".to_owned());
                    a.push(features.join(","));
                }
                if *skip_benches_examples {
                    a.push("--skip-benches-examples".to_owned());
                }
            }
            a
        }
        ("lint", StepAction::Run) => {
            let mut a = request.node.just.clone();
            if let Some(scope) = &request.scope
                && let StepScopeKind::Lint {
                    clippy_crates,
                    clippy_features,
                    skip_clippy_excluded,
                    skip_codegen,
                    skip_compat,
                } = &scope.kind
            {
                match clippy_crates {
                    Some(crates) if crates.is_empty() => {
                        a.push("--skip-clippy".to_owned());
                    }
                    Some(crates) => {
                        a.push("--scope-crates".to_owned());
                        a.push(crates.iter().cloned().collect::<Vec<_>>().join(","));
                        if !clippy_features.is_empty() {
                            a.push("--clippy-features".to_owned());
                            a.push(clippy_features.join(","));
                        }
                    }
                    None => {}
                }
                if *skip_clippy_excluded {
                    a.push("--skip-clippy-excluded".to_owned());
                }
                if *skip_codegen {
                    a.push("--skip-codegen".to_owned());
                }
                if *skip_compat {
                    a.push("--skip-compat".to_owned());
                }
            }
            a
        }
        _ => request.node.just.clone(),
    };
    if args.is_empty() {
        args.push(request.node.name.clone());
    }
    args
}

fn standard_step_env(
    form: Form,
    step: &str,
    ev_dir: Option<&str>,
    t2_smoke_evidence: Option<&str>,
) -> Vec<(String, String)> {
    let mut env = Vec::new();
    if let Some(dir) = ev_dir {
        env.push(("GOODFETCH_EVIDENCE_DIR".to_owned(), dir.to_owned()));
        env.push(("GOODFETCH_EVIDENCE_STEP".to_owned(), step.to_owned()));
    }
    if step == "smoke-journeys" {
        // `just journeys --smoke` runs only journey tests (no rustdoc/docs-samples).
        env.push((
            "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
            "1".to_owned(),
        ));
        if form == Form::T2 {
            env.push(("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned()));
            if let Some(smoke_ev) = t2_smoke_evidence {
                env.push((
                    "GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(),
                    smoke_ev.to_owned(),
                ));
            }
        }
    }
    env
}

fn suite_record_evidence(
    root: &Path,
    junit_rel: &str,
    record_status: RecordStatus,
    nextest_status: i32,
    faults: SuiteFaults,
    halted: bool,
    step_evidence_dirs: &[String],
) -> Vec<String> {
    let mut evidence = Vec::new();
    if record_status == RecordStatus::Pass || faults.audit_failed || faults.inventory_failed {
        return evidence;
    }
    let collect_ev = |out: &mut Vec<String>| -> bool {
        let mut has_ev = false;
        for ev_dir in step_evidence_dirs {
            if root.join(ev_dir).join("manifest.json").is_file() {
                out.push("--evidence-dir".to_owned());
                out.push(ev_dir.clone());
                has_ev = true;
            }
        }
        has_ev
    };
    let junit_path = root.join(junit_rel);
    if record_status == RecordStatus::Waived {
        if !collect_ev(&mut evidence) && junit_path.is_file() {
            evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
        }
    } else if halted && nextest_status != 0 {
        if !collect_ev(&mut evidence) && junit_path.is_file() {
            evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
        }
        if !evidence.is_empty() {
            evidence.push("--halted".to_owned());
        }
    } else if nextest_status == 100 && !collect_ev(&mut evidence) && junit_path.is_file() {
        evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
    }
    evidence
}

fn chunked_record_evidence(
    root: &Path,
    t2_junit_dir: &Path,
    record_status: RecordStatus,
    suite_nextest_status: i32,
    faults: SuiteFaults,
    halted: bool,
    step_evidence_dirs: &[String],
) -> Vec<String> {
    let mut evidence = Vec::new();
    if record_status == RecordStatus::Pass
        || faults.audit_failed
        || faults.compile_failed
        || faults.inventory_failed
    {
        return evidence;
    }
    let eligible = record_status == RecordStatus::Waived || halted || suite_nextest_status == 100;
    if !eligible {
        return evidence;
    }
    let mut has_ev = false;
    for ev_dir in step_evidence_dirs {
        if root.join(ev_dir).join("manifest.json").is_file() {
            evidence.push("--evidence-dir".to_owned());
            evidence.push(ev_dir.clone());
            has_ev = true;
        }
    }
    if !has_ev {
        for xml in sorted_xml_files(t2_junit_dir) {
            if let Ok(rel) = xml.strip_prefix(root) {
                evidence.push("--junit".to_owned());
                evidence.push(rel.display().to_string());
            }
        }
    }
    if record_status == RecordStatus::Fail && halted && !evidence.is_empty() {
        evidence.push("--halted".to_owned());
    }
    evidence
}

fn stress_record_evidence(root: &Path, started_epoch: i64) -> Vec<String> {
    let mut evidence = vec![
        "--selection".to_owned(),
        "target/stress-selection.tsv".to_owned(),
        "--red-commands".to_owned(),
        "target/stress-red-commands.tsv".to_owned(),
        "--started".to_owned(),
        started_epoch.to_string(),
    ];
    if let Ok(entries) = std::fs::read_dir(root.join("target/junit")) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("repeat-"))
            })
            .collect();
        dirs.sort();
        for dir in dirs {
            if let Ok(rel) = dir.strip_prefix(root) {
                evidence.push("--junit".to_owned());
                evidence.push(format!("{}/", rel.display()));
            }
        }
    }
    evidence
}

fn classify_failure(
    effective_status: i32,
    record_status: RecordStatus,
    halted: bool,
) -> FailureClass {
    if record_status == RecordStatus::Waived {
        FailureClass::RatchetWaived
    } else if effective_status == 0 {
        FailureClass::None
    } else if halted {
        FailureClass::CircuitBreakerHalted
    } else {
        FailureClass::StepFailed
    }
}

fn interrupted_result(
    status: i32,
    elapsed: u64,
    log_opt: Option<&Path>,
    ran_test_step: bool,
) -> RawExecutionResult {
    RawExecutionResult {
        raw_exit_status: status,
        effective_status: status,
        record_status: RecordStatus::Fail,
        elapsed_secs: elapsed,
        failure_class: FailureClass::None,
        log_path: log_opt.map(Path::to_path_buf),
        junit_path: None,
        halt_kind: HaltKind::None,
        breaker_reason: None,
        record_evidence: Vec::new(),
        ran_test_step,
        interrupted: true,
    }
}

/// Whether a JUnit XML filename under `target/junit/` belongs to a concurrent
/// sibling docs-site step (`docs-site-axe` / `docs-site-links`) and must not be
/// deleted by `t2-suite` / `pre-merge` or `run_non_rust_dag` cleanup.
fn is_preserved_sibling_junit(name: &str) -> bool {
    matches!(
        name,
        "playwright-docs-axe.xml" | "playwright-docs-links.xml"
    )
}

/// Clears stale non-Rust runner JUnit XML files under `junit_dir` while
/// preserving sibling docs-site JUnit files (`playwright-docs-axe.xml` and
/// `playwright-docs-links.xml`) that may be written concurrently.
fn clear_non_rust_junit_dir(junit_dir: &Path) {
    for xml in sorted_xml_files(junit_dir) {
        if xml
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_preserved_sibling_junit)
        {
            continue;
        }
        let _ = std::fs::remove_file(xml);
    }
}

/// Fallback environment-variable filter matching `ci/gate-variables.sh` when
/// the script is absent or fails to execute.
fn is_fallback_gate_variable(key: &str) -> bool {
    !key.starts_with("GOODFETCH_GATE_RUNTIME_")
        && (key == "CI"
            || key.starts_with("GOODFETCH_")
            || key.starts_with("NEXTEST_")
            || key.starts_with("CARGO_")
            || key.starts_with("RUST")
            || key.starts_with("UV_")
            || key.starts_with("NODE_")
            || key == "PROPTEST_CASES")
}

fn sorted_xml_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "xml"))
        .collect();
    files.sort();
    files
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
        return Ok(());
    }
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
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

fn is_clean_git_worktree(root: &Path) -> bool {
    let inside = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success());
    if !inside {
        return false;
    }
    Command::new("git")
        .args(["status", "--porcelain", "--untracked-files=all"])
        .current_dir(root)
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim().is_empty())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn write_metadata_dir(
        dir: &std::path::Path,
        head: Option<&str>,
        profile: Option<&str>,
        cargo_profile: Option<&str>,
    ) {
        std::fs::write(dir.join("binaries-metadata.json"), "{}").unwrap();
        std::fs::write(dir.join("cargo-metadata.json"), "{}").unwrap();
        if let Some(h) = head {
            std::fs::write(dir.join("head.txt"), format!("{h}\n")).unwrap();
        }
        if let Some(p) = profile {
            std::fs::write(dir.join("profile.txt"), format!("{p}\n")).unwrap();
        }
        if let Some(cp) = cargo_profile {
            std::fs::write(dir.join("cargo-profile.txt"), format!("{cp}\n")).unwrap();
        }
    }

    #[test]
    fn append_prebuilt_nextest_env_rejects_stale_or_unstamped_head() {
        let dir = tempfile::tempdir().unwrap();
        let head_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let head_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // Stamped with commit A, queried on commit B -> refused.
        write_metadata_dir(dir.path(), Some(head_a), Some("ci"), Some("test"));
        let mut env = Vec::new();
        append_prebuilt_nextest_env(dir.path(), Some(head_b), Some("ci"), &mut env);
        assert!(
            env.is_empty(),
            "stale commit-A metadata must not be exported on commit B: {env:?}"
        );

        // Unstamped (no head.txt) -> refused.
        std::fs::remove_file(dir.path().join("head.txt")).unwrap();
        append_prebuilt_nextest_env(dir.path(), Some(head_a), Some("ci"), &mut env);
        assert!(
            env.is_empty(),
            "unstamped metadata without head.txt must be refused: {env:?}"
        );
    }

    #[test]
    fn append_prebuilt_nextest_env_enforces_profile_and_exports_cargo_profile() {
        let dir = tempfile::tempdir().unwrap();
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

        // Built for `t2`, requested for `ci` (stress) -> refused.
        write_metadata_dir(dir.path(), Some(head), Some("t2"), Some("test"));
        let mut env = Vec::new();
        append_prebuilt_nextest_env(dir.path(), Some(head), Some("ci"), &mut env);
        assert!(
            env.is_empty(),
            "t2-profile metadata must not be exported for stress (--profile ci): {env:?}"
        );

        // Built for `t2`, requested for `t2` -> accepted with cargo-profile exported.
        append_prebuilt_nextest_env(dir.path(), Some(head), Some("t2"), &mut env);
        assert!(
            env.iter()
                .any(|(k, _)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA"),
            "matching head and profile must export binaries metadata: {env:?}"
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE" && v == "test"),
            "cargo-profile.txt must be exported as GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE: {env:?}"
        );

        // Built for `ci`, requested for `t2` -> accepted (ci is a superset).
        let dir_ci = tempfile::tempdir().unwrap();
        write_metadata_dir(dir_ci.path(), Some(head), Some("ci"), Some("test"));
        let mut env_ci = Vec::new();
        append_prebuilt_nextest_env(dir_ci.path(), Some(head), Some("t2"), &mut env_ci);
        assert!(
            env_ci
                .iter()
                .any(|(k, v)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE" && v == "ci"),
            "ci-profile metadata must be reusable for t2: {env_ci:?}"
        );
    }

    #[test]
    fn smoke_journeys_standard_step_skips_docs_samples_check() {
        let t2_env = standard_step_env(
            Form::T2,
            "smoke-journeys",
            Some("target/gate-evidence/002-smoke-journeys"),
            Some("target/t2-smoke-evidence"),
        );
        assert!(t2_env.contains(&(
            "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
            "1".to_owned(),
        )));
        assert!(t2_env.contains(&("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned())));
        assert!(t2_env.contains(&(
            "GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(),
            "target/t2-smoke-evidence".to_owned(),
        )));

        let all_env = standard_step_env(
            Form::All,
            "smoke-journeys",
            Some("target/gate-evidence/001-smoke-journeys"),
            None,
        );
        assert!(all_env.contains(&(
            "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
            "1".to_owned(),
        )));
        assert!(
            !all_env
                .iter()
                .any(|(k, _)| k == "GOODFETCH_TEST_KEEP_GOING")
        );

        let other_env = standard_step_env(Form::T2, "lint", None, None);
        assert!(
            !other_env
                .iter()
                .any(|(k, _)| k == "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK")
        );
    }

    #[test]
    fn t2_selection_flags_append_runner_scoped_env() {
        let flags = T2SelectionFlags {
            vitest_t2_tags_filter: Some("hermetic".to_owned()),
            t2_playwright: false,
            pytest_t2_attached: false,
            mcp_conformance_t2: false,
            t2_docker_sinks: false,
            rust_browser_canary: false,
        };
        let mut vitest_env = Vec::new();
        flags.append_t2_env(Some(Runner::Vitest), &mut vitest_env);
        assert_eq!(
            vitest_env,
            vec![
                (
                    "GOODFETCH_VITEST_T2_TAGS_FILTER".to_owned(),
                    "hermetic".to_owned()
                ),
                (
                    "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                    "1".to_owned()
                ),
            ]
        );
        let mut playwright_env = Vec::new();
        flags.append_t2_env(Some(Runner::Playwright), &mut playwright_env);
        assert_eq!(
            playwright_env,
            vec![("GOODFETCH_T2_SKIP_PLAYWRIGHT".to_owned(), "1".to_owned())]
        );
        let mut pytest_env = Vec::new();
        flags.append_t2_env(Some(Runner::Pytest), &mut pytest_env);
        assert_eq!(
            pytest_env,
            vec![
                (
                    "GOODFETCH_T2_SKIP_PYTEST_ATTACHED".to_owned(),
                    "1".to_owned()
                ),
                (
                    "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                    "1".to_owned()
                ),
            ]
        );
        let default_flags = T2SelectionFlags::default();
        assert!(
            default_flags.t2_docker_sinks && default_flags.rust_browser_canary,
            "conservative default must fail closed for C4 suites"
        );
        let mut all_env = Vec::new();
        default_flags.append_t2_env(None, &mut all_env);
        assert!(
            all_env.is_empty(),
            "conservative default must emit no skip flags: {all_env:?}"
        );
    }

    #[test]
    fn unowned_non_rust_args_strip_packages_to_preserve_unowned_tests() {
        // L-03 fallback appends `:unowned` without duplicating.
        let fallback = shuffled_all_fallback_packages(vec!["sdks/ts/collie".to_owned()]);
        assert_eq!(
            fallback,
            vec![
                "sdks/ts/collie".to_owned(),
                crate::affected::UNOWNED.to_owned()
            ]
        );
        assert_eq!(shuffled_all_fallback_packages(fallback.clone()), fallback);

        // NonRustSubExecutor::execute sanitizer strips trailing args when any unowned sentinel is present.
        assert_eq!(
            sanitize_non_rust_just_args(&[
                "test".to_owned(),
                "t2".to_owned(),
                "--vitest-only".to_owned(),
                "sdks/ts/collie".to_owned(),
                ":unowned".to_owned(),
            ]),
            vec!["test", "t2", "--vitest-only"]
        );
        assert_eq!(
            sanitize_non_rust_just_args(&[
                "test".to_owned(),
                "t2".to_owned(),
                "--pytest-only".to_owned(),
                "::unowned".to_owned(),
            ]),
            vec!["test", "t2", "--pytest-only"]
        );
        assert_eq!(
            sanitize_non_rust_just_args(&[
                "test".to_owned(),
                "t2".to_owned(),
                "--playwright-only".to_owned(),
                "website".to_owned(),
            ]),
            vec!["test", "t2", "--playwright-only", "website"]
        );

        // run_fresh_non_rust_packages drops explicit args & returns None slice whenever None (unowned) is included.
        assert_eq!(
            build_fresh_non_rust_args("t2", Runner::Vitest, &[None]),
            (
                vec![
                    "test".to_owned(),
                    "t2".to_owned(),
                    "--vitest-only".to_owned()
                ],
                None
            )
        );
        assert_eq!(
            build_fresh_non_rust_args(
                "t2",
                Runner::Pytest,
                &[Some("sdks/python/collie".to_owned()), None]
            ),
            (
                vec![
                    "test".to_owned(),
                    "t2".to_owned(),
                    "--pytest-only".to_owned()
                ],
                None
            )
        );
        assert_eq!(
            build_fresh_non_rust_args(
                "pre-merge",
                Runner::Vitest,
                &[Some("sdks/ts/collie".to_owned())]
            ),
            (
                vec![
                    "test".to_owned(),
                    "pre-merge".to_owned(),
                    "--vitest-only".to_owned(),
                    "sdks/ts/collie".to_owned(),
                ],
                Some(vec!["sdks/ts/collie".to_owned()])
            )
        );
    }

    #[test]
    fn quick_partial_args_handle_unowned_without_crashing_nextest() {
        // Only `:unowned` / `::unowned` -> `--non-rust-only` so reused Rust crates are not re-run
        // and all vitest+pytest (including unowned) run via `--shuffled-all`.
        assert_eq!(
            build_quick_partial_args(&[":unowned".to_owned()]),
            vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
        );
        assert_eq!(
            build_quick_partial_args(&["-".to_owned(), "::unowned".to_owned()]),
            vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
        );
        // Concrete crate + `:unowned` -> strips `:unowned` (never crashes nextest with package(=:unowned))
        // while `--shuffled-all` still runs all vitest+pytest including unowned.
        assert_eq!(
            build_quick_partial_args(&["goodfetch-core".to_owned(), ":unowned".to_owned()]),
            vec!["test", "quick", "--shuffled-all", "goodfetch-core"]
        );
        assert_eq!(
            build_quick_partial_args(&["goodfetch-core".to_owned(), "xtask".to_owned()]),
            vec!["test", "quick", "--shuffled-all", "goodfetch-core", "xtask"]
        );
    }

    #[test]
    fn quick_shuffled_all_splits_single_concrete_non_rust_package() {
        let single_ts = vec!["sdks/typescript/collie".to_owned()];
        let shuffled_args =
            build_quick_partial_args(&["sdks/typescript/collie".to_owned(), ":unowned".to_owned()]);
        // Single concrete package under `--shuffled-all` (with or without `:unowned`)
        // must return `SplitAll` so full-workspace XML is split per owning package.
        assert_eq!(
            quick_non_rust_record_scope(
                &single_ts,
                &shuffled_args,
                &["sdks/typescript/collie".to_owned(), ":unowned".to_owned()],
            ),
            QuickNonRustRecordScope::SplitAll
        );
        assert_eq!(
            quick_non_rust_record_scope(&single_ts, &shuffled_args, &single_ts),
            QuickNonRustRecordScope::SplitAll
        );
        // Only `:unowned` remaining still records via split (`SplitAll`).
        assert_eq!(
            quick_non_rust_record_scope(
                &[],
                &build_quick_partial_args(&[":unowned".to_owned()]),
                &[":unowned".to_owned()],
            ),
            QuickNonRustRecordScope::SplitAll
        );
        // No missing non-Rust packages and no `:unowned` -> skip recording.
        assert_eq!(
            quick_non_rust_record_scope(
                &[],
                &build_quick_partial_args(&["goodfetch-core".to_owned()]),
                &["goodfetch-core".to_owned()],
            ),
            QuickNonRustRecordScope::Skip
        );
        // Without `--shuffled-all` and without `:unowned`, single-package shortcut stays intact.
        let scoped_args = vec![
            "test".to_owned(),
            "quick".to_owned(),
            "sdks/typescript/collie".to_owned(),
        ];
        assert_eq!(
            quick_non_rust_record_scope(&single_ts, &scoped_args, &single_ts),
            QuickNonRustRecordScope::Scoped(single_ts.as_slice())
        );
    }

    #[test]
    fn stress_saved_dir_and_select_args_match_test_just() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            resolve_stress_saved_dir(dir.path(), Some(std::ffi::OsStr::new("/var/tmp/gf-target"))),
            PathBuf::from("/var/tmp/gf-target/stress-listings")
        );
        assert_eq!(
            resolve_stress_saved_dir(dir.path(), Some(std::ffi::OsStr::new("custom-target"))),
            dir.path().join("custom-target/stress-listings")
        );
        assert_eq!(
            resolve_stress_saved_dir(dir.path(), None),
            dir.path().join("target/stress-listings")
        );

        let earned_file = dir.path().join("head.earned");
        std::fs::write(&earned_file, "ok\n").expect("write earned");
        let node = DagNode {
            name: "stress".to_owned(),
            kind: Kind::Step,
            stage: Stage::T2Integration,
            just: vec!["stress".to_owned()],
            depends_on: Vec::new(),
            skip_if_failed: Vec::new(),
            pre_skipped_reason: None,
            env_overrides: Vec::new(),
            junit_path: None,
            demand: ResourceDemand {
                cpu_tokens: 1,
                memory_gib_tokens: 1,
                exclusive: None,
            },
        };
        let request = StepExecutionRequest {
            node,
            action: StepAction::Part,
            members: vec!["xtask".to_owned()],
            all_plan_members: vec!["xtask".to_owned()],
            plan_members_raw: Some("xtask".to_owned()),
            previous: "1111111".to_owned(),
            planned_head: "head".to_owned(),
            earned_file: Some("head.earned".to_owned()),
            perf_base: None,
            scope: None,
        };
        let saved = Path::new("/var/tmp/gf-target/stress-listings");
        let args = build_stress_select_args(
            "aaaaaaa",
            StressTier::T2,
            saved,
            &request,
            dir.path().to_str().expect("utf8 path"),
        );
        assert_eq!(
            args,
            vec![
                "stress",
                "select",
                "--base",
                "aaaaaaa",
                "--tier",
                "t2",
                "--saved",
                "/var/tmp/gf-target/stress-listings",
                "--cargo-profile",
                "test",
                "--within",
                "xtask",
                "--since",
                "1111111",
                "--earned",
                earned_file.to_str().expect("utf8 earned"),
            ]
        );

        // Also verify `standard_step_args` for quick Part never emits `:unowned` verbatim.
        let mut quick_req = request;
        quick_req.node.name = "quick".to_owned();
        quick_req.members = vec![":unowned".to_owned()];
        assert_eq!(
            standard_step_args(&quick_req, ""),
            vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
        );
        quick_req.members = vec!["goodfetch-core".to_owned(), ":unowned".to_owned()];
        assert_eq!(
            standard_step_args(&quick_req, ""),
            vec!["test", "quick", "--shuffled-all", "goodfetch-core"]
        );
    }

    #[test]
    fn build_non_rust_extra_env_emits_explicit_docs_site_prebuilt_zero_when_false() {
        let dir = tempfile::tempdir().expect("tempdir");
        let step_evidence_dirs = Arc::new(Mutex::new(Vec::new()));
        let paths = ChunkedPaths {
            t2_junit_dir: dir.path(),
            t2_refs_dir: dir.path(),
            t2_metadata_dir: dir.path(),
            docs_counts_dir: dir.path(),
            docs_run_id: "run-1",
            quarantine_file: dir.path(),
            tools_manifest: dir.path(),
            step_evidence_dirs: &step_evidence_dirs,
        };

        let env_false = build_non_rust_extra_env(&[], &paths, false);
        assert!(
            env_false.contains(&("GOODFETCH_DOCS_SITE_PREBUILT".to_owned(), "0".to_owned())),
            "build_non_rust_extra_env(..., false) must explicitly emit GOODFETCH_DOCS_SITE_PREBUILT=0: {env_false:?}"
        );
        let env_true = build_non_rust_extra_env(&[], &paths, true);
        assert!(
            env_true.contains(&("GOODFETCH_DOCS_SITE_PREBUILT".to_owned(), "1".to_owned())),
            "build_non_rust_extra_env(..., true) must emit GOODFETCH_DOCS_SITE_PREBUILT=1: {env_true:?}"
        );
    }

    fn test_process_executor(root: PathBuf) -> ProcessStepExecutor {
        ProcessStepExecutor {
            records: root.join("records").display().to_string(),
            root,
            form: Form::T2,
            run_mode: RunMode::Unplanned,
            layer: "local".to_owned(),
            planned_head: "deadbeef".to_owned(),
            host_tag: None,
            fail_fast: false,
            observe_t2: false,
            cache_env: crate::environment::GateCacheEnv::default(),
            t2_chunk_size: 4,
            budget_cores: 4,
            budget_memory_gib: 16,
            timing_file: None,
            min_free_gb: 0,
            xtask_bin: None,
            active_groups: Arc::new(ActiveProcessGroups::new()),
            output_lock: Arc::new(Mutex::new(())),
            shared_pool: Arc::new(Mutex::new(TokenPool::new(4, 16))),
            evidence_seq: Arc::new(AtomicUsize::new(0)),
            dirty_worktree_halted: Arc::new(Mutex::new(None)),
            t2_smoke_evidence: Arc::new(Mutex::new(None)),
            docs_site_build_reused: true,
            t2_flags: T2SelectionFlags::default(),
            stress_tier: None,
            head_oid: None,
            subblock: Arc::new(Mutex::new(None)),
        }
    }

    #[test]
    fn run_non_rust_dag_preserves_docs_playwright_junits_while_removing_stale_runner_xmls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let junit_dir = dir.path().join("target/junit");
        std::fs::create_dir_all(&junit_dir).expect("create junit dir");
        for name in [
            "playwright-docs-axe.xml",
            "playwright-docs-links.xml",
            "vitest.xml",
            "pytest.xml",
        ] {
            std::fs::write(junit_dir.join(name), "<testsuite/>").expect("write junit xml");
        }
        std::fs::write(dir.path().join("target/non-junit-failure.txt"), "stale")
            .expect("write stale marker");

        let exec = test_process_executor(dir.path().to_path_buf());
        let step_evidence_dirs = Arc::new(Mutex::new(Vec::new()));
        let paths = ChunkedPaths {
            t2_junit_dir: dir.path(),
            t2_refs_dir: dir.path(),
            t2_metadata_dir: dir.path(),
            docs_counts_dir: dir.path(),
            docs_run_id: "run-1",
            quarantine_file: dir.path(),
            tools_manifest: dir.path(),
            step_evidence_dirs: &step_evidence_dirs,
        };
        let empty_scope = NonRustScope::Members {
            vitest: Vec::new(),
            playwright: Vec::new(),
            pytest: Vec::new(),
        };

        let outcome = exec
            .run_non_rust_dag(
                "t2-suite",
                "t2",
                &empty_scope,
                &[],
                true,
                ResourceDemand {
                    cpu_tokens: 1,
                    memory_gib_tokens: 1,
                    exclusive: None,
                },
                true,
                true,
                &paths,
                Arc::new(Mutex::new(Vec::new())),
                Arc::new(AtomicUsize::new(0)),
            )
            .expect("run_non_rust_dag");
        assert_eq!(outcome.status, 0);

        assert!(junit_dir.join("playwright-docs-axe.xml").is_file());
        assert!(junit_dir.join("playwright-docs-links.xml").is_file());
        assert!(!junit_dir.join("vitest.xml").exists());
        assert!(!junit_dir.join("pytest.xml").exists());
        assert!(!dir.path().join("target/non-junit-failure.txt").exists());

        // Re-seed stale runner XMLs and confirm `clear_evidence("t2-suite")`
        // shares the same sibling-XML guard.
        std::fs::write(junit_dir.join("vitest.xml"), "<testsuite/>").expect("write vitest.xml");
        exec.clear_evidence("t2-suite");
        assert!(junit_dir.join("playwright-docs-axe.xml").is_file());
        assert!(junit_dir.join("playwright-docs-links.xml").is_file());
        assert!(!junit_dir.join("vitest.xml").exists());
    }

    #[test]
    fn fallback_gate_variable_filter_includes_proptest_cases() {
        assert!(is_fallback_gate_variable("PROPTEST_CASES"));
        assert!(is_fallback_gate_variable("CI"));
        assert!(is_fallback_gate_variable("GOODFETCH_FOO"));
        assert!(!is_fallback_gate_variable("GOODFETCH_GATE_RUNTIME_FOO"));
        assert!(!is_fallback_gate_variable("HOME"));
    }
}
