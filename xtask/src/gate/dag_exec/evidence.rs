//! Evidence directory allocation, manifest and inventory validation, T2 ratchet
//! and circuit-breaker evaluation, and JUnit evidence cleanup for `dag_exec`.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;

use super::super::dag::{FatalGateError, RecordStatus};
use super::super::steps::{Form, Step};
use super::super::verdict::{RATCHET_WAIVED_EXIT_CODE, RatchetOutcome};
use super::ProcessStepExecutor;
use super::args::append_prebuilt_nextest_env;
use super::process::sorted_xml_files;
use super::suite::{ChunkedSuiteState, SuiteFaults};
use crate::output;

impl ProcessStepExecutor {
    pub(super) fn step_requires_evidence(step: &str) -> bool {
        Step::from_name(step).is_some_and(Step::requires_evidence)
    }
    pub(super) fn allocate_evidence_dir(&self, step: &str, chunk: Option<&str>) -> String {
        let rel = self.next_evidence_dir_rel(step, chunk);
        let _ = std::fs::create_dir_all(self.root.join(&rel));
        rel
    }
    pub(super) fn next_evidence_dir_rel(&self, step: &str, chunk: Option<&str>) -> String {
        let seq = self.evidence_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let slug = match chunk {
            Some(c) if !c.is_empty() => format!("{step}-{c}"),
            _ => step.to_owned(),
        };
        format!("target/gate-evidence/{seq:03}-{slug}")
    }
    pub(super) fn require_evidence_manifest(&self, step: &str, ev_dir: &str) -> bool {
        let ok = self
            .build_just_command(
                &["_gate-validate-evidence".to_owned(), ev_dir.to_owned()],
                &[],
            )
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            output::error(&format!(
                "error: test-producing step {step} finished without a valid evidence manifest at {ev_dir}/manifest.json"
            ));
        }
        ok
    }
    pub(super) fn inventory_check(
        &self,
        step_name: &str,
        plan_members_raw: Option<&str>,
        step_evidence_dirs: &[String],
        docs_site_prebuilt: Option<bool>,
    ) -> bool {
        if !self.run_mode.is_planned()
            || self.planned_head == "none"
            || step_evidence_dirs.is_empty()
        {
            return true;
        }
        let mut args = vec![
            "_gate-inventory".to_owned(),
            "--step".to_owned(),
            step_name.to_owned(),
            "--summary-file".to_owned(),
            format!("target/gate-evidence/{step_name}-inventory.json"),
        ];
        if let Some(members) = plan_members_raw
            && !members.is_empty()
            && members != "-"
        {
            args.push("--members".to_owned());
            args.push(members.to_owned());
        }
        for ev_dir in step_evidence_dirs {
            if self.root.join(ev_dir).join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(ev_dir.clone());
            }
        }
        let mut extra_env: Vec<(String, String)> = Vec::new();
        if Step::is_t2_suite_name(step_name) {
            self.t2_flags.append_t2_env(None, &mut extra_env);
        }
        if matches!(
            Step::from_name(step_name),
            Some(Step::T2Suite | Step::PreMerge | Step::SmokeJourneys)
        ) {
            let required_profile = match Step::from_name(step_name) {
                Some(step) if step.is_suite_step() => step.nextest_profile(),
                _ => None,
            };
            append_prebuilt_nextest_env(
                &self.root.join("target/t2-metadata"),
                self.head_oid.as_deref(),
                required_profile,
                &mut extra_env,
            );
        }
        if let Some(prebuilt) = docs_site_prebuilt {
            extra_env.push((
                "GOODFETCH_DOCS_SITE_PREBUILT".to_owned(),
                if prebuilt { "1" } else { "0" }.to_owned(),
            ));
        }
        let extra_env_refs: Vec<(&str, &str)> = extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let ok = self
            .build_just_command(&args, &extra_env_refs)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            let target = self.root.join("target");
            let _ = std::fs::create_dir_all(&target);
            if let Ok(mut file) = OpenOptions::new()
                .create(true)
                .append(true)
                .open(target.join("non-junit-failure.txt"))
            {
                let _ = writeln!(file, "inventory-fault:{step_name}");
            }
        }
        ok
    }
    pub(super) fn capture_t2_smoke_evidence(
        &self,
        record_status: RecordStatus,
        non_rust_waived: bool,
        halted: bool,
        inv_failed: bool,
        ev_dirs: &[String],
    ) {
        if let Ok(mut guard) = self.t2_smoke_evidence.lock() {
            *guard = None;
        }
        let smoke_dir = self.root.join("target/t2-smoke-evidence");
        let _ = std::fs::remove_dir_all(&smoke_dir);
        let status_str = match record_status {
            RecordStatus::Pass => "pass",
            RecordStatus::Waived => "waived",
            RecordStatus::Fail => return,
        };
        if self.form != Form::T2 || halted || inv_failed {
            return;
        }
        let target = self.root.join("target");
        if std::fs::metadata(target.join("non-junit-failure.txt")).is_ok_and(|m| m.len() > 0) {
            return;
        }
        let mut manifests = Vec::new();
        for rel_dir in ev_dirs {
            let abs_dir = self.root.join(rel_dir);
            if !abs_dir.join("manifest.json").is_file() {
                continue;
            }
            let Ok(manifest) = crate::junit::manifest::read_manifest(&abs_dir) else {
                return;
            };
            if !manifest.non_test_failures.is_empty() {
                return;
            }
            manifests.push((abs_dir, manifest));
        }
        if manifests.is_empty() {
            return;
        }
        let head = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .current_dir(&self.root)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        if head.is_empty() {
            return;
        }
        if std::fs::create_dir_all(&smoke_dir).is_err() {
            return;
        }
        let mut copied = false;
        for runner_name in ["vitest", "pytest"] {
            // Allow clean passes (0) and JUnit test-failure exits (1, e.g. an
            // unrelated `known-failures.toml` or `--observe-t2` waiver); reject
            // crashes/usage/no-test exits (`>= 2` or negative) fail-closed.
            // `evaluate_t2_smoke_evidence` verifies each smoke variant's exact
            // `<testcase>` passed in the JUnit XML.
            let found = manifests.iter().find_map(|(abs_dir, manifest)| {
                manifest.runners.iter().find_map(|r| {
                    (r.runner == runner_name
                        && matches!(r.exit_status, 0 | 1)
                        && !r.junit_paths.is_empty())
                    .then(|| abs_dir.join(&r.junit_paths[0]))
                })
            });
            if let Some(src) = found
                && src.is_file()
                && std::fs::copy(&src, smoke_dir.join(format!("{runner_name}.xml"))).is_ok()
            {
                copied = true;
            }
        }
        if !copied {
            let _ = std::fs::remove_dir_all(&smoke_dir);
            return;
        }
        let waived = record_status == RecordStatus::Waived || non_rust_waived;
        let provenance = format!(
            "{{\"head\":\"{head}\",\"step\":\"{}\",\"status\":\"{status_str}\",\"waived\":{waived},\"inventory_fault\":false}}\n",
            Step::T2_SUITE
        );
        if std::fs::write(smoke_dir.join("provenance.json"), provenance).is_ok()
            && let Ok(mut guard) = self.t2_smoke_evidence.lock()
        {
            *guard = Some("target/t2-smoke-evidence".to_owned());
        }
    }
    pub(super) fn clear_evidence(&self, step: &str) {
        let target = self.root.join("target");
        match step {
            "stress" => {
                let _ = std::fs::remove_file(target.join("stress-selection.tsv"));
                let _ = std::fs::remove_file(target.join("stress-red-commands.tsv"));
                if let Ok(entries) = std::fs::read_dir(target.join("junit")) {
                    for entry in entries.flatten() {
                        if entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with("repeat-"))
                        {
                            let _ = std::fs::remove_dir_all(entry.path());
                        }
                    }
                }
            }
            "smoke-journeys" => {
                let _ = std::fs::remove_dir_all(target.join("smoke-junit"));
                let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
            }
            Step::PRE_MERGE | Step::T2_SUITE => {
                let _ = std::fs::remove_dir_all(target.join("t2-junit"));
                let _ = std::fs::remove_dir_all(target.join("t2-smoke-evidence"));
                let _ = std::fs::remove_dir_all(target.join("t2-metadata"));
                let _ = std::fs::remove_dir_all(target.join("docs-samples-counts"));
                let _ = std::fs::remove_file(target.join("nextest/t2/junit.xml"));
                clear_non_rust_junit_dir(&target.join("junit"));
                let _ = std::fs::remove_file(target.join("non-junit-failure.txt"));
            }
            "docs-site-links" => {
                let _ = std::fs::remove_file(target.join("junit/playwright-docs-links.xml"));
            }
            "docs-site-axe" => {
                let _ = std::fs::remove_file(target.join("junit/playwright-docs-axe.xml"));
            }
            "docs-samples-changed" => {
                let _ = std::fs::remove_file(target.join("docs-samples/changed-filter.json"));
            }
            _ => {}
        }
    }
    pub(super) fn evaluate_t2_ratchet(
        &self,
        step: &str,
        status: i32,
        explicit_evidence_or_junit: Option<&Path>,
        inv_fault: bool,
    ) -> Result<RatchetOutcome, FatalGateError> {
        if self.form != Form::T2 {
            return Ok(if status == 0 {
                RatchetOutcome::Pass
            } else {
                RatchetOutcome::Fail
            });
        }
        let target = self.root.join("target");
        let mut args = vec![
            "_gate-evaluate-ratchet".to_owned(),
            "--exit-status".to_owned(),
            status.to_string(),
        ];
        if self.observe_t2 {
            args.push("--observe-t2".to_owned());
        }
        let has_non_junit =
            std::fs::metadata(target.join("non-junit-failure.txt")).is_ok_and(|m| m.len() > 0);
        if has_non_junit {
            args.push("--non-test-failure".to_owned());
        }
        if inv_fault {
            args.push("--inventory-fault".to_owned());
        }
        let has_junit = if let Some(explicit) = explicit_evidence_or_junit {
            if explicit.is_dir() && explicit.join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(explicit.display().to_string());
                true
            } else if explicit.exists() {
                args.push("--junit".to_owned());
                args.push(explicit.display().to_string());
                true
            } else {
                false
            }
        } else {
            collect_ratchet_junits(&target, step, None, &mut args)
        };
        if status == 0 && !has_junit && !inv_fault && !has_non_junit {
            return Ok(RatchetOutcome::Pass);
        }

        let code = self
            .build_just_command(&args, &[])
            .status()
            .map_err(|err| FatalGateError {
                exit_code: 1,
                message: format!("failed running `_gate-evaluate-ratchet`: {err}"),
            })?
            .code()
            .unwrap_or(1);
        if code == 0 {
            if status != 0 {
                output::error(&format!(
                    "Gate step {step}: all failures accounted for in the known-failures ratchet (no-new-red T2 pass)"
                ));
            }
            Ok(RatchetOutcome::Pass)
        } else if code == i32::from(RATCHET_WAIVED_EXIT_CODE) && self.observe_t2 {
            output::error(&format!(
                "Gate step {step}: JUnit-only unlisted failures recorded as waived under --observe-t2 (raw exit status {status})"
            ));
            Ok(RatchetOutcome::Waived)
        } else {
            Ok(RatchetOutcome::Fail)
        }
    }
    pub(super) fn check_t2_circuit_breaker(
        &self,
        step: &str,
        status: i32,
        log_file: Option<&Path>,
        explicit_junit: Option<&Path>,
        evidence_dirs: &[String],
    ) -> Option<String> {
        if !self.fail_fast {
            return None;
        }
        let target = self.root.join("target");
        let mut args = vec![
            "_gate-circuit-breaker".to_owned(),
            "--min-free-gb".to_owned(),
            self.min_free_gb.to_string(),
            "--free-disk-gb".to_owned(),
            self.free_disk_gb().to_string(),
            "--exit-status".to_owned(),
            status.to_string(),
        ];
        if let Some(lp) = log_file
            && lp.is_file()
        {
            args.push("--log".to_owned());
            args.push(lp.display().to_string());
        }
        let mut has_ev = false;
        for ev_dir in evidence_dirs {
            if self.root.join(ev_dir).join("manifest.json").is_file() {
                args.push("--evidence-dir".to_owned());
                args.push(ev_dir.clone());
                has_ev = true;
            }
        }
        if !has_ev {
            let chunk_xmls = sorted_xml_files(&target.join("t2-junit"));
            if chunk_xmls.is_empty() {
                for candidate in [
                    target.join("nextest/ci/junit.xml"),
                    target.join("nextest/t2/junit.xml"),
                ] {
                    if candidate.is_file() {
                        args.push("--junit".to_owned());
                        args.push(candidate.display().to_string());
                    }
                }
            } else {
                for xml in chunk_xmls {
                    args.push("--junit".to_owned());
                    args.push(xml.display().to_string());
                }
            }
            if let Some(explicit) = explicit_junit {
                if explicit.is_file() {
                    args.push("--junit".to_owned());
                    args.push(explicit.display().to_string());
                }
            } else {
                for xml in sorted_xml_files(&target.join("junit")) {
                    args.push("--junit".to_owned());
                    args.push(xml.display().to_string());
                }
            }
        }

        let tripped = self
            .build_just_command(&args, &[])
            .status()
            .is_ok_and(|s| !s.success());
        tripped.then(|| format!("circuit breaker tripped after {step}"))
    }
}

