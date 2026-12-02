//! Hardening tests for the incremental local gate (ADR 0135; issue 1726):
//! - Signed gate records: forged, unsigned, tampered, or foreign-key lines are
//!   never reused.
//! - `xtask gate verify`: refuses missing, red, unsigned, wrong-tree, or
//!   non-ancestor reused results before merge, and prints every verified
//!   reused ancestor.
//! - `GOODFETCH_GATE_FULL` out of the host fingerprint: the run after a forced
//!   full run reuses its green results.
//! - Planted-break tests: fault injection through real Cargo dep-info
//!   (`include_str!`), root `vitest.config.ts`, and every single gate step in
//!   `Step::ALL`.
//!
//! Repository tooling: declares no Feature.
#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::affected::{commit_all, repository, value};
use crate::gate::{gated_repository, write_signed_record};
use crate::workspace::{Outcome, Workspace};

const NOW: &str = "1800000000";

fn records_dir() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let records = folder.path().join("gate-runs");
    (folder, records)
}

fn target_dir(records: &Path) -> PathBuf {
    records.with_file_name("target")
}

fn plan_raw(workspace: &Workspace, records: &Path, environment: &str, extra: &[&str]) -> Outcome {
    let target = target_dir(records);
    let rec_str = records.to_string_lossy();
    let tgt_str = target.to_string_lossy();
    let mut args = vec![
        "gate",
        "plan",
        "--records",
        &rec_str,
        "--now",
        NOW,
        "--target-dir",
        &tgt_str,
        "--environment",
        environment,
    ];
    args.extend(extra);
    workspace.xtask(&args)
}

fn record_step(workspace: &Workspace, records: &Path, head: &str, step: &str, status: &str) {
    let out = workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--now",
        NOW,
        "--step",
        step,
        "--status",
        status,
    ]);
    assert_eq!(out.code, 0, "record {step}={status}: {}", out.stderr);
}

fn parse_plan_actions(out: &Outcome) -> (String, String, BTreeMap<String, String>) {
    let mut previous = String::new();
    let mut head = String::new();
    let mut actions = BTreeMap::new();
    for line in out.stdout.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        if k == "previous" {
            v.clone_into(&mut previous);
        } else if k == "head" {
            v.clone_into(&mut head);
        } else if let Some(step) = k.strip_suffix(".action") {
            actions.insert(step.to_owned(), v.to_owned());
        }
    }
    (previous, head, actions)
}

fn record_all_planned(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    actions: &BTreeMap<String, String>,
    failing: &[&str],
) {
    for (step, action) in actions {
        if action == "run" || action == "part" {
            let status = if failing.contains(&step.as_str()) {
                "fail"
            } else {
                "pass"
            };
            record_step(workspace, records, head, step, status);
        }
    }
}

fn verify(workspace: &Workspace, records: &Path, head: &str, form: &str) -> Outcome {
    workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--form",
        form,
    ])
}

