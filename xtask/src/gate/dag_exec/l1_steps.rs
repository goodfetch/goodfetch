//! Level 1 sub-block accelerated execution for `quick`, `smoke-journeys`, and
//! `stress` gate steps.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use super::super::dag::{
    FailureClass, FatalGateError, HaltKind, RawExecutionResult, RecordStatus, StepAction,
    StepExecutionRequest,
};
use super::super::steps::Form;
use super::super::subblock_exec::{
    ReusedTimestamps, SideDestinations, SubblockSession, is_unowned_sentinel, subblock_suite_for,
};
use super::super::subblock_key::{StressTier, SubblockKind};
use super::ProcessStepExecutor;
use super::args::{
    QuickNonRustRecordScope, append_prebuilt_nextest_env, build_quick_partial_args,
    build_stress_select_args, quick_non_rust_record_scope, resolve_stress_saved_dir,
    standard_step_args,
};
use super::process::{interrupted_result, resolve_existing_xml};
use crate::runners::Runner;

#[derive(Default)]
struct QuickPartition {
    step_evidence_dirs: Vec<String>,
    reused_ts: ReusedTimestamps,
    missing_members: Vec<String>,
    missing_rust: Vec<String>,
    missing_vitest: Vec<String>,
    missing_pytest: Vec<String>,
    reused_any: bool,
}
#[derive(Default)]
struct SmokePartition {
    step_evidence_dirs: Vec<String>,
    reused_ts: ReusedTimestamps,
    missing_selection: BTreeMap<Runner, (Vec<String>, BTreeSet<String>)>,
    reused_any: bool,
}
#[derive(Default)]
struct StressPartition {
    reused_ts: ReusedTimestamps,
    missing_groups: BTreeMap<(Runner, String), Vec<(u32, String)>>,
    reused_any: bool,
}

