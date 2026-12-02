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

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context as _, Result};

use super::budget::DEFAULT_MIN_FREE_GB;
use super::dag::{
    DagNode, FailureClass, FatalGateError, KeyValues, NON_RUST_OVERLAP_MIN_CORES, PlanHeader,
    RawExecutionResult, ResourceDemand, SchedulerConfig, StepAction, StepExecutionRequest,
    StepExecutor, StepOutcome, StepVerdict, TokenPool, build_dag, build_non_rust_dag,
    parse_listing, schedule_dag_with_pool,
};
use super::host;
use super::steps::{Form, Kind, Stage};
use crate::output;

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

#[derive(Clone)]
struct ProcessStepExecutor {
    root: PathBuf,
    form: Form,
    planning: bool,
    layer: String,
    records: String,
    planned_head: String,
    fail_fast: bool,
    observe_t2: bool,
    t2_chunk_size: usize,
    budget_cores: usize,
    budget_memory_gib: u64,
    timing_file: Option<PathBuf>,
    min_free_gb: u64,
    xtask_bin: Option<PathBuf>,
    active_groups: Arc<ActiveProcessGroups>,
    output_lock: Arc<Mutex<()>>,
    shared_pool: Arc<Mutex<TokenPool>>,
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

    fn append_timing(&self, step: &str, elapsed: u64, status: i32) {
        let Some(path) = &self.timing_file else {
            return;
        };
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "step\t{step}\t{elapsed}\t{status}");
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
            "t2-suite" => {
                let _ = std::fs::remove_dir_all(target.join("t2-junit"));
                let _ = std::fs::remove_file(target.join("nextest/t2/junit.xml"));
                for xml in sorted_xml_files(&target.join("junit")) {
                    let _ = std::fs::remove_file(xml);
                }
                let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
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
        explicit_junit: Option<&Path>,
    ) -> Result<i32, FatalGateError> {
        if self.form != Form::T2 {
            return Ok(status);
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
        let has_junit = collect_ratchet_junits(&target, step, explicit_junit, &mut args);
        if status == 0 && !has_junit && !has_non_junit {
            return Ok(0);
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
                let msg = if self.observe_t2 {
                    format!(
                        "Gate step {step}: non-blocking under --observe-t2 observation window (exit status {status})"
                    )
                } else {
                    format!(
                        "Gate step {step}: all failures accounted for in the known-failures ratchet (no-new-red T2 pass)"
                    )
                };
                output::error(&msg);
            }
            Ok(0)
        } else {
            Ok(status)
        }
    }

    fn check_t2_circuit_breaker(
        &self,
        step: &str,
        status: i32,
        log_file: Option<&Path>,
        explicit_junit: Option<&Path>,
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
        self.emit_line(
            prefix,
            &format!("Gate step {step}: started at {}", Self::utc_now()),
        );
        let cmd = self.build_just_command(args, extra_env);
        let status = self.spawn_and_wait(cmd, prefix, stderr_log)?;
        let elapsed = start.elapsed().as_secs();
        self.emit_line(
            prefix,
            &format!(
                "Gate step {step}: ended at {} after {elapsed} s, exit status {status}",
                Self::utc_now()
            ),
        );
        self.append_timing(step, elapsed, status);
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
        if self.planning {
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
        let log_path = self.root.join(format!("target/t2-logs/{step_name}.log"));
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let suite_args = suite_command_args(request, suite_name);
        let extra_env: &[(&str, &str)] = if step_name == "t2-suite" {
            &[("GOODFETCH_TEST_KEEP_GOING", "1")]
        } else {
            &[]
        };

        let start = Instant::now();
        self.emit_line(
            None,
            &format!("Gate step {step_name}: started at {}", Self::utc_now()),
        );
        let nextest_status = self.spawn_and_wait(
            self.build_just_command(&suite_args, extra_env),
            None,
            log_opt,
        )?;
        let (mut status, audit_failed) =
            self.maybe_run_features_audit(step_name, nextest_status, log_opt)?;
        let elapsed = start.elapsed().as_secs();
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: ended at {} after {elapsed} s, exit status {status}",
                Self::utc_now()
            ),
        );
        self.append_timing(step_name, elapsed, status);