/// AC1: A record line not signed by the host's gate key (forged/unsigned or
/// tampered) is never reused.
#[test]
fn forged_or_unsigned_record_is_not_reused() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    let first = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let tree = workspace
        .git(&["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_owned();
    std::fs::create_dir_all(&records).unwrap();
    std::fs::write(
        records.join(format!("{first}.tsv")),
        format!("base\tb\nhost\th\nperf\tpass\t{first}\t{tree}\t{NOW}\tmerge\n"),
    )
    .unwrap();
    workspace.write("docs/forged.md", b"# Changed\n");
    commit_all(&workspace, "Change docs");

    let out = plan_raw(&workspace, &records, "CI=", &[]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let (previous, _, _) = parse_plan_actions(&out);
    assert_eq!(previous, "none");
    assert!(
        out.stderr.contains("not signed by this host's gate key"),
        "{}",
        out.stderr
    );
}

/// AC4: `GOODFETCH_GATE_FULL` is kept out of the host fingerprint, so the
/// incremental run after a forced full run reuses its green results.
#[test]
fn run_after_forced_full_run_reuses_its_results() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let full = plan_raw(
        &workspace,
        &records,
        "CI=\nGOODFETCH_GATE_FULL=1",
        &["--full"],
    );
    assert_eq!(full.code, 0, "{}", full.stderr);
    let (_, first_head, first_actions) = parse_plan_actions(&full);
    record_all_planned(&workspace, &records, &first_head, &first_actions, &[]);

    workspace.write("docs/after-full.md", b"# Doc only\n");
    commit_all(&workspace, "Doc change after full run");

    let next = plan_raw(&workspace, &records, "CI=", &[]);
    assert_eq!(next.code, 0, "{}", next.stderr);
    let (previous, _, actions) = parse_plan_actions(&next);
    assert_eq!(previous, first_head);
    assert_eq!(actions.get("perf").map(String::as_str), Some("reuse"));
    assert_eq!(actions.get("tlc").map(String::as_str), Some("reuse"));
}

/// AC2: `xtask gate verify` accepts a complete signed verdict (printing reused
/// ancestor origins) and refuses red, missing, or foreign/non-ancestor results.
#[test]
fn gate_verify_accepts_signed_verdict_and_refuses_red_missing_or_foreign() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    let first_out = plan_raw(&workspace, &records, "CI=", &[]);
    let (_, first, first_actions) = parse_plan_actions(&first_out);
    record_all_planned(&workspace, &records, &first, &first_actions, &[]);

    // 1. Complete signed green run verifies with no reused origins.
    let ok_first = verify(&workspace, &records, &first, "all");
    assert_eq!(ok_first.code, 0, "{}", ok_first.stderr);
    assert!(ok_first.stdout.trim().is_empty(), "{}", ok_first.stdout);

    // 2. Descendant reusing green results verifies and prints reused origin.
    workspace.write("docs/reused.md", b"# Reused\n");
    commit_all(&workspace, "Doc change");
    let second_out = plan_raw(&workspace, &records, "CI=", &[]);
    let (_, second, second_actions) = parse_plan_actions(&second_out);
    record_all_planned(&workspace, &records, &second, &second_actions, &[]);
    let ok_second = verify(&workspace, &records, &second, "all");
    assert_eq!(ok_second.code, 0, "{}", ok_second.stderr);
    assert!(
        ok_second.stdout.contains(&format!("origin\t{first}")),
        "{}",
        ok_second.stdout
    );

    // 3. Red unit is refused.
    record_step(&workspace, &records, &second, "lint", "fail");
    let red = verify(&workspace, &records, &second, "all");
    assert_ne!(red.code, 0);
    assert!(red.stderr.contains("lint is red on"), "{}", red.stderr);

    // 4. Missing unit is refused.
    workspace.write("docs/missing.md", b"# Missing\n");
    commit_all(&workspace, "Missing step commit");
    let third_out = plan_raw(&workspace, &records, "CI=", &[]);
    let (_, third, _) = parse_plan_actions(&third_out);
    let missing = verify(&workspace, &records, &third, "all");
    assert_ne!(missing.code, 0);
    assert!(
        missing.stderr.contains("has no result"),
        "{}",
        missing.stderr
    );

    // 5. Foreign (non-ancestor) origin is refused even if validly signed.
    workspace.git(&["switch", "--quiet", "--create", "aside", &first]);
    workspace.write("docs/aside.md", b"# Aside\n");
    commit_all(&workspace, "Side branch commit");
    let aside = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let aside_tree = workspace
        .git(&["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_owned();
    workspace.git(&["switch", "--quiet", "change"]);
    write_signed_record(
        &workspace,
        &records,
        &aside,
        &[
            "base\tb",
            "host\th",
            &format!("perf\tpass\t{aside}\t{aside_tree}\t{NOW}\tmerge"),
        ],
    );
    write_signed_record(
        &workspace,
        &records,
        &third,
        &[
            "base\tb",
            "host\th",
            &format!("perf\tpass\t{aside}\t{aside_tree}\t{NOW}\tmerge"),
        ],
    );
    let foreign = verify(&workspace, &records, &third, "all");
    assert_ne!(foreign.code, 0);
    assert!(
        foreign
            .stderr
            .contains(&format!("{aside} is not an ancestor of {third}")),
        "{}",
        foreign.stderr
    );
}

fn cargo_test(workspace: &Workspace, records: &Path, args: &[&str]) -> std::process::Output {
    workspace
        .command("cargo")
        .args(["test", "--offline", "--quiet"])
        .args(args)
        .env("CARGO_TARGET_DIR", target_dir(records))
        .output()
        .unwrap()
}

/// AC5 (real dep-info fault injection): a break planted in a file one crate
/// holds that another crate reads via `include_str!` is caught by Cargo's real
/// dep-info, forces a rerun of the reading crate, and turns `cargo test` red.
#[test]
fn planted_break_through_cross_crate_include_reruns_and_fails() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    workspace.write("crates/goodfetch-engine/limits.txt", b"3\n");
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Harness.\npub const LIMIT: &str = include_str!(\"../../goodfetch-engine/limits.txt\");\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn limit_is_three() {\n        assert_eq!(super::LIMIT.trim(), \"3\");\n    }\n}\n",
    );
    let built = cargo_test(&workspace, &records, &["--workspace"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    commit_all(&workspace, "Check engine limit via include_str!");
    let first = plan_raw(&workspace, &records, "CI=", &[]);
    let (_, first_head, first_actions) = parse_plan_actions(&first);
    record_all_planned(&workspace, &records, &first_head, &first_actions, &[]);

    workspace.write("crates/goodfetch-engine/limits.txt", b"4\n");
    commit_all(&workspace, "Plant break in engine limit");

    let second = plan_raw(&workspace, &records, "CI=", &[]);
    assert_eq!(second.code, 0, "{}", second.stderr);
    let (_, _, actions) = parse_plan_actions(&second);
    assert_eq!(actions.get("pre-merge").map(String::as_str), Some("part"));
    assert!(
        value(&second, "pre-merge.members")
            .split(' ')
            .any(|m| m == "goodfetch-conformance"),
        "{}",
        second.stdout
    );
    let rerun = cargo_test(&workspace, &records, &["-p", "goodfetch-conformance"]);
    assert!(!rerun.status.success(), "planted break must turn red");
}

/// AC5 (root Vitest config fault injection): a break planted in a package that
/// only the root `vitest.config.ts` loads forces every TypeScript package to
/// rerun.
#[test]
fn planted_break_in_root_vitest_config_package_reruns_every_package() {
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write(
        "vitest.config.ts",
        b"import { setup } from '@goodfetch/foxhound';\nexport default { test: { setupFiles: [setup] } };\n",
    );
    commit_all(&workspace, "Load Foxhound SDK in root Vitest config");
    let first = plan_raw(&workspace, &records, "CI=", &[]);
    let (_, first_head, first_actions) = parse_plan_actions(&first);
    record_all_planned(&workspace, &records, &first_head, &first_actions, &[]);

    workspace.write(
        "sdks/typescript/foxhound/src/setup.ts",
        b"throw new Error('planted');\n",
    );
    commit_all(&workspace, "Plant break in root Vitest setup");

    let second = plan_raw(&workspace, &records, "CI=", &[]);
    assert_eq!(second.code, 0, "{}", second.stderr);
    let members_line = value(&second, "pre-merge.members");
    let rerun: BTreeSet<&str> = members_line.split(' ').collect();
    for pkg in ["sdks/typescript/foxhound", "sdks/typescript/collie-client"] {
        assert!(rerun.contains(pkg), "{pkg} not in {rerun:?}");
    }
}

/// Which file break triggers a rerun of each gate step, and which gate form
/// runs that step.
fn planted_break_for_step(step: &str) -> (&'static str, &'static str, &'static [u8]) {
    match step {
        "dco"
        | "commit-messages"
        | "floor-guard"
        | "commit-leaks"
        | "audit"
        | "notices"
        | "lint"
        | "feature-combinations"
        | "semver-checks"
        | "deslop-please"
        | "fuzz-check"
        | "proofs"
        | "journeys-tasks"
        | "features-tests" => ("all", "docs/planted-break.md", b"# Planted break\n"),
        "cross-compile" | "perf" | "counts" | "linux" | "msrv" | "simulation" | "windows"
        | "pre-merge" | "stress" => (
            "all",
            "crates/goodfetch-engine/src/lib.rs",
            b"//! Planted break in engine.\n",
        ),
        "miri" => ("all", "ci/miri.toml", b"# planted miri change\n"),
        "loom" => ("all", "ci/loom.toml", b"# planted loom change\n"),
        "visual" => ("all", "ci/visual/image.toml", b"# planted visual change\n"),
        "tlc" => (
            "all",
            "test-support/models/tools.toml",
            b"# planted tlc tools change\n",
        ),
        "kennel" => ("all", "kennel/src/lib.rs", b"//! Planted kennel break.\n"),
        "quick" | "counts-fast" | "codegen-tests" => (
            "quick",
            "crates/goodfetch-engine/src/lib.rs",
            b"//! Planted quick/counts-fast/codegen break.\n",
        ),
        "t2-suite" | "smoke-journeys" => (
            "t2",
            "crates/goodfetch-engine/src/lib.rs",
            b"//! Planted t2-suite/smoke-journeys break.\n",
        ),
        other => panic!("missing planted-break case for gate step `{other}`"),
    }
}

type StepGroups<'a> = BTreeMap<(&'a str, &'a str), (Vec<String>, &'a [u8])>;

/// AC5 (exhaustive): every gate step in `xtask gate steps` (across `all`,
/// `quick`, and `t2`) reruns when a break is planted in what it covers, turns
/// red, and causes `xtask gate verify` to refuse the merge.
#[test]
fn every_gate_step_turns_red_on_a_planted_break() {
    let probe = Workspace::from_fixture("empty");
    let mut all_steps = BTreeSet::new();
    for form in ["all", "quick", "t2"] {
        let out = probe.xtask(&["gate", "steps", "--form", form]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        for step in value(&out, "steps").split(' ') {
            all_steps.insert(step.to_owned());
        }
    }
    assert!(
        all_steps.len() >= 31,
        "expected every gate step, got {all_steps:?}"
    );

    // Group steps by (form, planted_file) so we verify all 29 steps rapidly
    // without creating 29 full git repos.
    let mut groups: StepGroups<'_> = BTreeMap::new();
    for step in &all_steps {
        let (form, file, bytes) = planted_break_for_step(step);
        groups
            .entry((form, file))
            .or_insert_with(|| (Vec::new(), bytes))
            .0
            .push(step.clone());
    }

    for ((form, file), (steps, bytes)) in groups {
        let workspace = repository();
        let (_folder, records) = records_dir();
        let first_out = plan_raw(&workspace, &records, "CI=", &["--form", form]);
        assert_eq!(first_out.code, 0, "{}", first_out.stderr);
        let (_, first, first_actions) = parse_plan_actions(&first_out);
        record_all_planned(&workspace, &records, &first, &first_actions, &[]);

        workspace.write(file, bytes);
        commit_all(&workspace, &format!("Plant break in {file}"));

        let second_out = plan_raw(&workspace, &records, "CI=", &["--form", form]);
        assert_eq!(second_out.code, 0, "{}", second_out.stderr);
        let (_, second, second_actions) = parse_plan_actions(&second_out);
        for step in &steps {
            let act = second_actions.get(step).map_or("missing", String::as_str);
            assert!(
                act == "run" || act == "part",
                "planted break in {file} must rerun step `{step}` in form `{form}`, got action `{act}`"
            );
        }
        // Record every non-target step green and each non-lint target step red
        // one by one, proving `gate verify` refuses every single red gate step.
        // `lint` is verified via real planted-break fixtures per lint check
        // class in `every_lint_check_class_turns_red_on_a_real_planted_break`
        // rather than synthetic `"fail"` injection (`L1b`, spec #4334, #4336).
        record_all_planned(&workspace, &records, &second, &second_actions, &[]);
        for step in &steps {
            if step == "lint" {
                continue;
            }
            record_step(&workspace, &records, &second, step, "fail");
            let verdict = verify(&workspace, &records, &second, form);
            assert_ne!(
                verdict.code, 0,
                "verdict must refuse red step `{step}` in form `{form}`"
            );
            assert!(
                verdict.stderr.contains(&format!("{step} is red on")),
                "expected `{step} is red on` in stderr, got: {}",
                verdict.stderr
            );
            record_step(&workspace, &records, &second, step, "pass");
        }
    }
}

/// Prepares stand-in external tool shims in an external temp dir plus real
/// tracked `ci/` scripts inside `workspace` so the real `xtask lint` runner can
/// execute every check class rapidly and deterministically while keeping the
/// git tree clean across `gate plan` -> `xtask lint` -> `gate record` ->
/// `gate verify`.
fn prepare_lint_fixture_workspace(workspace: &Workspace, bin_dir: &Path) {
    use crate::workspace::write_executable;
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::create_dir_all(bin_dir).unwrap();
    workspace.write("kennel/.gitkeep", b"");

    // Seed valid published policy files and a fuzz crate manifest so the real
    // `ci/repository-files.sh` and `ci/fuzz-check.sh` pass until a case plants
    // a real break.
    workspace.write("LICENSE-MIT", b"The Goodfetch contributors\n");
    workspace.write("LICENSE-APACHE", b"The Goodfetch contributors\n");
    workspace.write("TRADEMARKS.md", b"# Trademarks\n");
    workspace.write(
        "SECURITY.md",
        b"## Reporting a vulnerability\n\
          private vulnerability reporting\n\
          ## Acknowledgement\n\
          three business days\n\
          ## Coordinated disclosure\n\
          90 days\n\
          ## What counts as a vulnerability\n\
          trust boundary\n\
          memory unsafety\n\
          limit that never fires\n",
    );
    workspace.write(
        "fuzz/Cargo.toml",
        b"[package]\nname = \"fixture-fuzz\"\n[package.metadata]\ncargo-fuzz = true\n",
    );
    workspace.write("fuzz/Cargo.lock", b"# clean\n");

    // Stand-in `cargo`: checks `crates/` for `BAD_FMT_BREAK` on `fmt`,
    // `fuzz/Cargo.lock` or `Cargo.lock` on `metadata`, and `crates/` for
    // `CLIPPY_BREAK` on `clippy`.
    write_executable(
        &bin_dir.join("cargo"),
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         case ${1:-} in\n\
           fmt)\n\
             if grep -Rqs 'BAD_FMT_BREAK' crates/ 2>/dev/null; then\n\
               echo 'Diff in crates/: unformatted Rust source (BAD_FMT_BREAK)' >&2\n\
               exit 1\n\
             fi\n\
             exit 0\n\
             ;;\n\
           metadata)\n\
             if [[ $* == *'--manifest-path fuzz/Cargo.toml'* ]]; then\n\
               if grep -qs 'FUZZ_LOCK_DRIFT' fuzz/Cargo.lock 2>/dev/null; then\n\
                 echo 'error: fuzz/Cargo.lock is out of date (FUZZ_LOCK_DRIFT)' >&2\n\
                 exit 101\n\
               fi\n\
               exit 0\n\
             fi\n\
             if grep -qs 'BROKEN_LOCK' Cargo.lock 2>/dev/null; then\n\
               echo 'error: Cargo.lock is out of date (BROKEN_LOCK)' >&2\n\
               exit 101\n\
             fi\n\
             exit 0\n\
             ;;\n\
           clippy)\n\
             if grep -Rqs 'CLIPPY_BREAK' crates/ 2>/dev/null; then\n\
               echo 'error: clippy lint violation (CLIPPY_BREAK)' >&2\n\
               exit 101\n\
             fi\n\
             exit 0\n\
             ;;\n\
           *) exit 0 ;;\n\
         esac\n",
    );

    // Stand-in `pnpm` and `uv` that fail only when a matching break marker is planted.
    write_executable(
        &bin_dir.join("pnpm"),
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         if [[ $* == *oxlint* ]] && grep -Rqs 'EXTERNAL_TOOL_BREAK' docs/ 2>/dev/null; then\n\
           echo 'oxlint: planted external tool defect (EXTERNAL_TOOL_BREAK)' >&2\n\
           exit 1\n\
         fi\n\
         exit 0\n",
    );
    write_executable(&bin_dir.join("uv"), "#!/usr/bin/env bash\nexit 0\n");

    // Copy real owned policy and fuzz-lock scripts into the fixture workspace.
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for rel in ["ci/repository-files.sh", "ci/fuzz-check.sh"] {
        let dst = workspace.path().join(rel);
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(repo_root.join(rel), &dst).unwrap();
        std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Minimal boundary shims for unrelated external-tool wrapper scripts.
    write_executable(
        &workspace.path().join("ci/tool.sh"),
        "#!/usr/bin/env bash\nexit 0\n",
    );
    for script in [
        "ci/copies.sh",
        "ci/tool-versions.sh",
        "ci/ignored-sources.sh",
        "ci/clippy-excluded.sh",
    ] {
        write_executable(
            &workspace.path().join(script),
            "#!/usr/bin/env bash\nexit 0\n",
        );
    }
}

