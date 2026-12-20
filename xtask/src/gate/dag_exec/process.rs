//! OS process-group lifecycle, signal teardown, timed command execution,
//! compute token lease guards, and worktree/filesystem helpers for `dag_exec`.

use std::collections::BTreeSet;
#[cfg(any(windows, test))]
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::super::dag::{
    FailureClass, FatalGateError, HaltKind, RawExecutionResult, RecordStatus, ResourceDemand,
    TokenPool,
};
use super::super::host;
use super::super::plan::Layer;
use super::super::steps::{Form, Step};
use super::super::subblock_exec::IsolatedRetryPlan;
use super::ProcessStepExecutor;
use crate::budgets::timings::{format_step_cgroup, resolve_cgroup_dir, sample_cgroup_snapshot};
use crate::output;

pub(super) static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
#[expect(
    unsafe_code,
    reason = "install async-signal-safe SIGTERM/SIGINT handler and kill child process groups"
)]
pub(super) mod signals {
    use super::{Command, Ordering, STOP_SIGNAL};

    extern "C" fn handle_signal(sig: libc::c_int) {
        let _ = STOP_SIGNAL.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    }

    pub(in super::super) fn install() {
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

    pub(in super::super) fn terminate_process_group(pgid: i32) {
        if pgid > 0 {
            // SAFETY: `pgid > 0` targets a child process group created by this
            // process via `CommandExt::process_group(0)` with `SIGTERM`.
            unsafe {
                let _ = libc::kill(-pgid, libc::SIGTERM);
            }
        }
    }

    pub(in super::super) fn set_own_process_group(cmd: &mut Command) {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
}

#[cfg(not(unix))]
pub(super) mod signals {
    use super::{Command, Ordering, STOP_SIGNAL};
    pub(in super::super) fn install() {
        STOP_SIGNAL.store(0, Ordering::SeqCst);
    }
    pub(in super::super) fn terminate_process_group(_pgid: i32) {}
    pub(in super::super) fn set_own_process_group(_cmd: &mut Command) {}
}
pub(super) struct ActiveProcessGroups {
    pgids: Mutex<BTreeSet<i32>>,
    terminating: AtomicBool,
}

impl ActiveProcessGroups {
    pub(super) fn new() -> Self {
        Self {
            pgids: Mutex::new(BTreeSet::new()),
            terminating: AtomicBool::new(false),
        }
    }

    pub(super) fn register(&self, pgid: i32) {
        if let Ok(mut guard) = self.pgids.lock() {
            guard.insert(pgid);
        }
        if self.terminating.load(Ordering::SeqCst) {
            signals::terminate_process_group(pgid);
        }
    }

    pub(super) fn unregister(&self, pgid: i32) {
        if let Ok(mut guard) = self.pgids.lock() {
            guard.remove(&pgid);
        }
    }

    pub(super) fn terminate_all(&self) {
        self.terminating.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.pgids.lock() {
            for &pgid in guard.iter() {
                signals::terminate_process_group(pgid);
            }
        }
    }

    pub(super) fn is_terminating(&self) -> bool {
        self.terminating.load(Ordering::SeqCst)
    }
}
pub(super) struct ComputeLeaseGuard {
    pool: Arc<Mutex<TokenPool>>,
    demand: ResourceDemand,
}

impl ComputeLeaseGuard {
    pub(super) fn new(pool: Arc<Mutex<TokenPool>>, demand: ResourceDemand) -> Self {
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
    pub(super) fn form_str(&self) -> &'static str {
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
    pub(super) fn is_test_step(name: &str) -> bool {
        Step::from_name(name).is_some_and(Step::is_test_step)
    }
    pub(super) fn utc_now() -> String {
        jiff::Timestamp::now()
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    }
    pub(super) fn emit_line(&self, prefix: Option<&str>, text: &str) {
        let _guard = self.output_lock.lock();
        match prefix {
            Some(mark) => output::line(&format!("[{mark}] {text}")),
            None => output::line(text),
        }
    }
    pub(super) fn append_timing(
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
    pub(super) fn layer_enum(&self) -> Layer {
        Layer::from_name(&self.layer).unwrap_or(Layer::Merge)
    }
    pub(super) fn build_xtask_command(&self, args: &[String]) -> Command {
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
    pub(super) fn close_run(&self) -> bool {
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
    pub(super) fn is_dirty_halted(&self) -> Option<String> {
        self.dirty_worktree_halted
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }
    pub(super) fn check_worktree_clean(&self, label: &str) -> bool {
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
    pub(super) fn build_just_command(
        &self,
        args: &[String],
        extra_env: &[(&str, &str)],
    ) -> Command {
        let mut cmd = Command::new(just_program());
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
    pub(super) fn spawn_and_wait(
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
    pub(super) fn free_disk_gb(&self) -> u64 {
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
    pub(super) fn run_timed(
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
    pub(super) fn resolve_step_halt(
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
    pub(super) fn interrupted(&self) -> bool {
        self.active_groups.is_terminating() || STOP_SIGNAL.load(Ordering::SeqCst) != 0
    }
    pub(super) fn emit_step_end_and_timing(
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
}

pub(super) fn resolve_existing_xml(primary: &Path, fallback: Option<&Path>) -> Option<PathBuf> {
    if primary.is_file() {
        Some(primary.to_path_buf())
    } else {
        fallback.filter(|p| p.is_file()).map(Path::to_path_buf)
    }
}
pub(super) fn effective_exit(record_status: RecordStatus, raw_or_status: i32) -> i32 {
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
pub(super) fn try_reserve_retry_budget(budget: &AtomicUsize, needed: usize) -> bool {
    if needed == 0 {
        return false;
    }
    budget
        .try_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
            remaining.checked_sub(needed)
        })
        .is_ok()
}
pub(super) fn try_reserve_retry_budget_for_plans<K>(
    budget: &AtomicUsize,
    plans: &[(K, IsolatedRetryPlan)],
) -> bool {
    let total_new: usize = plans.iter().map(|(_, p)| p.new_failures.len()).sum();
    try_reserve_retry_budget(budget, total_new)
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
pub(super) fn classify_failure(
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
pub(super) fn interrupted_result(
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
pub(super) fn sorted_xml_files(dir: &Path) -> Vec<PathBuf> {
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
pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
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
/// Resolves `just.exe` or `just.cmd` in Windows `PATH` directory order so
/// stand-in `just.cmd` wrappers earlier in `PATH` take precedence over a host
/// `just.exe` later in `PATH` (`Command::new("just")` skips `.cmd` shims).
#[cfg(any(windows, test))]
pub(super) fn resolve_windows_just_in_path(path: &OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let exe = dir.join("just.exe");
        if exe.is_file() {
            return Some(exe);
        }
        let cmd = dir.join("just.cmd");
        if cmd.is_file() {
            return Some(cmd);
        }
    }
    None
}

fn just_program() -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PATH")
        && let Some(found) = resolve_windows_just_in_path(&path)
    {
        return found;
    }
    PathBuf::from("just")
}

pub(super) fn is_clean_git_worktree(root: &Path) -> bool {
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
