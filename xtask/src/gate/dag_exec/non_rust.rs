//! Non-Rust sub-DAG orchestration (`vitest`, `playwright`, `pytest`, and
//! `docs-samples-check`), fresh package execution, and unit finalization.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::super::dag::{
    FailureClass, FatalGateError, HaltKind, NON_RUST_OVERLAP_MIN_CORES, NonRustScope, PlanHeader,
    RawExecutionResult, RecordStatus, ResourceDemand, SchedulerConfig, StepExecutionRequest,
    StepExecutor, StepOutcome, build_non_rust_dag, schedule_dag_with_pool,
};
use super::super::steps::Step;
use super::ProcessStepExecutor;
use super::args::{
    ChunkedPaths, build_fresh_non_rust_args, build_non_rust_extra_env, sanitize_non_rust_just_args,
};
use super::evidence::{
    append_non_junit_failure, clear_non_rust_junit_dir, ratchet_to_record_status,
};
use super::process::{
    ComputeLeaseGuard, STOP_SIGNAL, classify_failure, effective_exit, interrupted_result,
    resolve_existing_xml,
};
use super::suite::{NonRustOutcome, RanNonRustUnit};
use crate::runners::Runner;

impl ProcessStepExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal split non-Rust DAG runner receiving parent budget demand, L1 tracker, and shared paths"
    )]
    pub(super) fn run_non_rust_dag(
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

#[derive(Clone, Copy)]
pub(super) struct NonRustUnitIo<'a> {
    pub(super) label: &'a str,
    pub(super) log_path: &'a Path,
    pub(super) junit_abs: Option<&'a Path>,
    pub(super) prefix: Option<&'a str>,
}

pub(super) struct NonRustSubExecutor {
    pub(super) parent: ProcessStepExecutor,
    pub(super) step_name: String,
    pub(super) docs_site_prebuilt: bool,
    pub(super) extra_env: Vec<(String, String)>,
    pub(super) step_evidence_dirs: Arc<Mutex<Vec<String>>>,
    pub(super) scope: NonRustScope,
    pub(super) ran_non_rust: Arc<Mutex<Vec<RanNonRustUnit>>>,
    pub(super) retried_subblocks: Arc<Mutex<BTreeSet<String>>>,
    pub(super) isolated_retry_budget: Arc<AtomicUsize>,
}
pub(super) enum NonRustL1Record {
    Skip,
    Scope,
    Explicit {
        packages: Option<Vec<String>>,
        reused_at: Option<u64>,
    },
}
#[derive(Default)]
pub(super) struct NonRustL2Acc {
    pub(super) overall_raw: i32,
    pub(super) any_waived: bool,
    pub(super) halt_kind: HaltKind,
    pub(super) breaker_reason: Option<String>,
}

impl NonRustL2Acc {
    pub(super) fn is_halted(&self) -> bool {
        self.halt_kind.is_halted()
    }

    pub(super) fn merge(&mut self, unit_res: RawExecutionResult) {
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

    pub(super) fn finish(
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
        if Step::is_t2_suite_name(&self.step_name) {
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
            NonRustUnitIo {
                label: &label,
                log_path: &log_path,
                junit_abs: junit_abs.as_deref(),
                prefix,
            },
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

impl NonRustSubExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for a single split non-Rust DAG unit"
    )]
    pub(super) fn finalize_unit(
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
        } else if Step::is_t2_suite_name(&self.step_name) && !manifest_missing && !dirty_tree {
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
    pub(super) fn scope_packages_for(&self, runner: Runner) -> Option<Vec<String>> {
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
    pub(super) fn run_fresh_non_rust_packages(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        fresh_pkgs: &[Option<String>],
        base_env: &[(String, String)],
        io: NonRustUnitIo<'_>,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let NonRustUnitIo {
            label,
            log_path,
            junit_abs,
            prefix,
        } = io;
        let suite_arg = Step::from_name(&self.step_name)
            .and_then(Step::suite_arg)
            .unwrap_or(Step::PRE_MERGE);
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
        if Step::is_t2_suite_name(&self.step_name)
            && raw_status != 0
            && let Some(ref xml_path) = xml_src
            && let Some(retried) = self.maybe_retry_isolated_non_rust(
                request,
                runner,
                pkg_slice.as_deref(),
                &ev_dir,
                xml_path,
                base_env,
                io,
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
}