        if self.interrupted() {
            return Ok(interrupted_result(status, elapsed, log_opt, true));
        }
        let raw_exit = status;
        if step_name == "t2-suite" {
            status = self.evaluate_t2_ratchet(step_name, status, None)?;
        }
        let breaker_reason = (status != 0 && self.fail_fast)
            .then(|| self.check_t2_circuit_breaker(step_name, status, log_opt, None))
            .flatten();
        let halted = breaker_reason.is_some();
        let evidence = suite_record_evidence(
            &self.root,
            junit_rel,
            status,
            nextest_status,
            audit_failed,
            halted,
        );
        Ok(RawExecutionResult {
            raw_exit_status: raw_exit,
            effective_status: status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(raw_exit, status, halted),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halted,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: true,
            interrupted: false,
        })
    }

    fn rust_crates_for_suite(&self, request: &StepExecutionRequest) -> Vec<String> {
        let members: &[String] = if request.action == StepAction::Part {
            &request.members
        } else {
            &request.all_plan_members
        };
        members
            .iter()
            .filter(|m| {
                m.as_str() != "-"
                    && !m.contains('/')
                    && !m.starts_with(':')
                    && !self.root.join(m).join("package.json").is_file()
                    && !self.root.join(m).join("pyproject.toml").is_file()
                    && !self.root.join(m).is_file()
            })
            .cloned()
            .collect()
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
            self.emit_line(
                None,
                &format!(
                    "Gate step {step_name}: ended at {} after {elapsed} s, exit status {extract_status}",
                    Self::utc_now()
                ),
            );
            self.append_timing(step_name, elapsed, extract_status);
            return Ok(Some(RawExecutionResult {
                raw_exit_status: extract_status,
                effective_status: extract_status,
                elapsed_secs: elapsed,
                failure_class: classify_failure(extract_status, extract_status, false),
                log_path: Some(extract_log),
                junit_path: None,
                halted: false,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            }));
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
        let t2_junit_dir = target.join("t2-junit");
        let _ = std::fs::remove_dir_all(&t2_junit_dir);
        let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
        let _ = std::fs::create_dir_all(&t2_junit_dir);
        let extra_env: &[(&str, &str)] = if step_name == "t2-suite" {
            &[("GOODFETCH_TEST_KEEP_GOING", "1")]
        } else {
            &[]
        };

        let start = Instant::now();
        self.emit_line(
            None,
            &format!("Gate step {step_name}: started at {}", Self::utc_now()),
        );
        if let Some(early) = self.ensure_docs_samples_extracted(step_name, &target, start)? {
            return Ok(early);
        }

        let RustChunksOutcome {
            mut overall,
            suite_nextest_status,
            mut halted,
            mut breaker_reason,
            doctests_failed,
        } = self.run_rust_chunks(
            request,
            suite_name,
            junit_rel,
            rust_crates,
            extra_env,
            &t2_junit_dir,
        )?;

        if !halted && !self.interrupted() {
            let (nr_status, nr_breaker) = self.run_non_rust_dag(
                step_name,
                suite_name,
                extra_env,
                doctests_failed,
                request.node.demand,
            )?;
            if nr_status != 0 && overall == 0 {
                overall = nr_status;
            }
            if let Some(reason) = nr_breaker {
                breaker_reason = Some(reason);
                halted = true;
            }
        }

        let (suite_audit_failed, mut overall) =
            self.run_chunked_features_audit(step_name, halted, overall)?;

        let elapsed = start.elapsed().as_secs();
        self.emit_line(
            None,
            &format!(
                "Gate step {step_name}: ended at {} after {elapsed} s, exit status {overall}",
                Self::utc_now()
            ),
        );
        self.append_timing(step_name, elapsed, overall);
        if self.interrupted() {
            return Ok(interrupted_result(overall, elapsed, None, true));
        }

        let raw_exit = overall;
        if step_name == "t2-suite" && halted && self.observe_t2 {
            let br = breaker_reason.as_deref().unwrap_or("circuit breaker");
            output::error(&format!(
                "note[observe-t2] chunked {step_name} halted ({br}) during --observe-t2 ramp (non-blocking)"
            ));
            overall = 0;
            halted = false;
            breaker_reason = None;
        }
        let evidence = chunked_record_evidence(
            &self.root,
            &t2_junit_dir,
            overall,
            suite_nextest_status,
            suite_audit_failed,
            halted,
        );
        Ok(RawExecutionResult {
            raw_exit_status: raw_exit,
            effective_status: overall,
            elapsed_secs: elapsed,
            failure_class: classify_failure(raw_exit, overall, halted),
            log_path: None,
            junit_path: None,
            halted,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: true,
            interrupted: false,
        })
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

    fn run_rust_chunks(
        &self,
        request: &StepExecutionRequest,
        suite_name: &str,
        junit_rel: &str,
        rust_crates: &[String],
        extra_env: &[(&str, &str)],
        t2_junit_dir: &Path,
    ) -> Result<RustChunksOutcome, FatalGateError> {
        let action = request.action;
        let step_name = request.node.name.as_str();
        let target = self.root.join("target");
        let mut overall = 0;
        let mut suite_nextest_status = 0;
        let mut halted = false;
        let mut breaker_reason = None;
        let mut doctests_failed = false;

        let mut rust_env: Vec<(&str, &str)> = extra_env.to_vec();
        rust_env.push(("GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK", "1"));

        let batches: Vec<Vec<String>> = if !rust_crates.is_empty() {
            if self.fail_fast && self.t2_chunk_size > 0 && rust_crates.len() > self.t2_chunk_size {
                rust_crates
                    .chunks(self.t2_chunk_size)
                    .map(<[String]>::to_vec)
                    .collect()
            } else {
                vec![rust_crates.to_vec()]
            }
        } else if action == StepAction::Run {
            vec![vec!["--rust-only".to_owned()]]
        } else {
            Vec::new()
        };

        for (idx, chunk) in batches.iter().enumerate() {
            if halted || self.interrupted() {
                continue;
            }
            let chunk_num = idx + 1;
            let chunk_log = target.join(format!("t2-logs/{step_name}-chunk-{chunk_num}.log"));
            let _ = std::fs::remove_file(self.root.join(junit_rel));
            let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));

            let mut args = vec!["test".to_owned(), suite_name.to_owned()];
            args.extend(chunk.iter().cloned());
            let (mut chunk_status, _) = self.run_timed(
                &format!("{step_name}-chunk-{chunk_num}"),
                None,
                &args,
                &rust_env,
                Some(&chunk_log),
            )?;

            if std::fs::read_to_string(target.join("non-junit-failure.txt"))
                .is_ok_and(|text| text.lines().any(|line| line.starts_with("doctests:")))
            {
                doctests_failed = true;
            }

            let chunk_xml = t2_junit_dir.join(format!("chunk-{chunk_num}.xml"));
            if self.root.join(junit_rel).is_file() {
                let _ = std::fs::copy(self.root.join(junit_rel), &chunk_xml);
            }
            if step_name == "t2-suite" {
                chunk_status =
                    self.evaluate_t2_ratchet(step_name, chunk_status, Some(&chunk_xml))?;
            }
            if chunk_status != 0 {
                if overall == 0 {
                    overall = chunk_status;
                }
                if suite_nextest_status == 0 || chunk_status != 100 {
                    suite_nextest_status = chunk_status;
                }
                if self.fail_fast
                    && let Some(reason) = self.check_t2_circuit_breaker(
                        step_name,
                        chunk_status,
                        Some(&chunk_log),
                        None,
                    )
                {
                    breaker_reason = Some(reason);
                    halted = true;
                }
            }
        }
        Ok(RustChunksOutcome {
            overall,
            suite_nextest_status,
            halted,
            breaker_reason,
            doctests_failed,
        })
    }

    fn run_non_rust_dag(
        &self,
        step_name: &str,
        suite_name: &str,
        extra_env: &[(&str, &str)],
        doctests_failed: bool,
        parent_demand: ResourceDemand,
    ) -> Result<(i32, Option<String>), FatalGateError> {
        let target = self.root.join("target");
        for xml in sorted_xml_files(&target.join("junit")) {
            let _ = std::fs::remove_file(xml);
        }
        let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));

        if suite_name != "quick" {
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
            if self.interrupted() || tools_status != 0 {
                return Ok((tools_status, None));
            }
        }

        let nodes = build_non_rust_dag(
            suite_name,
            self.budget_cores,
            self.budget_memory_gib,
            None,
            doctests_failed,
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
            extra_env: extra_env
                .iter()
                .map(|&(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        });
        let _compute_lease = ComputeLeaseGuard::new(Arc::clone(&self.shared_pool), parent_demand);
        let summary = schedule_dag_with_pool(
            &nodes,
            &sub_config,
            &sub_exec,
            Arc::clone(&self.shared_pool),
        )?;
        if summary.interrupted_signal.is_some() {
            return Ok((143, None));
        }
        let status = summary.first_red_status.unwrap_or(0);
        let breaker = summary
            .outcomes
            .iter()
            .find_map(|o| o.halted.then(|| o.reason.clone()).flatten());
        Ok((status, breaker))
    }
}