impl ProcessStepExecutor {
    fn partition_quick_subblocks(
        &self,
        planned_members: &[String],
        suite: super::super::subblock_key::SubblockSuite,
    ) -> Result<Option<QuickPartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let mut part = QuickPartition::default();
        let sides = SideDestinations::default();
        for member in planned_members {
            if member == "-" {
                continue;
            }
            if is_unowned_sentinel(member) {
                part.missing_members.push(member.clone());
                continue;
            }
            let kind = if self.is_rust_crate(member) {
                SubblockKind::Nextest {
                    krate: member.clone(),
                    binary: None,
                }
            } else if member.starts_with("pytest:")
                || self.root.join(member).join("pyproject.toml").is_file()
                || Path::new(member)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
            {
                let package = (!self.root.join(member).is_file()).then(|| member.clone());
                SubblockKind::Pytest { package }
            } else if self.root.join(member).is_file() {
                SubblockKind::Vitest { package: None }
            } else {
                SubblockKind::Vitest {
                    package: Some(member.clone()),
                }
            };
            let spec = session.spec_for("quick", kind.clone(), suite, Some("quick"));
            let slug = format!("reused-{}", member.replace(['/', ':'], "_"));
            let ev_rel = self.next_evidence_dir_rel("quick", Some(&slug));
            let ev_abs = self.root.join(&ev_rel);
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    part.step_evidence_dirs.push(ev_rel);
                    part.reused_ts.record_member(member.clone(), mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("quick", &mat.entry);
                }
                Ok(None) => {
                    part.missing_members.push(member.clone());
                    match kind {
                        SubblockKind::Nextest { krate, .. } => part.missing_rust.push(krate),
                        SubblockKind::Vitest { package: Some(p) } => part.missing_vitest.push(p),
                        SubblockKind::Pytest { package: Some(p) } => part.missing_pytest.push(p),
                        _ => {}
                    }
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for quick/{member}: {err:#}"
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }
    fn record_quick_journal_attempts(
        &self,
        suite: super::super::subblock_key::SubblockSuite,
        part: &QuickPartition,
        args: &[String],
        ev_dir: &str,
        raw_status: i32,
        interrupted: bool,
    ) {
        let Ok(guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_ref() else {
            return;
        };
        let now = SubblockSession::current_unix_secs();
        let ev_abs = self.root.join(ev_dir);
        if !part.missing_rust.is_empty()
            && let Some(xml_path) = resolve_existing_xml(
                &ev_abs.join("nextest.xml"),
                Some(&self.root.join("target/nextest/quick/junit.xml")),
            )
        {
            let _ = session.record_nextest_chunk_journal(
                "quick",
                suite,
                "quick",
                &part.missing_rust,
                &xml_path,
                raw_status,
                interrupted,
                None,
                None,
                now,
            );
        }
        let docs_dir = self.root.join("target/docs-samples-counts");
        for (runner, pkgs) in [
            (Runner::Vitest, &part.missing_vitest),
            (Runner::Pytest, &part.missing_pytest),
        ] {
            let record_pkgs = match quick_non_rust_record_scope(pkgs, args, &part.missing_members) {
                QuickNonRustRecordScope::Skip => continue,
                QuickNonRustRecordScope::SplitAll => None,
                QuickNonRustRecordScope::Scoped(scoped) => Some(scoped),
            };
            if let Some(xml_path) = resolve_existing_xml(
                &ev_abs.join(format!("{}.xml", runner.name())),
                Some(
                    &self
                        .root
                        .join(format!("target/junit/{}.xml", runner.name())),
                ),
            ) {
                let _ = session.record_non_rust_journal(
                    "quick",
                    suite,
                    "quick",
                    runner,
                    record_pkgs,
                    None,
                    &xml_path,
                    raw_status,
                    interrupted,
                    &docs_dir,
                    now,
                );
            }
        }
    }
    pub(super) fn execute_quick_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let planned_members: &[String] = if request.action == StepAction::Part {
            &request.members
        } else {
            &request.all_plan_members
        };
        if planned_members.is_empty() {
            return self.execute_standard_step(request);
        }
        self.clear_evidence("quick");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("quick", self.form, self.layer_enum());
        let Some(mut part) = self.partition_quick_subblocks(planned_members, suite)? else {
            return self.execute_standard_step(request);
        };
        if part.missing_members.is_empty() && part.reused_any {
            return self.finalize_standard_step_with_evidence(
                request,
                "quick",
                None,
                &part.step_evidence_dirs,
                &part.reused_ts,
                None,
                0,
                0,
                started_epoch,
                true,
            );
        }

        let ev_dir = self.allocate_evidence_dir("quick", None);
        part.step_evidence_dirs.push(ev_dir.clone());
        let args = if part.reused_any {
            build_quick_partial_args(&part.missing_members)
        } else {
            standard_step_args(request, &self.records)
        };
        let extra_env = [
            ("GOODFETCH_EVIDENCE_DIR", ev_dir.as_str()),
            ("GOODFETCH_EVIDENCE_STEP", "quick"),
        ];
        let (raw_status, elapsed) = self.run_timed("quick", None, &args, &extra_env, None)?;
        let interrupted = self.interrupted();
        self.record_quick_journal_attempts(suite, &part, &args, &ev_dir, raw_status, interrupted);
        if interrupted {
            return Ok(interrupted_result(raw_status, elapsed, None, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "quick",
            Some(&ev_dir),
            &part.step_evidence_dirs,
            &part.reused_ts,
            None,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
        {
            self.record_quick_l1_subblocks(suite, &part, &args, &ev_dir);
        }
        Ok(result)
    }
    fn record_quick_l1_subblocks(
        &self,
        suite: super::super::subblock_key::SubblockSuite,
        part: &QuickPartition,
        args: &[String],
        ev_dir: &str,
    ) {
        let Ok(mut guard) = self.subblock.lock() else {
            return;
        };
        let Some(session) = guard.as_mut() else {
            return;
        };
        if !part.missing_rust.is_empty() {
            session.refresh_rust_inputs();
            let empty_binaries = BTreeMap::new();
            let _ = session.record_passing_nextest_chunk(
                "quick",
                suite,
                "quick",
                &part.missing_rust,
                &empty_binaries,
                &self.root.join(ev_dir),
                None,
                None,
                SubblockSession::current_unix_secs(),
            );
        }
        let docs_dir = self.root.join("target/docs-samples-counts");
        for (runner, pkgs) in [
            (Runner::Vitest, &part.missing_vitest),
            (Runner::Pytest, &part.missing_pytest),
        ] {
            let record_pkgs = match quick_non_rust_record_scope(pkgs, args, &part.missing_members) {
                QuickNonRustRecordScope::Skip => continue,
                QuickNonRustRecordScope::SplitAll => None,
                QuickNonRustRecordScope::Scoped(scoped) => Some(scoped),
            };
            let _ = session.record_passing_non_rust(
                "quick",
                suite,
                "quick",
                runner,
                record_pkgs,
                None,
                &self.root.join(ev_dir),
                &docs_dir,
                SubblockSession::current_unix_secs(),
            );
        }
    }
    fn partition_smoke_subblocks(
        &self,
        selection_text: &str,
        suite: super::super::subblock_key::SubblockSuite,
    ) -> Result<Option<SmokePartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let grouped = session.parse_smoke_selection(selection_text);
        if grouped.is_empty() {
            return Ok(None);
        }
        let mut part = SmokePartition::default();
        let sides = SideDestinations::default();
        for (runner, (lines, owners)) in grouped {
            let spec = session.spec_for(
                "smoke-journeys",
                SubblockKind::Smoke {
                    runner,
                    selection_lines: lines.clone(),
                    owning_members: owners.clone(),
                },
                suite,
                Some("ci"),
            );
            let slug = format!("reused-smoke-{}", runner.name());
            let ev_rel = self.next_evidence_dir_rel("smoke-journeys", Some(&slug));
            let ev_abs = self.root.join(&ev_rel);
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    let _ = std::fs::write(
                        ev_abs.join("selection.tsv"),
                        format!("{}\n", lines.join("\n")),
                    );
                    part.step_evidence_dirs.push(ev_rel);
                    part.reused_ts.record_step(mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("smoke-journeys", &mat.entry);
                }
                Ok(None) => {
                    part.missing_selection.insert(runner, (lines, owners));
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for smoke:{}: {err:#}",
                            runner.name()
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }
    fn select_smoke_journeys(&self) -> Option<String> {
        let mut select_args = vec![
            "journeys".to_owned(),
            "select".to_owned(),
            "--smoke".to_owned(),
        ];
        if self.form == Form::T2
            && let Some(smoke_ev) = self.t2_smoke_evidence.lock().ok().and_then(|g| g.clone())
        {
            select_args.push("--t2-evidence".to_owned());
            select_args.push(smoke_ev);
        }
        let sel_out = self.build_xtask_command(&select_args).output().ok()?;
        let selection_text = String::from_utf8_lossy(&sel_out.stdout).into_owned();
        (sel_out.status.success() && !selection_text.trim().is_empty()).then_some(selection_text)
    }
    pub(super) fn execute_smoke_journeys_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let Some(selection_text) = self.select_smoke_journeys() else {
            return self.execute_standard_step(request);
        };

        self.clear_evidence("smoke-journeys");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("smoke-journeys", self.form, self.layer_enum());
        let Some(mut part) = self.partition_smoke_subblocks(&selection_text, suite)? else {
            return self.execute_standard_step(request);
        };
        if part.missing_selection.is_empty() && part.reused_any {
            return self.finalize_standard_step_with_evidence(
                request,
                "smoke-journeys",
                None,
                &part.step_evidence_dirs,
                &part.reused_ts,
                None,
                0,
                0,
                started_epoch,
                true,
            );
        }

        let ev_dir = self.allocate_evidence_dir("smoke-journeys", None);
        part.step_evidence_dirs.push(ev_dir.clone());
        let mut extra_env_owned: Vec<(String, String)> = vec![
            ("GOODFETCH_EVIDENCE_DIR".to_owned(), ev_dir.clone()),
            (
                "GOODFETCH_EVIDENCE_STEP".to_owned(),
                "smoke-journeys".to_owned(),
            ),
            (
                "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
                "1".to_owned(),
            ),
        ];
        if self.form == Form::T2 {
            extra_env_owned.push(("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned()));
        }
        let args = if part.reused_any {
            let missing_lines: Vec<String> = part
                .missing_selection
                .values()
                .flat_map(|(lines, _)| lines.iter().cloned())
                .collect();
            let sel_path = self.root.join(&ev_dir).join("selection.tsv");
            let _ = std::fs::write(&sel_path, format!("{}\n", missing_lines.join("\n")));
            extra_env_owned.push((
                "GOODFETCH_TEST_SELECTION".to_owned(),
                sel_path.display().to_string(),
            ));
            extra_env_owned.push(("GOODFETCH_JOURNEYS_PARALLEL".to_owned(), "1".to_owned()));
            vec!["test".to_owned(), "pre-merge".to_owned()]
        } else {
            if self.form == Form::T2
                && let Some(smoke_ev) = self.t2_smoke_evidence.lock().ok().and_then(|g| g.clone())
            {
                extra_env_owned.push(("GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(), smoke_ev));
            }
            standard_step_args(request, &self.records)
        };
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let log_path = self.root.join("target/t2-logs/smoke-journeys.log");
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let (raw_status, elapsed) =
            self.run_timed("smoke-journeys", None, &args, &extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "smoke-journeys",
            Some(&ev_dir),
            &part.step_evidence_dirs,
            &part.reused_ts,
            log_opt,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
        {
            self.record_smoke_l1_subblocks(suite, &ev_dir, &part.missing_selection);
        }
        Ok(result)
    }
    fn record_smoke_l1_subblocks(
        &self,
        suite: super::super::subblock_key::SubblockSuite,
        ev_dir: &str,
        missing_selection: &BTreeMap<Runner, (Vec<String>, BTreeSet<String>)>,
    ) {
        if let Ok(mut guard) = self.subblock.lock()
            && let Some(session) = guard.as_mut()
        {
            if missing_selection.contains_key(&Runner::Nextest) {
                session.refresh_rust_inputs();
            }
            let _ = session.record_passing_smoke(
                suite,
                &self.root.join(ev_dir),
                missing_selection,
                SubblockSession::current_unix_secs(),
            );
        }
    }
    fn select_stress_tests(
        &self,
        request: &StepExecutionRequest,
        tier: StressTier,
    ) -> Option<String> {
        let base_out = Command::new("git")
            .args(["merge-base", "origin/main", "HEAD"])
            .current_dir(&self.root)
            .output()
            .ok()?;
        let base = String::from_utf8_lossy(&base_out.stdout).trim().to_owned();
        if !base_out.status.success() || base.is_empty() {
            return None;
        }
        let saved_dir =
            resolve_stress_saved_dir(&self.root, std::env::var_os("CARGO_TARGET_DIR").as_deref());
        let select_args = build_stress_select_args(&base, tier, &saved_dir, request, &self.records);
        let mut select_cmd = self.build_xtask_command(&select_args);
        select_cmd.env("GOODFETCH_TEST_SUITE", "pre-merge");
        let tools_manifest = self.root.join("target/test-tools.json");
        if tools_manifest.is_file() {
            select_cmd.env("GOODFETCH_TEST_TOOLS", &tools_manifest);
        }
        let sel_out = select_cmd.output().ok()?;
        let text = String::from_utf8_lossy(&sel_out.stdout).into_owned();
        (sel_out.status.success() && !text.trim().is_empty()).then_some(text)
    }
    fn partition_stress_subblocks(
        &self,
        selection_text: &str,
        suite: super::super::subblock_key::SubblockSuite,
        tier: StressTier,
    ) -> Result<Option<StressPartition>, FatalGateError> {
        let now = SubblockSession::current_unix_secs();
        let guard = self.subblock.lock().map_err(|_| FatalGateError {
            exit_code: 1,
            message: "sub-block session lock poisoned".to_owned(),
        })?;
        let Some(session) = guard.as_ref() else {
            return Ok(None);
        };
        let groups = session.parse_stress_selection(selection_text);
        if groups.is_empty() {
            return Ok(None);
        }
        let mut part = StressPartition::default();
        let sides = SideDestinations::default();
        for ((runner, member), selected_tests) in groups {
            let spec = session.spec_for(
                "stress",
                SubblockKind::Stress {
                    tier,
                    runner,
                    member: member.clone(),
                    selected_tests: selected_tests.clone(),
                },
                suite,
                Some("ci"),
            );
            let slug = format!(
                "reused-stress-{}-{}",
                runner.name(),
                member.replace(['/', ':'], "_")
            );
            let ev_abs = self
                .root
                .join(self.next_evidence_dir_rel("stress", Some(&slug)));
            match session.lookup_and_materialize(&spec, &ev_abs, &sides, now) {
                Ok(Some(mat)) => {
                    part.reused_ts.record_member(member.clone(), mat.entry.at);
                    part.reused_any = true;
                    self.emit_l1_reuse("stress", &mat.entry);
                }
                Ok(None) => {
                    part.missing_groups.insert((runner, member), selected_tests);
                }
                Err(err) => {
                    return Err(FatalGateError {
                        exit_code: 1,
                        message: format!(
                            "Level 1 sub-block lookup failed for stress:{}:{}:{member}: {err:#}",
                            tier.as_str(),
                            runner.name()
                        ),
                    });
                }
            }
        }
        Ok(Some(part))
    }
    fn build_stress_run_args(
        &self,
        request: &StepExecutionRequest,
        part: &StressPartition,
    ) -> Vec<String> {
        if !part.reused_any {
            return standard_step_args(request, &self.records);
        }
        let earned_rel = request
            .earned_file
            .clone()
            .unwrap_or_else(|| format!("{}.earned", request.planned_head));
        let earned = format!("{}/{earned_rel}", self.records);
        let since = if request.action == StepAction::Part {
            request.previous.clone()
        } else {
            String::new()
        };
        let mut a = vec![
            "stress".to_owned(),
            String::new(),
            since,
            if request.action == StepAction::Part {
                earned
            } else {
                String::new()
            },
            String::new(),
        ];
        let missing_members: BTreeSet<String> =
            part.missing_groups.keys().map(|(_, m)| m.clone()).collect();
        a.extend(missing_members);
        a
    }
    pub(super) fn execute_stress_with_l1(
        &self,
        request: &StepExecutionRequest,
    ) -> Result<RawExecutionResult, FatalGateError> {
        let tier = if self
            .stress_tier
            .as_deref()
            .is_some_and(|v| v.eq_ignore_ascii_case("t3"))
        {
            StressTier::T3
        } else {
            StressTier::T2
        };
        let Some(selection_text) = self.select_stress_tests(request, tier) else {
            return self.execute_standard_step(request);
        };
        self.clear_evidence("stress");
        let started_epoch = jiff::Timestamp::now().as_second();
        let suite = subblock_suite_for("stress", self.form, self.layer_enum());
        let Some(part) = self.partition_stress_subblocks(&selection_text, suite, tier)? else {
            return self.execute_standard_step(request);
        };

        if part.missing_groups.is_empty() && part.reused_any {
            let target = self.root.join("target");
            let _ = std::fs::create_dir_all(&target);
            let _ = std::fs::write(target.join("stress-selection.tsv"), &selection_text);
            return Ok(RawExecutionResult {
                raw_exit_status: 0,
                effective_status: 0,
                record_status: RecordStatus::Pass,
                elapsed_secs: 0,
                failure_class: FailureClass::None,
                log_path: None,
                junit_path: None,
                halt_kind: HaltKind::None,
                breaker_reason: None,
                record_evidence: part.reused_ts.to_record_args(),
                ran_test_step: true,
                interrupted: false,
            });
        }

        let args = self.build_stress_run_args(request, &part);
        let mut extra_env_owned: Vec<(String, String)> = Vec::new();
        append_prebuilt_nextest_env(
            &self.root.join("target/t2-metadata"),
            self.head_oid.as_deref(),
            Some("ci"),
            &mut extra_env_owned,
        );
        let extra_env: Vec<(&str, &str)> = extra_env_owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let log_path = self.root.join("target/t2-logs/stress.log");
        let log_opt = self.fail_fast.then_some(log_path.as_path());
        let (raw_status, elapsed) = self.run_timed("stress", None, &args, &extra_env, log_opt)?;
        if self.interrupted() {
            return Ok(interrupted_result(raw_status, elapsed, log_opt, true));
        }
        let result = self.finalize_standard_step_with_evidence(
            request,
            "stress",
            None,
            &[],
            &part.reused_ts,
            log_opt,
            raw_status,
            elapsed,
            started_epoch,
            true,
        )?;
        if result.record_status == RecordStatus::Pass
            && raw_status == 0
            && !result.halt_kind.is_halted()
            && let Ok(mut guard) = self.subblock.lock()
            && let Some(session) = guard.as_mut()
        {
            if part
                .missing_groups
                .keys()
                .any(|(r, _)| *r == Runner::Nextest)
            {
                session.refresh_rust_inputs();
            }
            let _ = session.record_passing_stress_groups(
                suite,
                tier,
                &part.missing_groups,
                &self.root.join("target/junit"),
                SubblockSession::current_unix_secs(),
            );
        }
        Ok(result)
    }
}