/// Stand-in `xtask` wrapper in `bin_dir` that dispatches real
/// `xtask expect-invariant` while short-circuiting unrelated workspace-wide
/// static checks on minimal fixture repos so every lint check class runs
/// cleanly in milliseconds.
fn write_xtask_lint_delegate(bin_dir: &Path) -> PathBuf {
    let delegate = bin_dir.join("xtask-delegate");
    let real_xtask = env!("CARGO_BIN_EXE_xtask");
    crate::workspace::write_executable(
        &delegate,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             if [[ ${{1:-}} == expect-invariant ]]; then\n\
               exec '{real_xtask}' expect-invariant\n\
             fi\n\
             exit 0\n"
        ),
    );
    delegate
}

struct LintBreakCase {
    class_name: &'static str,
    profile: &'static str,
    planted_file: &'static str,
    planted_bytes: &'static [u8],
    expected_failed_check: &'static str,
    expected_log_needle: &'static str,
    expected_passing_sibling: &'static str,
    expected_skipped_dependents: &'static [&'static str],
}

fn assert_lint_results(case: &LintBreakCase, steps_dir: &Path) {
    let results = std::fs::read_to_string(steps_dir.join("results")).unwrap();
    assert!(
        results.contains(&format!("failed\t{}\t", case.expected_failed_check)),
        "class `{}`: expected `{}` to fail in results:\n{results}",
        case.class_name,
        case.expected_failed_check
    );
    assert!(
        results.contains(&format!("passed\t{}\t", case.expected_passing_sibling)),
        "class `{}`: expected sibling `{}` to still pass in results:\n{results}",
        case.class_name,
        case.expected_passing_sibling
    );
    let skipped: BTreeMap<&str, &str> = results
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let status = parts.next()?;
            let name = parts.next()?;
            let reason = parts.next()?;
            (status == "skipped").then_some((name, reason))
        })
        .collect();
    let expected_skipped: BTreeSet<&str> =
        case.expected_skipped_dependents.iter().copied().collect();
    let actual_skipped: BTreeSet<&str> = skipped.keys().copied().collect();
    assert_eq!(
        actual_skipped, expected_skipped,
        "class `{}`: skipped checks must match only dependents of `{}`:\n{results}",
        case.class_name, case.expected_failed_check
    );
    let expected_reason = format!("{} did not pass", case.expected_failed_check);
    for (dep, reason) in &skipped {
        assert_eq!(
            *reason, expected_reason,
            "class `{}`: unexpected skip reason for `{dep}`:\n{results}",
            case.class_name
        );
    }

    let log_path = steps_dir.join(format!("{}.log", case.expected_failed_check));
    let log_text = std::fs::read_to_string(&log_path).unwrap_or_else(|e| {
        panic!(
            "class `{}`: missing failure log {}: {e}",
            case.class_name,
            log_path.display()
        )
    });
    assert!(
        log_text.contains(case.expected_log_needle),
        "class `{}`: expected `{}` in failure log:\n{log_text}",
        case.class_name,
        case.expected_log_needle
    );
}

