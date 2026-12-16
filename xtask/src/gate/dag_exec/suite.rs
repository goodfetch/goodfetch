//! Suite step execution (`pre-merge` and `t2-suite`): unplanned fallback,
//! chunked Rust and non-Rust phase orchestration, state tracking, and finalization.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::super::dag::{
    FatalGateError, HaltKind, NonRustScope, RawExecutionResult, RecordStatus, ResourceDemand,
    StepExecutionRequest,
};
use super::super::steps::Step;
use super::super::subblock_exec::{
    ISOLATED_RETRY_MAX_NEW_FAILURES, ReusedTimestamps, subblock_suite_for,
};
use super::ProcessStepExecutor;
use super::args::{ChunkedPaths, expected_docs_products, prepare_chunked_dirs, suite_command_args};
use super::evidence::{chunked_record_evidence, ratchet_to_record_status, suite_record_evidence};
use super::process::{classify_failure, effective_exit, interrupted_result};
use crate::budgets::timings::{format_step_cgroup, resolve_cgroup_dir, sample_cgroup_snapshot};
use crate::runners::Runner;

#[derive(Clone, Copy)]
pub(super) struct L2SubblockKeys<'a> {
    pub(super) spec: &'a super::super::subblock_key::SubblockSpec,
    pub(super) jkey: &'a super::super::journal::JournalKey,
    pub(super) content_key: &'a super::super::subblock_key::ContentKey,
}

#[derive(Clone, Copy)]
pub(super) struct RustChunkFlags {
    pub(super) chunked_rust: bool,
    pub(super) capture_insta_refs: bool,
}

#[derive(Clone, Copy)]
struct RustPhaseFlags {
    all_rust_reused: bool,
    chunked_rust: bool,
    capture_insta_refs: bool,
}