pub(super) fn append_non_junit_failure(target: &Path, line: &str) {
    let _ = std::fs::create_dir_all(target);
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(target.join("non-junit-failure.txt"))
    {
        let _ = writeln!(file, "{line}");
    }
}
pub(super) fn record_doctest_failure(
    target: &Path,
    doc_status: i32,
    state: &mut ChunkedSuiteState,
) {
    append_non_junit_failure(target, &format!("doctests:{doc_status}"));
    state.doctests_failed = true;
    state.suite_compile_failed = true;
    state.overall = doc_status;
    if state.raw_overall == 0 {
        state.raw_overall = doc_status;
    }
}
pub(super) fn collect_ratchet_junits(
    target: &Path,
    step: &str,
    explicit_junit: Option<&Path>,
    args: &mut Vec<String>,
) -> bool {
    let mut has_junit = false;
    if let Some(explicit) = explicit_junit {
        if explicit.exists() {
            args.push("--junit".to_owned());
            args.push(explicit.display().to_string());
            has_junit = true;
        }
    } else if step == "smoke-journeys" {
        for xml in sorted_xml_files(&target.join("smoke-junit")) {
            args.push("--junit".to_owned());
            args.push(xml.display().to_string());
            has_junit = true;
        }
    } else {
        let t2_xml = target.join("nextest/t2/junit.xml");
        if t2_xml.is_file() {
            args.push("--junit".to_owned());
            args.push(t2_xml.display().to_string());
            has_junit = true;
        }
        for xml in sorted_xml_files(&target.join("junit")) {
            args.push("--junit".to_owned());
            args.push(xml.display().to_string());
            has_junit = true;
        }
    }
    has_junit
}
pub(super) fn ratchet_to_record_status(outcome: RatchetOutcome) -> RecordStatus {
    match outcome {
        RatchetOutcome::Pass => RecordStatus::Pass,
        RatchetOutcome::Waived => RecordStatus::Waived,
        RatchetOutcome::Fail => RecordStatus::Fail,
    }
}
pub(super) fn suite_record_evidence(
    root: &Path,
    junit_rel: &str,
    record_status: RecordStatus,
    nextest_status: i32,
    faults: SuiteFaults,
    halted: bool,
    step_evidence_dirs: &[String],
) -> Vec<String> {
    let mut evidence = Vec::new();
    if record_status == RecordStatus::Pass || faults.audit_failed || faults.inventory_failed {
        return evidence;
    }
    let collect_ev = |out: &mut Vec<String>| -> bool {
        let mut has_ev = false;
        for ev_dir in step_evidence_dirs {
            if root.join(ev_dir).join("manifest.json").is_file() {
                out.push("--evidence-dir".to_owned());
                out.push(ev_dir.clone());
                has_ev = true;
            }
        }
        has_ev
    };
    let junit_path = root.join(junit_rel);
    if record_status == RecordStatus::Waived {
        if !collect_ev(&mut evidence) && junit_path.is_file() {
            evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
        }
    } else if halted && nextest_status != 0 {
        if !collect_ev(&mut evidence) && junit_path.is_file() {
            evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
        }
        if !evidence.is_empty() {
            evidence.push("--halted".to_owned());
        }
    } else if nextest_status == 100 && !collect_ev(&mut evidence) && junit_path.is_file() {
        evidence.extend(["--junit".to_owned(), junit_rel.to_owned()]);
    }
    evidence
}
pub(super) fn chunked_record_evidence(
    root: &Path,
    t2_junit_dir: &Path,
    record_status: RecordStatus,
    suite_nextest_status: i32,
    faults: SuiteFaults,
    halted: bool,
    step_evidence_dirs: &[String],
) -> Vec<String> {
    let mut evidence = Vec::new();
    if record_status == RecordStatus::Pass
        || faults.audit_failed
        || faults.compile_failed
        || faults.inventory_failed
    {
        return evidence;
    }
    let eligible = record_status == RecordStatus::Waived || halted || suite_nextest_status == 100;
    if !eligible {
        return evidence;
    }
    let mut has_ev = false;
    for ev_dir in step_evidence_dirs {
        if root.join(ev_dir).join("manifest.json").is_file() {
            evidence.push("--evidence-dir".to_owned());
            evidence.push(ev_dir.clone());
            has_ev = true;
        }
    }
    if !has_ev {
        for xml in sorted_xml_files(t2_junit_dir) {
            if let Ok(rel) = xml.strip_prefix(root) {
                evidence.push("--junit".to_owned());
                evidence.push(rel.display().to_string());
            }
        }
    }
    if record_status == RecordStatus::Fail && halted && !evidence.is_empty() {
        evidence.push("--halted".to_owned());
    }
    evidence
}
pub(super) fn stress_record_evidence(root: &Path, started_epoch: i64) -> Vec<String> {
    let mut evidence = vec![
        "--selection".to_owned(),
        "target/stress-selection.tsv".to_owned(),
        "--red-commands".to_owned(),
        "target/stress-red-commands.tsv".to_owned(),
        "--started".to_owned(),
        started_epoch.to_string(),
    ];
    if let Ok(entries) = std::fs::read_dir(root.join("target/junit")) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("repeat-"))
            })
            .collect();
        dirs.sort();
        for dir in dirs {
            if let Ok(rel) = dir.strip_prefix(root) {
                evidence.push("--junit".to_owned());
                evidence.push(format!("{}/", rel.display()));
            }
        }
    }
    evidence
}
/// Whether a JUnit XML filename under `target/junit/` belongs to a concurrent
/// sibling docs-site step (`docs-site-axe` / `docs-site-links`) and must not be
/// deleted by `t2-suite` / `pre-merge` or `run_non_rust_dag` cleanup.
fn is_preserved_sibling_junit(name: &str) -> bool {
    matches!(
        name,
        "playwright-docs-axe.xml" | "playwright-docs-links.xml"
    )
}
/// Clears stale non-Rust runner JUnit XML files under `junit_dir` while
/// preserving sibling docs-site JUnit files (`playwright-docs-axe.xml` and
/// `playwright-docs-links.xml`) that may be written concurrently.
pub(super) fn clear_non_rust_junit_dir(junit_dir: &Path) {
    for xml in sorted_xml_files(junit_dir) {
        if xml
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_preserved_sibling_junit)
        {
            continue;
        }
        let _ = std::fs::remove_file(xml);
    }
}