fn assert_lint_break_case(case: &LintBreakCase) {
    let workspace = repository();
    let (_folder, records) = records_dir();
    let aux_dir = tempfile::tempdir().unwrap();
    let bin = aux_dir.path().join("bin");
    let steps_dir = aux_dir.path().join("steps");
    prepare_lint_fixture_workspace(&workspace, &bin);
    let xtask_delegate = write_xtask_lint_delegate(&bin);
    commit_all(&workspace, "Add lint fixture scripts");

    let first_out = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(first_out.code, 0, "{}", first_out.stderr);
    let (_, first_head, first_actions) = parse_plan_actions(&first_out);
    record_all_planned(&workspace, &records, &first_head, &first_actions, &[]);

    workspace.write(case.planted_file, case.planted_bytes);
    commit_all(&workspace, &format!("Plant {} break", case.class_name));

    let second_out = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(second_out.code, 0, "{}", second_out.stderr);
    let (_, second_head, second_actions) = parse_plan_actions(&second_out);
    assert_eq!(
        second_actions.get("lint").map(String::as_str),
        Some("run"),
        "class `{}`: gate plan must rerun `lint`",
        case.class_name
    );

    let current_path = std::env::var("PATH").unwrap_or_default();
    let lint_output = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "lint",
            "--profile",
            case.profile,
            "--jobs",
            "4",
            "--steps-dir",
            &steps_dir.to_string_lossy(),
            "--xtask-bin",
            &xtask_delegate.to_string_lossy(),
        ])
        .env("PATH", format!("{}:{current_path}", bin.display()))
        .current_dir(workspace.path())
        .output()
        .unwrap();

    let lint_stdout = String::from_utf8_lossy(&lint_output.stdout);
    let lint_stderr = String::from_utf8_lossy(&lint_output.stderr);
    assert!(
        !lint_output.status.success(),
        "class `{}`: real `xtask lint` must fail on planted break\nstdout:\n{lint_stdout}\nstderr:\n{lint_stderr}",
        case.class_name
    );

    assert_lint_results(case, &steps_dir);

    record_all_planned(&workspace, &records, &second_head, &second_actions, &[]);
    let actual_lint_status = if lint_output.status.success() {
        "pass"
    } else {
        "fail"
    };
    record_step(
        &workspace,
        &records,
        &second_head,
        "lint",
        actual_lint_status,
    );

    let verdict = verify(&workspace, &records, &second_head, "all");
    assert_ne!(
        verdict.code, 0,
        "class `{}`: `xtask gate verify` must refuse merge on real lint failure",
        case.class_name
    );
    assert!(
        verdict.stderr.contains("lint is red on"),
        "class `{}`: expected `lint is red on` in stderr, got: {}",
        case.class_name,
        verdict.stderr
    );
}