#[derive(Clone, Copy)]
struct ChunkedFinalFlags {
    non_rust_waived: bool,
    suite_audit_failed: bool,
    inv_failed: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct SuiteFaults {
    pub(super) audit_failed: bool,
    pub(super) compile_failed: bool,
    pub(super) inventory_failed: bool,
}
pub(super) struct ChunkedSuiteState {
    pub(super) overall: i32,
    pub(super) raw_overall: i32,
    pub(super) suite_nextest_status: i32,
    pub(super) suite_compile_failed: bool,
    pub(super) halt_kind: HaltKind,
    pub(super) any_waived: bool,
    pub(super) breaker_reason: Option<String>,
    pub(super) doctests_failed: bool,
    pub(super) retried_subblocks: BTreeSet<String>,
    pub(super) isolated_retry_budget: Arc<AtomicUsize>,
    pub(super) c4_failed_junits: Vec<&'static str>,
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
    pub(super) fn merge_non_rust(&mut self, nr: NonRustOutcome, dirty: Option<String>) -> bool {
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
pub(super) struct NonRustOutcome {
    pub(super) status: i32,
    pub(super) raw_status: i32,
    pub(super) any_waived: bool,
    pub(super) halt_kind: HaltKind,
    pub(super) breaker_reason: Option<String>,
}
pub(super) struct RanNextestChunk {
    pub(super) crates: Vec<String>,
    /// Optional per-crate subset of canonical binary suffixes executed in this
    /// chunk (empty means all binaries of the crate ran).
    pub(super) only_binaries: BTreeMap<String, BTreeSet<String>>,
    pub(super) ev_dir: String,
    pub(super) refs_file: Option<PathBuf>,
    /// Earliest contributing timestamp from an L2 journal promotion (`X-36`),
    /// clamped via `clamp_reused_at` so L2 -> L1 promotion never resets `MAX_AGE`.
    pub(super) reused_at: Option<u64>,
}
pub(super) struct RanNonRustUnit {
    pub(super) runner: Runner,
    pub(super) packages: Option<Vec<String>>,
    pub(super) ev_dir: String,
    /// Earliest contributing timestamp from an L2 journal promotion (`X-36`).
    pub(super) reused_at: Option<u64>,
}
#[derive(Default)]
pub(super) struct SuiteL1State {
    pub(super) reused_ts: ReusedTimestamps,
    /// Multi-integration-binary crates with partial L1 binary reuse: maps
    /// `krate` -> missing canonical binary suffixes to run via nextest filter.
    pub(super) partial_crate_binaries: BTreeMap<String, Vec<String>>,
    pub(super) ran_nextest_chunks: Vec<RanNextestChunk>,
    pub(super) ran_rustdoc_crates: Vec<String>,
    pub(super) reused_rustdoc_ats: BTreeMap<String, u64>,
    pub(super) ran_non_rust: Arc<Mutex<Vec<RanNonRustUnit>>>,
}

impl ProcessStepExecutor {
    pub(super) fn execute_suite(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let step_name = request.node.name.as_str();
        let step_opt = Step::from_name(step_name);
        let suite_name = step_opt
            .and_then(Step::suite_arg)
            .unwrap_or(Step::PRE_MERGE);
        let junit_rel = step_opt
            .and_then(Step::nextest_junit_rel)
            .unwrap_or("target/nextest/ci/junit.xml");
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
        if Step::is_t2_suite_name(step_name) {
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
        if Step::is_t2_suite_name(step_name) && !manifest_missing && !dirty_tree {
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
        if Step::is_t2_suite_name(step_name) {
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
        let nextest_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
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
        let rust_flags =
            self.rust_phase_flags(step_name, l1_active, rust_crates, &missing_rust_crates);
        let extra_env: &[(&str, &str)] = if Step::is_t2_suite_name(step_name) {
            &[("GOODFETCH_TEST_KEEP_GOING", "1")]
        } else {
            &[]
        };
        if !rust_flags.chunked_rust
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
            rust_flags,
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
            (
                l1_active,
                rust_flags.chunked_rust && !rust_flags.all_rust_reused,
            ),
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
    fn rust_phase_flags(
        &self,
        step_name: &str,
        l1_active: bool,
        rust_crates: &[String],
        missing_rust_crates: &[String],
    ) -> RustPhaseFlags {
        let all_rust_reused = !rust_crates.is_empty() && missing_rust_crates.is_empty();
        let chunked_rust =
            self.fail_fast && self.t2_chunk_size > 0 && rust_crates.len() > self.t2_chunk_size;
        let capture_insta_refs =
            step_name == "pre-merge" && (chunked_rust || (l1_active && !rust_crates.is_empty()));
        RustPhaseFlags {
            all_rust_reused,
            chunked_rust,
            capture_insta_refs,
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
        subblock_suite: super::super::subblock_key::SubblockSuite,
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
        flags: RustPhaseFlags,
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<Option<i32>, FatalGateError> {
        let RustPhaseFlags {
            all_rust_reused,
            chunked_rust,
            capture_insta_refs,
        } = flags;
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
    #[expect(
        clippy::too_many_arguments,
        reason = "internal chunked suite finalizer recording timing, inventory, L1 cache, dedup, and evidence"
    )]
    fn finalize_chunked_suite(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        subblock_suite: super::super::subblock_key::SubblockSuite,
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
            if Step::is_t2_suite_name(step_name) {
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
            ChunkedFinalFlags {
                non_rust_waived,
                suite_audit_failed,
                inv_failed,
            },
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
        flags: ChunkedFinalFlags,
        timing_exit: i32,
        elapsed: u64,
    ) -> RawExecutionResult {
        let ChunkedFinalFlags {
            non_rust_waived,
            suite_audit_failed,
            inv_failed,
        } = flags;
        let halted = state.halt_kind.is_halted();
        let record_status = if state.overall != 0 || halted || inv_failed {
            RecordStatus::Fail
        } else if state.any_waived {
            RecordStatus::Waived
        } else {
            RecordStatus::Pass
        };
        let effective_status = effective_exit(record_status, state.overall);
        if Step::is_t2_suite_name(step_name) {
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
}