struct RustChunksOutcome {
    overall: i32,
    suite_nextest_status: i32,
    halted: bool,
    breaker_reason: Option<String>,
    doctests_failed: bool,
}

struct NonRustSubExecutor {
    parent: ProcessStepExecutor,
    step_name: String,
    extra_env: Vec<(String, String)>,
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

        let mut env_owned = self.extra_env.clone();
        env_owned.extend(request.node.env_overrides.iter().cloned());
        let env_pairs: Vec<(&str, &str)> = env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();

        let (raw_status, elapsed) = self.parent.run_timed(
            &label,
            prefix,
            &request.node.just,
            &env_pairs,
            Some(&log_path),
        )?;
        if self.parent.interrupted() {
            return Ok(interrupted_result(
                raw_status,
                elapsed,
                Some(&log_path),
                unit != "docs-samples-check",
            ));
        }

        let mut status = raw_status;
        if unit == "docs-samples-check" {
            if raw_status != 0 {
                let target = self.parent.root.join("target");
                let _ = std::fs::create_dir_all(&target);
                if let Ok(mut file) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(target.join("non-junit-failure.txt"))
                {
                    let _ = writeln!(file, "docs-samples-check:{raw_status}");
                }
                if self.step_name == "t2-suite" && self.parent.observe_t2 {
                    output::error(&format!(
                        "note[observe-t2] gate step {label} exited {raw_status} during --observe-t2 ramp (non-blocking)"
                    ));
                    status = 0;
                }
            }
        } else if self.step_name == "t2-suite" {
            status = self
                .parent
                .evaluate_t2_ratchet(&label, status, junit_abs.as_deref())?;
        }