/// `L1b` (spec #4334, #4336): replaces synthetic `"fail"` injection for `lint`
/// with real planted-break fixtures covering every lint check class in
/// `xtask lint`'s declarative table.
#[test]
fn every_lint_check_class_turns_red_on_a_real_planted_break() {
    let cases = [
        LintBreakCase {
            class_name: "formatting",
            profile: "fmt",
            planted_file: "crates/goodfetch-engine/src/lib.rs",
            planted_bytes: b"pub fn bad() { /* BAD_FMT_BREAK */ }\n",
            expected_failed_check: "cargo-fmt",
            expected_log_needle: "BAD_FMT_BREAK",
            expected_passing_sibling: "oxfmt",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "document-policy",
            profile: "documents",
            planted_file: "TRADEMARKS.md",
            planted_bytes: b"",
            expected_failed_check: "repository-files",
            expected_log_needle: "TRADEMARKS.md",
            expected_passing_sibling: "typos",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "drift-manifest",
            profile: "drift",
            planted_file: "fuzz/Cargo.lock",
            planted_bytes: b"FUZZ_LOCK_DRIFT\n",
            expected_failed_check: "fuzz-lock",
            expected_log_needle: "FUZZ_LOCK_DRIFT",
            expected_passing_sibling: "uv-lock",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "read-only-static-xtask",
            profile: "all",
            planted_file: "crates/goodfetch-engine/src/lib.rs",
            planted_bytes: b"pub fn boom(v: Option<u32>) -> u32 { v.expect(\"missing prefix\") }\n",
            expected_failed_check: "xtask-expect-invariant",
            expected_log_needle: "invariant:",
            expected_passing_sibling: "cargo-fmt",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "external-tool-script",
            profile: "all",
            planted_file: "docs/ext-break.md",
            planted_bytes: b"EXTERNAL_TOOL_BREAK\n",
            expected_failed_check: "oxlint",
            expected_log_needle: "EXTERNAL_TOOL_BREAK",
            expected_passing_sibling: "ruff",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "cargo-target-exclusive",
            profile: "all",
            planted_file: "crates/goodfetch-engine/src/lib.rs",
            planted_bytes: b"pub fn warn() { /* CLIPPY_BREAK */ }\n",
            expected_failed_check: "clippy",
            expected_log_needle: "CLIPPY_BREAK",
            expected_passing_sibling: "oxlint",
            expected_skipped_dependents: &[],
        },
        LintBreakCase {
            class_name: "prerequisite-skip-propagation",
            profile: "all",
            planted_file: "Cargo.lock",
            planted_bytes: b"# BROKEN_LOCK\n",
            expected_failed_check: "cargo-lock",
            expected_log_needle: "BROKEN_LOCK",
            expected_passing_sibling: "oxlint",
            expected_skipped_dependents: &[
                "clippy",
                "clippy-excluded",
                "xtask-quarantine",
                "xtask-chromium-surfaces",
            ],
        },
    ];

    for case in &cases {
        assert_lint_break_case(case);
    }
}

