//! Chunked Rust nextest execution, binary-filter attachment, artifact
//! inspection, L1/L2 recording, and isolated nextest failure retries.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::super::dag::{FatalGateError, HaltKind, RecordStatus, StepAction, StepExecutionRequest};
use super::super::journal::JournalRunner;
use super::super::nextest_plan;
use super::super::steps::Step;
use super::super::subblock_exec::{
    ENV_RESUME_FILTER_FILE, IsolatedRetryPlan, materialize_filter_invocations,
    stage_single_runner_evidence_with_status, subblock_suite_for,
};
use super::ProcessStepExecutor;
use super::args::{ChunkedPaths, build_rust_chunk_env};
use super::evidence::ratchet_to_record_status;
use super::process::{resolve_existing_xml, try_reserve_retry_budget};
use super::suite::{
    ChunkedSuiteState, L2SubblockKeys, RanNextestChunk, RustChunkFlags, SuiteL1State,
};
use crate::output;

#[derive(Clone, Copy)]
struct RustChunkIdentity<'a> {
    label: &'a str,
    ev_dir: &'a str,
    log: &'a Path,
}

#[derive(Clone, Copy)]
struct RustChunkErrors {
    compile_error: bool,
    manifest_missing: bool,
}

impl ProcessStepExecutor {
    #[expect(
        clippy::too_many_arguments,
        reason = "internal suite chunk runner receiving resolved step context, L1/L2 state, and shared evidence dirs"
    )]
    pub(super) fn run_rust_chunks(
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
            self.record_interrupted_rust_chunk(
                step_name,
                &chunk_crates,
                journal_xml.as_deref(),
                chunk_status,
                refs_file.as_deref(),
            );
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
        if !self.check_rust_chunk_worktree_clean(step_name, &chunk_label, chunk_status, state) {
            return Ok(());
        }
        self.finish_rust_chunk_with_optional_retry(
            step_name,
            suite_name,
            junit_rel,
            RustChunkIdentity {
                label: &chunk_label,
                ev_dir: &chunk_ev_dir,
                log: &chunk_log,
            },
            &chunk_crates,
            chunk_status,
            RustChunkErrors {
                compile_error: chunk_compile_error,
                manifest_missing: chunk_manifest_missing,
            },
            journal_xml.as_deref(),
            refs_file,
            RustChunkFlags {
                chunked_rust,
                capture_insta_refs,
            },
            extra_env,
            paths,
            state,
            l1_state,
        )
    }
    fn record_interrupted_rust_chunk(
        &self,
        step_name: &str,
        chunk_crates: &[String],
        journal_xml: Option<&Path>,
        chunk_status: i32,
        refs_file: Option<&Path>,
    ) {
        if let Some(xml_path) = journal_xml {
            self.record_nextest_chunk_journal_attempt(
                step_name,
                chunk_crates,
                xml_path,
                chunk_status,
                true,
                refs_file,
            );
        }
    }
    fn check_rust_chunk_worktree_clean(
        &self,
        step_name: &str,
        chunk_label: &str,
        chunk_status: i32,
        state: &mut ChunkedSuiteState,
    ) -> bool {
        if self.check_worktree_clean(&format!("{step_name} {chunk_label}")) {
            return true;
        }
        if chunk_status != 0 && state.raw_overall == 0 {
            state.raw_overall = chunk_status;
        }
        if state.overall == 0 {
            state.overall = if chunk_status == 0 { 1 } else { chunk_status };
        }
        state.halt_kind = HaltKind::DirtyWorktree;
        state.breaker_reason = self.is_dirty_halted();
        false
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
        chunk: RustChunkIdentity<'_>,
        chunk_crates: &[String],
        chunk_status: i32,
        errors: RustChunkErrors,
        journal_xml: Option<&Path>,
        refs_file: Option<PathBuf>,
        flags: RustChunkFlags,
        extra_env: &[(&str, &str)],
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let RustChunkIdentity {
            label: chunk_label,
            ev_dir: chunk_ev_dir,
            log: chunk_log,
        } = chunk;
        let RustChunkErrors {
            compile_error: chunk_compile_error,
            manifest_missing: chunk_manifest_missing,
        } = errors;
        let RustChunkFlags {
            chunked_rust,
            capture_insta_refs,
        } = flags;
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
        if Step::is_t2_suite_name(step_name)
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
    pub(super) fn maybe_retry_resumed_nextest_crate(
        &self,
        step_name: &str,
        suite_name: &str,
        junit_rel: &str,
        krate: &str,
        plan: &super::super::subblock_exec::L2ResumePlan,
        (chunked_rust, capture_insta_refs): (bool, bool),
        extra_env: &[(&str, &str)],
        log_path: &Path,
        prev_raw_overall: i32,
        current: (i32, bool),
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<(i32, bool)>, FatalGateError> {
        if !Step::is_t2_suite_name(step_name) || current.0 == 0 || current.1 || self.interrupted() {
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
            L2SubblockKeys {
                spec: &retry_plan.spec,
                jkey: &retry_plan.jkey,
                content_key: &retry_plan.content_key,
            },
            &retry_invocations,
            RustChunkFlags {
                chunked_rust,
                capture_insta_refs,
            },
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
        spec: &super::super::subblock_key::SubblockSpec,
        jkey: &super::super::journal::JournalKey,
        content_key: &super::super::subblock_key::ContentKey,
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
        siblings: &[super::super::subblock_exec::SiblingCrateEvidence],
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
    pub(super) fn record_chunk_outcome(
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
        if Step::is_t2_suite_name(step_name) && !chunk_compile_error && !chunk_manifest_missing {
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
}
