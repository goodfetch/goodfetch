//! Isolated failure retry planning, sibling staging, and execution for
//! non-Rust units (`vitest`, `playwright`, `pytest`).

use std::path::Path;

use super::super::dag::{FatalGateError, RawExecutionResult, StepExecutionRequest};
use super::super::journal::JournalRunner;
use super::super::steps::Step;
use super::super::subblock_exec::{
    IsolatedRetryPlan, materialize_filter_invocations, stage_single_runner_evidence_with_status,
    subblock_suite_for,
};
use super::non_rust::{NonRustL1Record, NonRustL2Acc, NonRustSubExecutor, NonRustUnitIo};
use super::process::{interrupted_result, try_reserve_retry_budget};
use super::suite::L2SubblockKeys;
use crate::output;
use crate::runners::Runner;

impl NonRustSubExecutor {
    pub(super) fn maybe_retry_resumed_non_rust_package(
        &self,
        runner: Runner,
        pkg_opt: Option<&str>,
        plan: &super::super::subblock_exec::L2ResumePlan,
        base_env: &[(String, String)],
        io: NonRustUnitIo<'_>,
        current_rc: i32,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        if !Step::is_t2_suite_name(&self.step_name) || current_rc == 0 || self.parent.interrupted()
        {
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
            L2SubblockKeys {
                spec: &retry_plan.spec,
                jkey: &retry_plan.jkey,
                content_key: &retry_plan.content_key,
            },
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
        spec: &super::super::subblock_key::SubblockSpec,
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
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
    pub(super) fn maybe_retry_isolated_non_rust(
        &self,
        request: &StepExecutionRequest,
        runner: Runner,
        packages: Option<&[String]>,
        ev_dir: &str,
        xml_path: &Path,
        base_env: &[(String, String)],
        io: NonRustUnitIo<'_>,
        elapsed: u64,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        if !Step::is_t2_suite_name(&self.step_name)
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
        let log_path = io.log_path;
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
        self.stage_non_rust_retry_siblings(request, runner, &retry_plan.siblings, io, &mut acc)?;
        for (pkg_opt, plan) in &retry_plan.retries {
            let Some(unit_res) = self.run_one_isolated_non_rust_retry(
                request,
                runner,
                pkg_opt.as_deref(),
                plan,
                &filter_root,
                base_env,
                io,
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
        siblings: &[super::super::subblock_exec::SiblingPackageEvidence],
        io: NonRustUnitIo<'_>,
        acc: &mut NonRustL2Acc,
    ) -> Result<(), FatalGateError> {
        let NonRustUnitIo {
            label,
            log_path,
            junit_abs,
            ..
        } = io;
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
        io: NonRustUnitIo<'_>,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let NonRustUnitIo {
            label,
            log_path,
            junit_abs,
            ..
        } = io;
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
            L2SubblockKeys {
                spec: &plan.spec,
                jkey: &plan.jkey,
                content_key: &plan.content_key,
            },
            &invocations,
            base_env,
            io,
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
    #[expect(
        clippy::too_many_arguments,
        reason = "helper isolates fresh non-Rust retry env setup from NonRustSubExecutor::execute"
    )]
    pub(super) fn maybe_retry_fresh_non_rust_unit(
        &self,
        request: &StepExecutionRequest,
        unit: &str,
        raw_status: i32,
        ev_dir: Option<&str>,
        xml_src: Option<&Path>,
        io: NonRustUnitIo<'_>,
        elapsed: u64,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        if !Step::is_t2_suite_name(&self.step_name) || raw_status == 0 {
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
}
