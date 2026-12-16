//! Level 2 per-test rustdoc/doctest resume planning, batch execution, and
//! isolated rustdoc retry for `dag_exec`.

use std::collections::BTreeSet;

use super::super::dag::FatalGateError;
use super::super::journal::{JournalRunner, TestOutcome};
use super::super::steps::Step;
use super::super::subblock_exec::{
    L2Plan, SubblockSession, materialize_filter_invocations, parse_rustdoc_outcomes_for_crate,
    subblock_suite_for,
};
use super::ProcessStepExecutor;
use super::args::ChunkedPaths;
use super::evidence::record_doctest_failure;
use super::process::try_reserve_retry_budget_for_plans;
use super::suite::{ChunkedSuiteState, SuiteL1State};
use crate::output;

struct DoctestL2Plan {
    krate: String,
    passed_count: usize,
    remaining_count: usize,
    filter_plan: super::super::journal::ResumeFilterPlan,
}

#[derive(Clone, Copy)]
struct DoctestL2Context<'a> {
    step_name: &'a str,
    suite: super::super::subblock_key::SubblockSuite,
    nextest_profile: &'a str,
    base_env: &'a [(&'a str, &'a str)],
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

impl ProcessStepExecutor {
    fn plan_doctests_l2(
        &self,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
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
    fn run_resumed_doctest_crate(
        &self,
        ctx: DoctestL2Context<'_>,
        plan: &DoctestL2Plan,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<bool, FatalGateError> {
        let DoctestL2Context {
            step_name,
            suite,
            nextest_profile,
            base_env,
        } = ctx;
        let DoctestL2Plan {
            krate,
            passed_count,
            remaining_count,
            filter_plan,
        } = plan;
        let krate = krate.as_str();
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
            if let Some((rep_earliest, rep_l1_allowed)) =
                self.record_resumed_rustdoc_journal(ctx, krate, &log_text, doc_status, interrupted)
            {
                earliest_at = Some(earliest_at.map_or(rep_earliest, |t| t.min(rep_earliest)));
                if !rep_l1_allowed {
                    l1_allowed = false;
                }
            }
            if interrupted {
                return Ok(true);
            }
            if doc_status != 0 {
                if Step::is_t2_suite_name(step_name)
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
    fn record_resumed_rustdoc_journal(
        &self,
        ctx: DoctestL2Context<'_>,
        krate: &str,
        log_text: &str,
        doc_status: i32,
        interrupted: bool,
    ) -> Option<(u64, bool)> {
        if log_text.is_empty() {
            return None;
        }
        let guard = self.subblock.lock().ok()?;
        let session = guard.as_ref()?;
        let rep = session
            .record_rustdoc_journal_from_log(
                ctx.step_name,
                ctx.suite,
                ctx.nextest_profile,
                krate,
                log_text,
                doc_status,
                interrupted,
                SubblockSession::current_unix_secs(),
            )
            .ok()??;
        Some((rep.earliest_at, rep.l1_promotion_allowed))
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "retrying isolated rustdoc failures needs step coordinates, crates, log text, base env, and shared suite state"
    )]
    fn maybe_retry_isolated_rustdoc(
        &self,
        step_name: &str,
        suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        crates: &[String],
        log_text: &str,
        base_env: &[(&str, &str)],
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<bool>, FatalGateError> {
        if !Step::is_t2_suite_name(step_name) || log_text.is_empty() {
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
    pub(super) fn run_doctests_with_l2(
        &self,
        step_name: &str,
        doctest_crates: &[String],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
        let tools_str = paths.tools_manifest.display().to_string();
        let counts_str = paths.docs_counts_dir.display().to_string();
        let base_env = [
            ("GOODFETCH_TEST_TOOLS", tools_str.as_str()),
            ("GOODFETCH_DOCS_SAMPLES_COUNTS_DIR", counts_str.as_str()),
            ("GOODFETCH_DOCS_SAMPLES_RUN_ID", paths.docs_run_id),
        ];

        let (mut fresh_crates, resumed_plans) =
            self.plan_doctests_l2(step_name, suite, nextest_profile, doctest_crates, l1_state);
        let ctx = DoctestL2Context {
            step_name,
            suite,
            nextest_profile,
            base_env: &base_env,
        };
        for plan in resumed_plans {
            if self.interrupted() || state.halt_kind.is_halted() {
                break;
            }
            if !self.run_resumed_doctest_crate(ctx, &plan, state, l1_state)? {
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
            if Step::is_t2_suite_name(step_name)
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
}