        let breaker_reason = (status != 0)
            .then(|| {
                self.parent.check_t2_circuit_breaker(
                    &label,
                    status,
                    Some(&log_path),
                    junit_abs.as_deref(),
                )
            })
            .flatten();
        let halted = breaker_reason.is_some();

        Ok(RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status: status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(raw_status, status, halted),
            log_path: Some(log_path),
            junit_path: request.node.junit_path.clone(),
            halted,
            breaker_reason,
            record_evidence: Vec::new(),
            ran_test_step: unit != "docs-samples-check",
            interrupted: false,
        })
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

        let prefix = matches!(node.kind, Kind::Beside | Kind::After).then_some(step);
        let ran_test = Self::is_test_step(step);
        if node.kind == Kind::Step {
            self.clear_evidence(step);
        }
        let started_epoch = jiff::Timestamp::now().as_second();
        let args = standard_step_args(request, &self.records);
        let extra_env: &[(&str, &str)] = if self.form == Form::T2 && step == "smoke-journeys" {
            &[("GOODFETCH_TEST_KEEP_GOING", "1")]
        } else {
            &[]
        };

        let log_path = self.root.join(format!("target/t2-logs/{step}.log"));
        let capture_log = matches!(node.kind, Kind::Beside | Kind::After)
            || (node.stage == Stage::T2Integration && self.fail_fast);
        let log_opt = capture_log.then_some(log_path.as_path());

        let (raw_status, elapsed) = self.run_timed(step, prefix, &args, extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, ran_test));
        }

        let mut status = raw_status;
        if self.form == Form::T2 && node.stage == Stage::T2Integration {
            if step == "smoke-journeys" {
                status = self.evaluate_t2_ratchet(step, status, None)?;
            } else if status != 0 && self.observe_t2 {
                output::error(&format!(
                    "note[observe-t2] gate step {step} exited {status} during --observe-t2 ramp (non-blocking)"
                ));
                status = 0;
            }
        }

        let breaker_reason = (status != 0 && node.stage == Stage::T2Integration && self.fail_fast)
            .then(|| self.check_t2_circuit_breaker(step, status, log_opt, None))
            .flatten();
        let evidence = if status != 0 && step == "stress" {
            stress_record_evidence(&self.root, started_epoch)
        } else {
            Vec::new()
        };
        let halted = breaker_reason.is_some();

        Ok(RawExecutionResult {
            raw_exit_status: raw_status,
            effective_status: status,
            elapsed_secs: elapsed,
            failure_class: classify_failure(raw_status, status, halted),
            log_path: log_opt.map(Path::to_path_buf),
            junit_path: None,
            halted,
            breaker_reason,
            record_evidence: evidence,
            ran_test_step: ran_test,
            interrupted: false,
        })
    }

    fn record(&self, node: &DagNode, result: &RawExecutionResult) -> Result<(), FatalGateError> {
        if !self.planning || self.planned_head == "none" || node.kind == Kind::Command {
            return Ok(());
        }
        let mut args = vec![
            "_gate-record".to_owned(),
            self.layer.clone(),
            self.planned_head.clone(),
            node.name.clone(),
            if result.effective_status == 0 {
                "pass".to_owned()
            } else {
                "fail".to_owned()
            },
        ];
        if result.effective_status != 0 {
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
        for rel in ["target/nextest", "target/junit", "target/smoke-junit"] {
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
            StepAction::Covered | StepAction::Left | StepAction::OnlyFiltered => {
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

fn standard_step_args(request: &StepExecutionRequest, records: &str) -> Vec<String> {
    let mut args = match (request.node.name.as_str(), request.action) {
        ("stress", StepAction::Part) => {
            let earned = format!("{records}/{}.earned", request.planned_head);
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
            let mut a = vec![
                "test".to_owned(),
                "quick".to_owned(),
                "--shuffled-all".to_owned(),
            ];
            a.extend(request.members.iter().cloned());
            a
        }
        ("perf", _) => {
            let mut a = request.node.just.clone();
            if let Some(base) = &request.perf_base {
                a.push(base.clone());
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

fn suite_record_evidence(
    root: &Path,
    junit_rel: &str,
    status: i32,
    nextest_status: i32,
    audit_failed: bool,
    halted: bool,
) -> Vec<String> {
    let mut evidence = Vec::new();
    if status != 0 && !audit_failed {
        let junit_path = root.join(junit_rel);
        if halted && nextest_status != 0 && junit_path.is_file() {
            evidence.extend([
                "--junit".to_owned(),
                junit_rel.to_owned(),
                "--halted".to_owned(),
            ]);
        } else if nextest_status == 100 && status == 100 {
            evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
        }
    }
    evidence
}

fn chunked_record_evidence(
    root: &Path,
    t2_junit_dir: &Path,
    overall: i32,
    suite_nextest_status: i32,
    suite_audit_failed: bool,
    halted: bool,
) -> Vec<String> {
    let mut evidence = Vec::new();
    if overall != 0 && !suite_audit_failed && (halted || suite_nextest_status == 100) {
        let xmls = sorted_xml_files(t2_junit_dir);
        for xml in &xmls {
            if let Ok(rel) = xml.strip_prefix(root) {
                evidence.push("--junit".to_owned());
                evidence.push(rel.display().to_string());
            }
        }
        if halted && !xmls.is_empty() {
            evidence.push("--halted".to_owned());
        }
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

fn classify_failure(raw_status: i32, effective_status: i32, halted: bool) -> FailureClass {
    if effective_status == 0 {
        if raw_status == 0 {
            FailureClass::None
        } else {
            FailureClass::RatchetWaived
        }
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
        elapsed_secs: elapsed,
        failure_class: FailureClass::None,
        log_path: log_opt.map(Path::to_path_buf),
        junit_path: None,
        halted: false,
        breaker_reason: None,
        record_evidence: Vec::new(),
        ran_test_step,
        interrupted: true,
    }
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
    Ok((
        kv,
        PlanHeader {
            previous,
            planned_head,
            perf_base,
        },
    ))
}

/// CLI entry point for `xtask gate run`: executes a planned or unplanned gate
/// form through the resource-token step DAG scheduler.
pub(crate) fn run(arguments: &RunArguments, root: &Path) -> Result<ExitCode> {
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
    let config = SchedulerConfig {
        total_cpu: arguments.budget_cores,
        total_memory_gib: arguments.budget_memory_gib,
        fail_fast: arguments.fail_fast,
        only: arguments.only.clone().filter(|s| !s.is_empty()),
        plan,
        plan_header,
    };
    let shared_pool = config.new_pool();
    let executor = Arc::new(ProcessStepExecutor {
        root: root.to_path_buf(),
        form: arguments.form,
        planning,
        layer: arguments.layer.clone(),
        records: arguments.records.clone(),
        planned_head: config.plan_header.planned_head.clone(),
        fail_fast: arguments.fail_fast,
        observe_t2: arguments.observe_t2,
        t2_chunk_size: arguments.t2_chunk_size,
        budget_cores: arguments.budget_cores,
        budget_memory_gib: arguments.budget_memory_gib,
        timing_file: arguments.timing_file.clone(),
        min_free_gb: arguments.min_free_gb,
        xtask_bin: arguments.xtask_bin.clone(),
        active_groups: Arc::new(ActiveProcessGroups::new()),
        output_lock: Arc::new(Mutex::new(())),
        shared_pool: Arc::clone(&shared_pool),
    });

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

    let any_failed = summary.outcomes.iter().any(|o| {
        matches!(
            o.verdict,
            StepVerdict::Failed | StepVerdict::RedElsewhere | StepVerdict::Halted
        )
    });
    if summary.red.is_empty() && !any_failed {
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
