//! Level 2 per-test nextest resume planning, filter batch execution,
//! completed-crate materialization, and journal evidence merging for `dag_exec`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::super::dag::{FatalGateError, HaltKind};
use super::super::journal::{AttemptSideFragments, JournalRunner};
use super::super::steps::Step;
use super::super::subblock_exec::{
    L2Plan, SubblockSession, materialize_filter_invocations, subblock_suite_for,
};
use super::super::subblock_key::SubblockKind;
use super::ProcessStepExecutor;
use super::args::{ChunkedPaths, append_prebuilt_nextest_env, build_rust_chunk_env};
use super::process::resolve_existing_xml;
use super::suite::{
    ChunkedSuiteState, L2SubblockKeys, RanNextestChunk, RustChunkFlags, SuiteL1State,
};
use crate::output;
use crate::runners::Runner;

#[derive(Clone, Copy)]
struct NextestBatchAttempt<'a> {
    xml_path: &'a Path,
    batch_status: i32,
    interrupted: bool,
    attempt_refs: Option<&'a Path>,
    test_records_dir: &'a Path,
}

#[derive(Clone, Copy)]
struct L2ResumedFinalize<'a> {
    step_name: &'a str,
    krate: &'a str,
    krate_slug: &'a str,
    log_path: &'a Path,
    capture_insta_refs: bool,
    last_status: i32,
    any_compile_error: bool,
}

impl ProcessStepExecutor {
    pub(super) fn record_nextest_chunk_journal_attempt(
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
        let nextest_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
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
    pub(super) fn plan_l2_nextest_crates(
        &self,
        step_name: &str,
        rust_crates: &[String],
        partial_crate_binaries: &BTreeMap<String, Vec<String>>,
        paths: &ChunkedPaths<'_>,
    ) -> Option<Vec<(String, L2Plan)>> {
        let suite = subblock_suite_for(step_name, self.form, self.layer_enum());
        let nextest_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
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
    pub(super) fn run_l2_resumed_nextest_crates(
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
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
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
    pub(super) fn run_l2_nextest_batches(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        keys: L2SubblockKeys<'_>,
        invocations: &[Vec<(String, String)>],
        flags: RustChunkFlags,
        extra_env: &[(&str, &str)],
        log_path: &Path,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        let RustChunkFlags {
            chunked_rust,
            capture_insta_refs,
        } = flags;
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
                    keys,
                    NextestBatchAttempt {
                        xml_path,
                        batch_status,
                        interrupted,
                        attempt_refs: attempt_refs.as_deref(),
                        test_records_dir: &test_records_dir,
                    },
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
    fn record_l2_nextest_batch_attempt(
        &self,
        step_name: &str,
        keys: L2SubblockKeys<'_>,
        attempt: NextestBatchAttempt<'_>,
    ) {
        let L2SubblockKeys {
            spec,
            jkey,
            content_key,
        } = keys;
        let NextestBatchAttempt {
            xml_path,
            batch_status,
            interrupted,
            attempt_refs,
            test_records_dir,
        } = attempt;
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
        plan: &super::super::subblock_exec::L2ResumePlan,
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
            L2SubblockKeys {
                spec: &plan.spec,
                jkey: &plan.jkey,
                content_key: &plan.content_key,
            },
            &invocations,
            RustChunkFlags {
                chunked_rust,
                capture_insta_refs,
            },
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
        self.finalize_l2_resumed_nextest_crate(
            plan,
            L2ResumedFinalize {
                step_name,
                krate,
                krate_slug: &krate_slug,
                log_path: &log_path,
                capture_insta_refs,
                last_status,
                any_compile_error,
            },
            paths,
            state,
            l1_state,
        )
    }
    fn finalize_l2_resumed_nextest_crate(
        &self,
        plan: &super::super::subblock_exec::L2ResumePlan,
        info: L2ResumedFinalize<'_>,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let L2ResumedFinalize {
            step_name,
            krate,
            krate_slug,
            log_path,
            capture_insta_refs,
            last_status,
            any_compile_error,
        } = info;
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
            log_path,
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
    pub(super) fn merge_nextest_l2_evidence(
        &self,
        step_name: &str,
        krate: &str,
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
        merged_slug: &str,
        merged_ev_rel: &str,
        refs_out: Option<&Path>,
        paths: &ChunkedPaths<'_>,
    ) -> Result<Option<super::super::journal::MergeJunitReport>, FatalGateError> {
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
}
