//! Level 2 per-test non-Rust resume planning, batch execution, completion
//! materialization, and journal evidence merging for `NonRustSubExecutor`.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use super::super::dag::{FatalGateError, RawExecutionResult, StepExecutionRequest};
use super::super::journal::{AttemptSideFragments, JournalRunner};
use super::super::subblock_exec::{
    L2Plan, SubblockSession, is_unowned_sentinel, materialize_filter_invocations, non_rust_kind,
    subblock_suite_for,
};
use super::non_rust::{NonRustL1Record, NonRustL2Acc, NonRustSubExecutor, NonRustUnitIo};
use super::process::{interrupted_result, resolve_existing_xml};
use super::suite::{L2SubblockKeys, RanNonRustUnit};
use crate::output;
use crate::runners::Runner;

impl NonRustSubExecutor {
    pub(super) fn record_non_rust_journal_attempt(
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
    pub(super) fn non_rust_l2_spec(
        &self,
        session: &SubblockSession,
        runner: Runner,
        pkg_opt: Option<String>,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
    ) -> super::super::subblock_key::SubblockSpec {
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
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        inspect_pkgs: &[Option<String>],
        listing: &super::super::subblock_exec::RunnerListing,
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
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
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
    pub(super) fn run_non_rust_l2_batches(
        &self,
        runner: Runner,
        pkg_opt: Option<&str>,
        keys: L2SubblockKeys<'_>,
        invocations: &[Vec<(String, String)>],
        base_env: &[(String, String)],
        io: NonRustUnitIo<'_>,
    ) -> Result<Option<i32>, FatalGateError> {
        let L2SubblockKeys {
            spec,
            jkey,
            content_key,
        } = keys;
        let NonRustUnitIo {
            label,
            log_path,
            junit_abs,
            prefix,
        } = io;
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
        plan: &super::super::subblock_exec::L2ResumePlan,
        base_env: &[(String, String)],
        io: NonRustUnitIo<'_>,
    ) -> Result<Option<RawExecutionResult>, FatalGateError> {
        let NonRustUnitIo {
            label,
            log_path,
            junit_abs,
            prefix,
        } = io;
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
    pub(super) fn merge_non_rust_journal_evidence(
        &self,
        runner: Runner,
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
        merged_slug: &str,
        merged_ev_rel: &str,
        docs_counts_dir: &Path,
    ) -> Result<Option<super::super::journal::MergeJunitReport>, FatalGateError> {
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
    pub(super) fn try_execute_with_l2(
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
                        NonRustUnitIo {
                            label,
                            log_path,
                            junit_abs,
                            prefix,
                        },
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
                NonRustUnitIo {
                    label,
                    log_path,
                    junit_abs,
                    prefix,
                },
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
