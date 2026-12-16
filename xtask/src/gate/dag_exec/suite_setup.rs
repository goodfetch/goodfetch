//! Suite scope derivation, hoisted setup (`docs-samples`, nextest metadata,
//! test tools), post-chunk Rust checks, and path-gated `T2` C4 extra recipes.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

use super::super::dag::{
    FatalGateError, HaltKind, NonRustScope, RawExecutionResult, RecordStatus, StepAction,
    StepExecutionRequest,
};
use super::super::steps::{Form, Step};
use super::ProcessStepExecutor;
use super::args::ChunkedPaths;
use super::evidence::append_non_junit_failure;
use super::process::{classify_failure, interrupted_result};
use super::suite::{ChunkedSuiteState, SuiteL1State};
use crate::budgets::timings::{format_step_cgroup, resolve_cgroup_dir, sample_cgroup_snapshot};
use crate::output;

impl ProcessStepExecutor {
    pub(super) fn is_rust_crate(&self, member: &str) -> bool {
        if member.starts_with("nextest:") {
            return true;
        }
        member != "-"
            && !member.contains('/')
            && !member.starts_with(':')
            && !member.contains(':')
            && !self.root.join(member).join("package.json").is_file()
            && !self.root.join(member).join("pyproject.toml").is_file()
            && !self.root.join(member).is_file()
    }
    pub(super) fn rust_crates_for_suite(&self, request: &StepExecutionRequest) -> Vec<String> {
        let members: &[String] = if request.action == StepAction::Part {
            &request.members
        } else {
            &request.all_plan_members
        };
        members
            .iter()
            .filter(|m| self.is_rust_crate(m))
            .cloned()
            .collect()
    }
    pub(super) fn non_rust_scope_for_suite(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
    ) -> NonRustScope {
        // Under owner decision `P12` (`N7`, spec `#4342` / `#4345`), `Form::T2`
        // `Part` runs scope non-Rust execution to planned non-Rust members
        // only (passing the head's order seed without `--shuffled-all` widening
        // to untouched packages). Full `Action::Run`, `Form::All` (`T3`),
        // `Batch`, `Changed`, and `Release` keep full-workspace `--shuffled-all`.
        if !Step::is_t2_suite_name(step_name)
            || self.form != Form::T2
            || self.layer == "release"
            || request.action != StepAction::Part
        {
            return NonRustScope::ShuffledAll;
        }
        let mut vitest = Vec::new();
        let mut playwright = Vec::new();
        let mut pytest = Vec::new();
        for member in &request.members {
            if member == "-" || self.is_rust_crate(member) {
                continue;
            }
            if member.starts_with("ts:") {
                vitest.push(member.clone());
                playwright.push(member.clone());
            } else if member.starts_with("vitest:") {
                vitest.push(member.clone());
            } else if member.starts_with("playwright:") {
                playwright.push(member.clone());
            } else if member.starts_with("pytest:") {
                pytest.push(member.clone());
            } else {
                let path = self.root.join(member);
                let has_pkg = path.join("package.json").is_file();
                let has_py = path.join("pyproject.toml").is_file();
                if has_pkg || has_py {
                    if has_pkg {
                        vitest.push(member.clone());
                        playwright.push(member.clone());
                    }
                    if has_py {
                        pytest.push(member.clone());
                    }
                } else if member.ends_with(".spec.ts") {
                    playwright.push(member.clone());
                } else if Path::new(member)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
                {
                    pytest.push(member.clone());
                } else if path.is_file() {
                    vitest.push(member.clone());
                } else {
                    vitest.push(member.clone());
                    playwright.push(member.clone());
                    pytest.push(member.clone());
                }
            }
        }
        if !self.t2_flags.t2_playwright {
            playwright.clear();
        }
        if !self.t2_flags.mcp_conformance_t2 {
            vitest.retain(|m| m != "conformance/mcp" && !m.starts_with("conformance/mcp/"));
            pytest.retain(|m| m != "conformance/mcp/python" && !m.starts_with("conformance/mcp/"));
        }
        NonRustScope::Members {
            vitest,
            playwright,
            pytest,
        }
    }
    pub(super) fn maybe_run_features_audit(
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
    pub(super) fn ensure_docs_samples_extracted(
        &self,
        step_name: &str,
        target: &Path,
        start: Instant,
        started_epoch: i64,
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
            let ended_epoch = jiff::Timestamp::now().as_second();
            self.emit_line(
                None,
                &format!(
                    "Gate step {step_name}: ended at {} after {elapsed} s, exit status {extract_status}",
                    Self::utc_now()
                ),
            );
            self.append_timing(
                step_name,
                elapsed,
                extract_status,
                started_epoch,
                ended_epoch,
                "null",
            );
            return Ok(Some(RawExecutionResult {
                raw_exit_status: extract_status,
                effective_status: extract_status,
                record_status: RecordStatus::Fail,
                elapsed_secs: elapsed,
                failure_class: classify_failure(extract_status, RecordStatus::Fail, false),
                log_path: Some(extract_log),
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: Vec::new(),
                ran_test_step: true,
                interrupted: false,
            }));
        }
        Ok(None)
    }
    fn prepare_nextest_metadata(
        &self,
        step_name: &str,
        metadata_dir: &Path,
    ) -> Result<i32, FatalGateError> {
        let nextest_profile = Step::nextest_profile_for_name(step_name).unwrap_or("ci");
        let rel_dir = metadata_dir
            .strip_prefix(&self.root)
            .unwrap_or(metadata_dir)
            .display()
            .to_string();
        let prep_args = vec![
            "_test-nextest-prepare".to_owned(),
            nextest_profile.to_owned(),
            rel_dir,
        ];
        let (prep_status, _) = self.run_timed(
            &format!("{step_name}-nextest-prepare"),
            None,
            &prep_args,
            &[],
            None,
        )?;
        Ok(prep_status)
    }
    pub(super) fn hoist_chunked_setup(
        &self,
        step_name: &str,
        quarantine_file: &Path,
        metadata_dir: &Path,
    ) -> Result<i32, FatalGateError> {
        let mut tool_args = vec!["_test-tools".to_owned()];
        if let Ok(engine) = std::env::var("GOODFETCH_TEST_ENGINE")
            && !engine.is_empty()
        {
            tool_args.push("--engine".to_owned());
            tool_args.push(engine);
        }
        let (tools_status, _) = self.run_timed(
            &format!("{step_name}-test-tools"),
            None,
            &tool_args,
            &[],
            None,
        )?;
        if self.interrupted() || tools_status != 0 {
            return Ok(tools_status);
        }
        let start = Instant::now();
        let started_epoch = jiff::Timestamp::now().as_second();
        let cg_dir = self
            .timing_file
            .is_some()
            .then(resolve_cgroup_dir)
            .flatten();
        let cg_before = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
        let quarantine_label = format!("{step_name}-quarantine-exclude");
        self.emit_line(
            None,
            &format!(
                "Gate step {quarantine_label}: started at {}",
                Self::utc_now()
            ),
        );
        let output = self
            .build_just_command(&["_quarantine-exclude".to_owned()], &[])
            .output()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_quarantine-exclude`: {err}"),
            })?;
        let quarantine_status = output.status.code().unwrap_or(1);
        if quarantine_status == 0 {
            let _ = std::fs::write(quarantine_file, &output.stdout);
        } else if !output.stderr.is_empty() {
            output::error(&String::from_utf8_lossy(&output.stderr));
        }
        let elapsed = start.elapsed().as_secs();
        let ended_epoch = jiff::Timestamp::now().as_second();
        self.emit_line(
            None,
            &format!(
                "Gate step {quarantine_label}: ended at {} after {elapsed} s, exit status {quarantine_status}",
                Self::utc_now()
            ),
        );
        if self.timing_file.is_some() {
            let cg_after = cg_dir.as_deref().and_then(sample_cgroup_snapshot);
            let cg_json = format_step_cgroup(cg_before, cg_after);
            self.append_timing(
                step_name,
                elapsed,
                quarantine_status,
                started_epoch,
                ended_epoch,
                &cg_json,
            );
        }
        if self.interrupted() || quarantine_status != 0 {
            return Ok(quarantine_status);
        }
        self.prepare_nextest_metadata(step_name, metadata_dir)
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "internal post-chunk doctest and unreferenced-snapshot check runner"
    )]
    pub(super) fn run_post_chunk_rust_checks(
        &self,
        step_name: &str,
        rust_crates: &[String],
        doctest_crates: &[String],
        run_doctests: bool,
        run_unreferenced: bool,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
        l1_state: &mut SuiteL1State,
    ) -> Result<(), FatalGateError> {
        let target = self.root.join("target");
        if run_doctests
            && !state.halt_kind.is_halted()
            && state.overall == 0
            && !doctest_crates.is_empty()
            && !self.interrupted()
        {
            self.run_doctests_with_l2(step_name, doctest_crates, paths, state, l1_state)?;
        }
        if run_unreferenced
            && step_name == "pre-merge"
            && !state.halt_kind.is_halted()
            && state.overall == 0
            && !rust_crates.is_empty()
            && !self.interrupted()
        {
            let mut unref_args = vec![
                "_test-unreferenced-snapshots".to_owned(),
                paths.quarantine_file.display().to_string(),
                "target/t2-references".to_owned(),
            ];
            unref_args.extend(rust_crates.iter().cloned());
            let mut unref_env_owned = Vec::new();
            let cargo_meta = paths.t2_metadata_dir.join("cargo-metadata.json");
            if cargo_meta.is_file() {
                unref_env_owned.push((
                    "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA".to_owned(),
                    cargo_meta.display().to_string(),
                ));
            }
            let unref_env: Vec<(&str, &str)> = unref_env_owned
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let (unref_status, _) = self.run_timed(
                &format!("{step_name}-unreferenced-snapshots"),
                None,
                &unref_args,
                &unref_env,
                None,
            )?;
            if unref_status != 0 {
                append_non_junit_failure(
                    &target,
                    &format!("unreferenced-snapshots:{unref_status}"),
                );
                state.suite_compile_failed = true;
                state.overall = unref_status;
                if state.raw_overall == 0 {
                    state.raw_overall = unref_status;
                }
            }
        }
        Ok(())
    }
    pub(super) fn prepare_suite_rust_setup(
        &self,
        request: &StepExecutionRequest,
        step_name: &str,
        rust_crates: &[String],
        chunked_rust: bool,
        paths: &ChunkedPaths<'_>,
        state: &mut ChunkedSuiteState,
    ) -> Result<Option<i32>, FatalGateError> {
        let status = if chunked_rust {
            Some(self.hoist_chunked_setup(
                step_name,
                paths.quarantine_file,
                paths.t2_metadata_dir,
            )?)
        } else if Step::from_name(step_name).is_some_and(Step::is_suite_step)
            && (!rust_crates.is_empty() || request.action == StepAction::Run)
        {
            Some(self.prepare_nextest_metadata(step_name, paths.t2_metadata_dir)?)
        } else {
            None
        };
        if let Some(code) = status {
            if self.interrupted() {
                return Ok(Some(code));
            }
            if code != 0 {
                state.suite_compile_failed = true;
                state.overall = code;
                state.raw_overall = code;
                state.halt_kind = HaltKind::CircuitBreaker;
            }
        }
        Ok(None)
    }
    pub(super) fn run_t2_c4_recipes(
        &self,
        step_name: &str,
    ) -> Result<(i32, Vec<&'static str>), FatalGateError> {
        if !Step::is_t2_suite_name(step_name)
            || self.form != Form::T2
            || self.layer == "release"
            || self.interrupted()
        {
            return Ok((0, Vec::new()));
        }
        let tools_ready = self.root.join("target/test-tools.json").is_file();
        let extra_env: &[(&str, &str)] = if tools_ready {
            &[("GOODFETCH_GATE_RUNTIME_TEST_TOOLS_READY", "1")]
        } else {
            &[]
        };
        let mut c4_rc = 0;
        let mut failed_junits = Vec::new();
        for (enabled, recipe, junit_rel) in [
            (
                self.t2_flags.rust_browser_canary,
                "t2-browser-canary",
                "target/nextest/browser/junit.xml",
            ),
            (
                self.t2_flags.t2_docker_sinks,
                "t2-docker-sinks",
                "target/nextest/container/junit.xml",
            ),
        ] {
            if !enabled || self.interrupted() {
                continue;
            }
            let junit_abs = self.root.join(junit_rel);
            let _ = std::fs::remove_file(&junit_abs);
            let (rc, _elapsed) =
                self.run_timed(recipe, None, &[recipe.to_owned()], extra_env, None)?;
            if rc != 0 {
                if c4_rc == 0 {
                    c4_rc = rc;
                }
                if rc == 100 && junit_abs.is_file() {
                    failed_junits.push(junit_rel);
                } else {
                    let target = self.root.join("target");
                    let _ = std::fs::create_dir_all(&target);
                    if let Ok(mut file) = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(target.join("non-junit-failure.txt"))
                    {
                        let _ = writeln!(file, "{recipe}:{rc}");
                    }
                }
            }
        }
        Ok((c4_rc, failed_junits))
    }
    pub(super) fn run_t2_triggered_rust_extras(
        &self,
        step_name: &str,
        state: &mut ChunkedSuiteState,
    ) -> Result<(), FatalGateError> {
        if state.halt_kind.is_halted() || (state.suite_compile_failed && self.fail_fast) {
            return Ok(());
        }
        let (c4_rc, failed_junits) = self.run_t2_c4_recipes(step_name)?;
        if c4_rc != 0 {
            if state.raw_overall == 0 {
                state.raw_overall = c4_rc;
            }
            if state.overall == 0 {
                state.overall = c4_rc;
            }
        }
        state.c4_failed_junits.extend(failed_junits);
        Ok(())
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "helper forwards step/suite metadata, crate list, and L1 partition state"
    )]
    pub(super) fn initial_suite_rust_partition(
        &self,
        l1_active: bool,
        step_name: &str,
        subblock_suite: super::super::subblock_key::SubblockSuite,
        nextest_profile: &str,
        rust_crates: &[String],
        paths: &ChunkedPaths<'_>,
        l1_state: &mut SuiteL1State,
    ) -> Result<(Vec<String>, Vec<String>), FatalGateError> {
        if l1_active && !rust_crates.is_empty() {
            self.partition_suite_rust_subblocks(
                step_name,
                subblock_suite,
                nextest_profile,
                rust_crates,
                paths,
                l1_state,
            )
        } else {
            Ok((rust_crates.to_vec(), rust_crates.to_vec()))
        }
    }
}