/// `smoke-journeys` is covered by `pre-merge` only when EVERY workspace member
/// holds a green `pre-merge:<m>` unit — `pre-merge:xtask` alone must never
/// satisfy `xtask gate verify --form t2` (`F7`, spec `#4187`).
#[test]
fn verify_t2_rejects_missing_smoke_journeys_when_only_xtask_pre_merge_is_green() {
    let (workspace, _folder, records) = gated_repository(&[]);
    let out = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let (_, head, actions) = parse_plan_actions(&out);
    for (step, act) in &actions {
        if (act == "run" || act == "part") && step != "smoke-journeys" && step != "pre-merge" {
            record_step(&workspace, &records, &head, step, "pass");
        }
    }
    // Also record a green `pre-merge:xtask` unit via an `all` plan/record? Even
    // simpler: write a signed record that has `pre-merge:xtask` green while
    // `smoke-journeys` is absent and other members' `pre-merge:<m>` are missing.
    let tree = workspace.git(&["rev-parse", "--verify", &format!("{head}^{{tree}}")]);
    let tree = tree.trim();
    let active_file = records.join(format!("{head}.active"));
    let record_file = if let Ok(tag) = std::fs::read_to_string(&active_file) {
        records.join(format!("{head}--{}.tsv", tag.trim()))
    } else {
        records.join(format!("{head}.tsv"))
    };
    let existing = std::fs::read_to_string(&record_file).unwrap();
    let _ = std::fs::remove_file(&active_file);
    let _ = std::fs::remove_file(&record_file);
    let mut raw_lines: Vec<String> = existing
        .lines()
        .filter_map(|line| line.rsplit_once('\t').map(|(body, _)| body.to_owned()))
        .collect();
    raw_lines.push(format!(
        "pre-merge:xtask\tpass\t{head}\t{tree}\t{NOW}\tmerge"
    ));
    let line_refs: Vec<&str> = raw_lines.iter().map(String::as_str).collect();
    write_signed_record(&workspace, &records, &head, &line_refs);

    let verdict = verify(&workspace, &records, &head, "t2");
    assert_ne!(
        verdict.code, 0,
        "verify --form t2 must refuse missing smoke-journeys when only pre-merge:xtask is green:\nstdout:{}\nstderr:{}",
        verdict.stdout, verdict.stderr
    );
    assert!(
        verdict.stderr.contains("smoke-journeys has no result"),
        "expected missing smoke-journeys problem, got:\n{}",
        verdict.stderr
    );
}
