//! Standard gate step execution, `docs-site-axe` cached lookup and recording,
//! and standard-step outcome finalization for `dag_exec`.

use std::path::Path;
use std::process::Command;

use super::super::dag::{
    FailureClass, FatalGateError, HaltKind, KeyValues, RawExecutionResult, RecordStatus,
    StepExecutionRequest,
};
use super::super::host;
use super::super::steps::{Form, Kind, Stage};
use super::super::subblock_exec::ReusedTimestamps;
use super::ProcessStepExecutor;
use super::args::{
    append_prebuilt_nextest_env, is_fallback_gate_variable, standard_step_args, standard_step_env,
};
use super::evidence::{ratchet_to_record_status, stress_record_evidence};
use super::process::{classify_failure, effective_exit, interrupted_result};
use crate::output;

impl ProcessStepExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for standard gate step outcomes"
    )]
    pub(super) fn finalize_standard_step(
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
            "gate".to_owned(),
            "docs-axe".to_owned(),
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
            .build_xtask_command(&lookup_args)
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `xtask gate docs-axe lookup`: {err}"),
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
            .build_xtask_command(&["gate".to_owned(), "docs-axe".to_owned(), "key".to_owned()])
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `xtask gate docs-axe key`: {err}"),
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
    pub(super) fn execute_docs_site_axe(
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
    #[expect(
        clippy::too_many_arguments,
        reason = "internal finalizer for standard and L1-backed gate step outcomes"
    )]
    pub(super) fn finalize_standard_step_with_evidence(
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
    pub(super) fn execute_standard_step(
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
