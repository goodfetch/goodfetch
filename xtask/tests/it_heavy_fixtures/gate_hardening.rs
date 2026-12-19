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

use crate::common::helpers::{commit_all, repository, value};
use crate::common::workspace::{Outcome, Workspace, node_bin};
use crate::gate::{gated_repository, write_signed_record};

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
    let mut args = vec![
        "gate".to_owned(),
        "record".to_owned(),
        "--by".to_owned(),
        "merge".to_owned(),
        "--records".to_owned(),
        records.to_string_lossy().into_owned(),
        "--head".to_owned(),
        head.to_owned(),
        "--now".to_owned(),
        NOW.to_owned(),
        "--step".to_owned(),
        step.to_owned(),
        "--status".to_owned(),
        status.to_owned(),
    ];
    if step == "docs-site-axe" && status == "pass" {
        let build_dir = records.join("synthetic-docs-site");
        std::fs::create_dir_all(&build_dir).unwrap();
        std::fs::write(
            build_dir.join("sitemap.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?><urlset><url><loc>https://goodfetch.dev/docs/</loc></url></urlset>"#,
        )
        .unwrap();
        std::fs::write(build_dir.join("index.html"), "<html><body>ok</body></html>").unwrap();
        let junit_path = records.join("synthetic-docs-axe.xml");
        std::fs::write(
            &junit_path,
            docs_axe_junit_xml_for_pages(None, None, None, &["/"], &["/"], 16),
        )
        .unwrap();
        args.push("--docs-build-dir".to_owned());
        args.push(build_dir.to_string_lossy().into_owned());
        args.push("--junit".to_owned());
        args.push(junit_path.to_string_lossy().into_owned());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = workspace.xtask(&arg_refs);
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

fn close_run(workspace: &Workspace, records: &Path, head: &str) {
    let out = workspace.xtask(&[
        "gate",
        "close",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
    ]);
    assert_eq!(out.code, 0, "close {head}: {}", out.stderr);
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
    close_run(workspace, records, head);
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
        "docs-site-build" | "docs-site-links" | "docs-site-axe" | "docs-samples-changed" => {
            ("docs", "docs/planted-break.md", b"# Planted break\n")
        }
        "lint-documents" => ("docs", "README.md", b"# Planted doc lint break\n"),
        other => panic!("missing planted-break case for gate step `{other}`"),
    }
}

type StepGroups<'a> = BTreeMap<(&'a str, &'a str), (Vec<String>, &'a [u8])>;

/// AC5 (exhaustive): every gate step in `xtask gate steps` (across `all`,
/// `quick`, `t2`, and `docs`) reruns when a break is planted in what it covers,
/// turns red, and causes `xtask gate verify` to refuse the merge.
#[test]
fn every_gate_step_turns_red_on_a_planted_break() {
    let probe = Workspace::from_fixture("empty");
    let mut all_steps = BTreeSet::new();
    for form in ["all", "quick", "t2", "docs"] {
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
    use crate::common::workspace::write_executable;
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
    crate::common::workspace::write_executable(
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
            expected_skipped_dependents: &["clippy", "clippy-excluded", "xtask-quarantine"],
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

fn seed_docs_site_fixture(workspace: &Workspace) {
    workspace.write(
        "target/docs-site/build/sitemap.xml",
        br#"<?xml version="1.0"?><urlset><url><loc>https://goodfetch.dev/docs/collie/install</loc></url></urlset>"#,
    );
    workspace.write(
        "target/docs-site/build/collie/install.html",
        b"<html><body><h1>Install</h1></body></html>",
    );
    workspace.write(
        "pnpm-workspace.yaml",
        b"catalog:\n  playwright: 1.64.1\n  \"@playwright/test\": 1.64.1\n",
    );
    workspace.write(
        "test-support/typescript/package.json",
        br#"{"dependencies":{"@axe-core/playwright":"4.14.0"}}"#,
    );
    workspace.write(
        "test-support/typescript/src/accessibility.ts",
        b"export const AXE_TAGS = ['wcag2a','wcag2aa','wcag21a','wcag21aa','wcag22aa','best-practice'];\n",
    );
    workspace.write(
        "test-support/typescript/src/playwright.ts",
        b"export { AXE_TAGS } from './accessibility.ts';\n",
    );
    workspace.write("website/tests/pages.spec.ts", b"const AXE_SHARDS = 16;\n");
    workspace.write("website/tests/site.ts", b"export const base = '/docs/';\n");
    workspace.write("playwright.config.ts", b"export default {};\n");
}

fn docs_axe_junit_xml_for_pages(
    omit: Option<(&str, usize)>,
    fail: Option<(&str, usize)>,
    skip: Option<(&str, usize)>,
    light_pages: &[&str],
    dark_pages: &[&str],
    shard_count: usize,
) -> String {
    use std::fmt::Write as _;
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><testsuites><testsuite name="website/tests/pages.spec.ts">"#,
    );
    for theme in ["light", "dark"] {
        let pages = if theme == "light" {
            light_pages
        } else {
            dark_pages
        };
        for shard in 1..=shard_count {
            if omit == Some((theme, shard)) {
                continue;
            }
            let name =
                format!("in the {theme} theme › every page of next passes axe (shard {shard}/16)");
            if fail == Some((theme, shard)) {
                let _ = write!(
                    xml,
                    r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="0.5"><failure message="axe">violation</failure></testcase>"#
                );
            } else if skip == Some((theme, shard)) {
                let _ = write!(
                    xml,
                    r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="0.0"><skipped/></testcase>"#
                );
            } else if shard == 1 && !pages.is_empty() {
                let mut out = String::new();
                for page in pages {
                    let _ = writeln!(out, "goodfetch-docs-axe-pass\t{theme}\t{page}");
                }
                let _ = write!(
                    xml,
                    r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="0.5"><system-out>{out}</system-out></testcase>"#
                );
            } else {
                let _ = write!(
                    xml,
                    r#"<testcase classname="website/tests/pages.spec.ts" name="{name}" time="0.5"/>"#
                );
            }
        }
    }
    xml.push_str("</testsuite></testsuites>");
    xml
}

fn docs_axe_junit_xml(
    omit: Option<(&str, usize)>,
    fail: Option<(&str, usize)>,
    skip: Option<(&str, usize)>,
) -> String {
    docs_axe_junit_xml_for_pages(
        omit,
        fail,
        skip,
        &["/collie/install"],
        &["/collie/install"],
        16,
    )
}

fn docs_axe_lookup(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    now: &str,
    extra: &[&str],
) -> Outcome {
    let rec = records.to_string_lossy();
    let mut args = vec![
        "gate",
        "docs-axe",
        "lookup",
        "--records",
        &rec,
        "--head",
        head,
        "--now",
        now,
    ];
    args.extend_from_slice(extra);
    workspace.xtask(&args)
}

fn verify_at(workspace: &Workspace, records: &Path, head: &str, form: &str, now: &str) -> Outcome {
    workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--form",
        form,
        "--now",
        now,
    ])
}

fn plan_t2_without_docs_axe(
    workspace: &Workspace,
    records: &Path,
) -> (String, BTreeMap<String, String>) {
    let plan_out = plan_raw(workspace, records, "CI=", &["--form", "t2"]);
    assert_eq!(plan_out.code, 0, "{}", plan_out.stderr);
    let (_, head, actions) = parse_plan_actions(&plan_out);
    for (step, act) in &actions {
        if (act == "run" || act == "part") && step != "docs-site-axe" {
            record_step(workspace, records, &head, step, "pass");
        }
    }
    (head, actions)
}

fn write_built_site(workspace: &Workspace, install_html: &[u8]) {
    workspace.write(
        "target/docs-site/build/sitemap.xml",
        br#"<?xml version="1.0"?><urlset><url><loc>https://goodfetch.dev/docs/collie/install</loc></url></urlset>"#,
    );
    workspace.write("target/docs-site/build/collie/install.html", install_html);
}

fn record_docs_axe_fresh(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    now: &str,
    content_key: &str,
    junit: &Path,
) -> Outcome {
    workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--now",
        now,
        "--step",
        "docs-site-axe",
        "--status",
        "pass",
        "--content-key",
        content_key,
        "--junit",
        &junit.to_string_lossy(),
    ])
}

fn record_docs_axe_reused(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    now: &str,
    content_key: &str,
    lookup: &Outcome,
) -> Outcome {
    workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--now",
        now,
        "--step",
        "docs-site-axe",
        "--status",
        "pass",
        "--content-key",
        content_key,
        "--reused-origin",
        &value(lookup, "origin"),
        "--reused-tree",
        &value(lookup, "tree"),
        "--reused-at",
        &value(lookup, "at"),
        "--reused-by",
        &value(lookup, "by"),
    ])
}

/// N3 (`#4340`): two commits producing an identical built docs site reuse the
/// signed content-keyed accessibility sweep pass with a content-key-derived
/// sweep seed, while mutating any built file or audit input invalidates it.
#[test]
fn docs_site_axe_content_keyed_reuse_and_invalidation_end_to_end() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Add docs site audit inputs");
    write_built_site(&workspace, b"<html><body><h1>Install</h1></body></html>");

    let (first, _) = plan_t2_without_docs_axe(&workspace, &records);
    let lookup1 = docs_axe_lookup(&workspace, &records, &first, NOW, &["--form", "t2"]);
    assert_eq!(lookup1.code, 0, "{}", lookup1.stderr);
    assert_eq!(value(&lookup1, "hit"), "false");
    let key1 = value(&lookup1, "content_key");
    let seed1 = value(&lookup1, "seed");

    let junit_path = records.join("playwright-docs-axe.xml");
    std::fs::write(&junit_path, docs_axe_junit_xml(None, None, None)).unwrap();
    let rec1 = record_docs_axe_fresh(&workspace, &records, &first, NOW, &key1, &junit_path);
    assert_eq!(rec1.code, 0, "{}", rec1.stderr);
    assert_eq!(verify_at(&workspace, &records, &first, "t2", NOW).code, 0);

    // Second commit touches docs/ (so docs-site-build & docs-site-axe rerun)
    // but produces the identical built docs site and audit inputs -> cache hit!
    workspace.write("docs/comment-only.md", b"# Comment\n");
    commit_all(&workspace, "Docs commit with identical built site");
    let (second, second_actions) = plan_t2_without_docs_axe(&workspace, &records);
    assert_eq!(
        second_actions.get("docs-site-build").map(String::as_str),
        Some("run")
    );
    assert_eq!(
        second_actions.get("docs-site-axe").map(String::as_str),
        Some("run")
    );

    let lookup2 = docs_axe_lookup(
        &workspace,
        &records,
        &second,
        "1800000100",
        &["--form", "t2"],
    );
    assert_eq!(lookup2.code, 0, "{}", lookup2.stderr);
    assert_eq!(value(&lookup2, "hit"), "true", "{}", lookup2.stdout);
    assert_eq!(value(&lookup2, "content_key"), key1);
    assert_eq!(
        value(&lookup2, "seed"),
        seed1,
        "sweep seed must derive from content key, not commit tree"
    );
    assert_eq!(value(&lookup2, "origin"), first);

    let rec2 = record_docs_axe_reused(&workspace, &records, &second, "1800000100", &key1, &lookup2);
    assert_eq!(rec2.code, 0, "{}", rec2.stderr);
    let v2 = verify_at(&workspace, &records, &second, "t2", "1800000100");
    assert_eq!(v2.code, 0, "{}", v2.stderr);
    assert!(
        v2.stdout.contains(&format!("origin\t{first}")),
        "{}",
        v2.stdout
    );

    // Mutating built HTML changes content key and misses the cache.
    write_built_site(
        &workspace,
        b"<html><body><h1>Install changed</h1></body></html>",
    );
    let lookup_changed = docs_axe_lookup(
        &workspace,
        &records,
        &second,
        "1800000200",
        &["--form", "t2"],
    );
    assert_eq!(lookup_changed.code, 0, "{}", lookup_changed.stderr);
    assert_eq!(value(&lookup_changed, "hit"), "false");
    assert_ne!(value(&lookup_changed, "content_key"), key1);
}

/// N3 (`#4340`): fail-closed recording guards refuse fewer than 32 passing
/// shards, failed/skipped shards, `--observe-t2`, `--waived`, and quarantined
/// docs-site accessibility tests.
#[test]
fn docs_site_axe_fail_closed_recording_guards() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Add docs site fixture");
    write_built_site(&workspace, b"<html><body><h1>Install</h1></body></html>");

    let (head, _) = plan_t2_without_docs_axe(&workspace, &records);
    let rec_str = records.to_string_lossy();

    for (label, xml) in [
        (
            "missing",
            docs_axe_junit_xml(Some(("dark", 16)), None, None),
        ),
        (
            "skipped",
            docs_axe_junit_xml(None, None, Some(("light", 2))),
        ),
        ("failed", docs_axe_junit_xml(None, Some(("dark", 5)), None)),
    ] {
        let path = records.join(format!("{label}.xml"));
        std::fs::write(&path, xml).unwrap();
        let refused = workspace.xtask(&[
            "gate",
            "docs-axe",
            "record",
            "--records",
            &rec_str,
            "--head",
            &head,
            "--by",
            "merge",
            "--now",
            NOW,
            "--junit",
            &path.to_string_lossy(),
        ]);
        assert_ne!(refused.code, 0, "{label} shard must be refused");
    }
    assert!(!records.join("docs-axe.tsv").exists());

    let pass_xml = records.join("pass.xml");
    std::fs::write(&pass_xml, docs_axe_junit_xml(None, None, None)).unwrap();
    for flag in ["--observe-t2", "--waived"] {
        let refused = workspace.xtask(&[
            "gate",
            "docs-axe",
            "record",
            "--records",
            &rec_str,
            "--head",
            &head,
            "--by",
            "merge",
            "--now",
            NOW,
            "--junit",
            &pass_xml.to_string_lossy(),
            flag,
        ]);
        assert_ne!(refused.code, 0, "{flag} must refuse recording");
    }

    workspace.write(
        "quarantine.toml",
        r#"[[test]]
runner = "playwright"
id = "website/tests/pages.spec.ts › in the light theme › every page of next passes axe (shard 1/16)"
issue = 999
date = 2026-12-01
"#
        .as_bytes(),
    );
    let rec_q = workspace.xtask(&[
        "gate",
        "docs-axe",
        "record",
        "--records",
        &rec_str,
        "--head",
        &head,
        "--by",
        "merge",
        "--now",
        NOW,
        "--junit",
        &pass_xml.to_string_lossy(),
    ]);
    assert_ne!(rec_q.code, 0, "quarantined axe shard must refuse recording");
}

/// N3 (`#4340`): verification rejects tampered, unsigned, foreign-signed, or
/// expired entries and forced full gates (`GOODFETCH_GATE_FULL=1`), `T3`, and
/// Release runs always bypass cached accessibility verdicts.
#[test]
fn docs_site_axe_verify_rejects_tamper_expiry_and_bypasses_full_t3_release() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Add docs site fixture");
    write_built_site(&workspace, b"<html><body><h1>Install</h1></body></html>");

    let (head, _) = plan_t2_without_docs_axe(&workspace, &records);
    let content_key = value(
        &workspace.xtask(&["gate", "docs-axe", "key"]),
        "content_key",
    );
    let pass_xml = records.join("pass.xml");
    std::fs::write(&pass_xml, docs_axe_junit_xml(None, None, None)).unwrap();
    let rec_ok = workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        &head,
        "--now",
        NOW,
        "--step",
        "docs-site-axe",
        "--status",
        "pass",
        "--content-key",
        &content_key,
        "--junit",
        &pass_xml.to_string_lossy(),
    ]);
    assert_eq!(rec_ok.code, 0, "{}", rec_ok.stderr);

    for extra in [
        &["--full"][..],
        &["--form", "all"][..],
        &["--t3-mode"][..],
        &["--layer", "release"][..],
        &["--observe-t2"][..],
    ] {
        let out = docs_axe_lookup(&workspace, &records, &head, NOW, extra);
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(value(&out, "hit"), "false", "{extra:?} must bypass cache");
    }

    let expired = verify_at(&workspace, &records, &head, "t2", "1800090000");
    assert_ne!(expired.code, 0, "expired verdict must be rejected");
    assert!(expired.stderr.contains("expired"), "{}", expired.stderr);

    let foreign_key_path = records.join("foreign.key");
    std::fs::write(
        &foreign_key_path,
        "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210\n",
    )
    .unwrap();
    let foreign = workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        &records.to_string_lossy(),
        "--key",
        &foreign_key_path.to_string_lossy(),
        "--head",
        &head,
        "--form",
        "t2",
        "--now",
        NOW,
    ]);
    assert_ne!(foreign.code, 0, "foreign-signed verdict must be rejected");

    let ledger_path = records.join("docs-axe.tsv");
    let valid_ledger = std::fs::read_to_string(&ledger_path).unwrap();
    std::fs::write(&ledger_path, valid_ledger.replace("merge", "preflight")).unwrap();
    assert_ne!(
        verify_at(&workspace, &records, &head, "t2", NOW).code,
        0,
        "tampered docs-axe.tsv must be rejected"
    );

    let unsigned = valid_ledger
        .lines()
        .map(|line| line.rsplit_once('\t').map_or(line, |(body, _)| body))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&ledger_path, format!("{unsigned}\n")).unwrap();
    assert_ne!(
        verify_at(&workspace, &records, &head, "t2", NOW).code,
        0,
        "unsigned docs-axe.tsv must be rejected"
    );
}

fn write_multi_page_site(workspace: &Workspace, pages: &[(&str, &str)], shared_css: &str) {
    use std::fmt::Write as _;
    let mut sitemap = String::from(r#"<?xml version="1.0"?><urlset>"#);
    for (sitemap_path, html) in pages {
        let _ = write!(
            sitemap,
            "<url><loc>https://goodfetch.dev/docs/{sitemap_path}</loc></url>"
        );
        let rel = if sitemap_path.is_empty() {
            "target/docs-site/build/index.html".to_owned()
        } else {
            format!("target/docs-site/build/{sitemap_path}.html")
        };
        workspace.write(&rel, html.as_bytes());
    }
    sitemap.push_str("</urlset>");
    workspace.write("target/docs-site/build/sitemap.xml", sitemap.as_bytes());
    workspace.write(
        "target/docs-site/build/assets/css/styles.css",
        shared_css.as_bytes(),
    );
    workspace.write(
        "target/docs-site/build/assets/js/main.js",
        b"console.log('hydrated');\n",
    );
}

fn record_docs_axe_incremental(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    now: &str,
    content_key: &str,
    junit: &Path,
    pages_file: &Path,
) -> Outcome {
    workspace.xtask(&[
        "gate",
        "record",
        "--by",
        "merge",
        "--records",
        &records.to_string_lossy(),
        "--head",
        head,
        "--now",
        now,
        "--step",
        "docs-site-axe",
        "--status",
        "pass",
        "--content-key",
        content_key,
        "--junit",
        &junit.to_string_lossy(),
        "--pages-file",
        &pages_file.to_string_lossy(),
    ])
}

fn page_html(title: &str) -> String {
    format!(
        r#"<html><head><link rel="stylesheet" href="/docs/assets/css/styles.css"><script src="/docs/assets/js/main.js"></script></head><body><h1>{title}</h1></body></html>"#
    )
}

fn assert_zero_miss_reuse_and_css_invalidation(
    workspace: &Workspace,
    records: &Path,
    first: &str,
    second: &str,
    four_pages: &[(&str, &str)],
) {
    workspace.write("docs/notes.md", b"# Notes\n");
    commit_all(workspace, "Docs touch with zero built page diffs");
    let (third, _) = plan_t2_without_docs_axe(workspace, records);
    let lookup3 = docs_axe_lookup(workspace, records, &third, "1800000200", &["--form", "t2"]);
    assert_eq!(lookup3.code, 0, "{}", lookup3.stderr);
    assert_eq!(value(&lookup3, "hit"), "true", "{}", lookup3.stdout);
    assert_eq!(value(&lookup3, "reused_pages"), "4");
    assert_eq!(value(&lookup3, "missing_pages"), "0");

    let rec3 = record_docs_axe_reused(
        workspace,
        records,
        &third,
        "1800000200",
        &value(&lookup3, "content_key"),
        &lookup3,
    );
    assert_eq!(rec3.code, 0, "{}", rec3.stderr);
    let v3 = verify_at(workspace, records, &third, "t2", "1800000200");
    assert_eq!(v3.code, 0, "{}", v3.stderr);
    assert!(
        v3.stdout.contains(&format!("origin\t{first}")),
        "{}",
        v3.stdout
    );
    assert!(
        v3.stdout.contains(&format!("origin\t{second}")),
        "{}",
        v3.stdout
    );

    write_multi_page_site(workspace, four_pages, "body { color: #222; }\n");
    let lookup_css = docs_axe_lookup(workspace, records, &third, "1800000300", &["--form", "t2"]);
    assert_eq!(lookup_css.code, 0, "{}", lookup_css.stderr);
    assert_eq!(value(&lookup_css, "hit"), "false");
    assert_eq!(value(&lookup_css, "reused_pages"), "0");
    assert_eq!(value(&lookup_css, "missing_pages"), "4");
}

/// N4 (`#4341`): editing or adding a subset of docs pages audits only those
/// changed/added pages in both `light` and `dark` themes while unchanged pages
/// reuse unexpired signed per-page ledger entries, zero missing pages skips
/// Playwright while `verify` still proves full sitemap coverage, and shared
/// CSS changes invalidate every affected page.
#[test]
fn docs_site_axe_per_page_incremental_sweep_and_full_sitemap_verify() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Add multi-page docs fixture");

    let root_html = page_html("Home");
    let install_v1 = page_html("Install v1");
    let crawl_html = page_html("Crawl");
    write_multi_page_site(
        &workspace,
        &[
            ("", &root_html),
            ("collie/install", &install_v1),
            ("foxhound/crawl", &crawl_html),
        ],
        "body { color: #111; }\n",
    );

    let (first, _) = plan_t2_without_docs_axe(&workspace, &records);
    let lookup1 = docs_axe_lookup(&workspace, &records, &first, NOW, &["--form", "t2"]);
    assert_eq!(value(&lookup1, "missing_pages"), "3");

    let junit1 = records.join("full-1.xml");
    let all3 = ["/", "/collie/install", "/foxhound/crawl"];
    std::fs::write(
        &junit1,
        docs_axe_junit_xml_for_pages(None, None, None, &all3, &all3, 16),
    )
    .unwrap();
    let rec1 = record_docs_axe_fresh(
        &workspace,
        &records,
        &first,
        NOW,
        &value(&lookup1, "content_key"),
        &junit1,
    );
    assert_eq!(rec1.code, 0, "{}", rec1.stderr);
    assert_eq!(verify_at(&workspace, &records, &first, "t2", NOW).code, 0);

    workspace.write("docs/install.md", b"# Install v2\n");
    commit_all(&workspace, "Edit install page and add new page");
    let install_v2 = page_html("Install v2");
    let new_html = page_html("New page");
    let four_pages = [
        ("", root_html.as_str()),
        ("collie/install", install_v2.as_str()),
        ("collie/new", new_html.as_str()),
        ("foxhound/crawl", crawl_html.as_str()),
    ];
    write_multi_page_site(&workspace, &four_pages, "body { color: #111; }\n");

    let (second, _) = plan_t2_without_docs_axe(&workspace, &records);
    let missing_file2 = records.join("missing-2.json");
    let lookup2 = docs_axe_lookup(
        &workspace,
        &records,
        &second,
        "1800000100",
        &[
            "--form",
            "t2",
            "--write-missing-pages",
            &missing_file2.to_string_lossy(),
        ],
    );
    assert_eq!(value(&lookup2, "reused_pages"), "2");
    assert_eq!(value(&lookup2, "missing_pages"), "2");
    let missing_list: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&missing_file2).unwrap()).unwrap();
    assert_eq!(missing_list, vec!["collie/install", "collie/new"]);

    let junit2 = records.join("inc-2.xml");
    let two = ["/collie/install", "/collie/new"];
    std::fs::write(
        &junit2,
        docs_axe_junit_xml_for_pages(None, None, None, &two, &two, 2),
    )
    .unwrap();
    let rec2 = record_docs_axe_incremental(
        &workspace,
        &records,
        &second,
        "1800000100",
        &value(&lookup2, "content_key"),
        &junit2,
        &missing_file2,
    );
    assert_eq!(rec2.code, 0, "{}", rec2.stderr);
    let v2 = verify_at(&workspace, &records, &second, "t2", "1800000100");
    assert_eq!(v2.code, 0, "{}", v2.stderr);
    assert!(
        v2.stdout.contains(&format!("origin\t{first}")),
        "{}",
        v2.stdout
    );

    assert_zero_miss_reuse_and_css_invalidation(&workspace, &records, &first, &second, &four_pages);
}

/// N4 (`#4341`): fail-closed checks reject a single-theme-only pass (light
/// without dark or dark without light), a missing `next` page in `docs-axe.tsv`,
/// an expired per-page entry, and a reused per-page entry in `Form::All` (`T3`).
#[test]
fn docs_site_axe_per_page_rejects_single_theme_missing_page_and_t3_reuse() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Add two-page docs fixture");
    write_multi_page_site(
        &workspace,
        &[
            ("collie/a", "<html><body><h1>A</h1></body></html>"),
            ("collie/b", "<html><body><h1>B</h1></body></html>"),
        ],
        "body{}\n",
    );

    let (head, _) = plan_t2_without_docs_axe(&workspace, &records);
    let content_key = value(
        &docs_axe_lookup(&workspace, &records, &head, NOW, &["--form", "t2"]),
        "content_key",
    );

    for (label, light, dark) in [
        ("light-only", &["/collie/a", "/collie/b"][..], &[][..]),
        ("dark-only", &[][..], &["/collie/a", "/collie/b"][..]),
        (
            "partial-dark",
            &["/collie/a", "/collie/b"][..],
            &["/collie/a"][..],
        ),
    ] {
        let xml_path = records.join(format!("{label}.xml"));
        std::fs::write(
            &xml_path,
            docs_axe_junit_xml_for_pages(None, None, None, light, dark, 16),
        )
        .unwrap();
        let rec = record_docs_axe_fresh(&workspace, &records, &head, NOW, &content_key, &xml_path);
        assert_ne!(rec.code, 0, "{label} must be rejected");
    }

    let one_page_file = records.join("one-page.json");
    std::fs::write(&one_page_file, r#"["collie/a"]"#).unwrap();
    let one_page_xml = records.join("one-page.xml");
    std::fs::write(
        &one_page_xml,
        docs_axe_junit_xml_for_pages(None, None, None, &["/collie/a"], &["/collie/a"], 1),
    )
    .unwrap();
    let rec_partial = record_docs_axe_incremental(
        &workspace,
        &records,
        &head,
        NOW,
        &content_key,
        &one_page_xml,
        &one_page_file,
    );
    assert_ne!(
        rec_partial.code, 0,
        "incomplete sitemap coverage must fail closed"
    );
    assert!(
        rec_partial.stderr.contains("/collie/b"),
        "{}",
        rec_partial.stderr
    );

    let both_xml = records.join("both.xml");
    let both = ["/collie/a", "/collie/b"];
    std::fs::write(
        &both_xml,
        docs_axe_junit_xml_for_pages(None, None, None, &both, &both, 16),
    )
    .unwrap();
    let rec_full = record_docs_axe_fresh(&workspace, &records, &head, NOW, &content_key, &both_xml);
    assert_eq!(rec_full.code, 0, "{}", rec_full.stderr);

    workspace.write("docs/noop.md", b"# Noop\n");
    commit_all(&workspace, "Second commit for T3 check");
    let (second, _) = plan_t2_without_docs_axe(&workspace, &records);
    let t3_lookup = docs_axe_lookup(
        &workspace,
        &records,
        &second,
        "1800000100",
        &["--form", "all"],
    );
    assert_eq!(value(&t3_lookup, "hit"), "false");
    assert_eq!(value(&t3_lookup, "reused_pages"), "0");
    assert_eq!(value(&t3_lookup, "missing_pages"), "2");
}

/// `N5` (#4344): `Form::Docs` and `Form::Quick` skip docs-site verification
/// (`not-reached`) on non-site Markdown or R&D-only changes while still
/// requiring and verifying commit checks + lints, and refuse to merge when
/// any required docs-gate unit is missing, red, unsigned, or tampered.
#[test]
fn docs_and_quick_non_site_fast_path_and_signed_verdict_enforcement() {
    let (workspace, _folder, records) = gated_repository(&[]);

    // 1. Non-site Markdown edit (`README.md`) -> `gate=docs`, `Job::Docs` NOT selected.
    workspace.write("README.md", b"# Root policy doc update\n");
    commit_all(&workspace, "Edit top-level README");
    let non_site_plan = plan_raw(&workspace, &records, "CI=", &["--form", "docs"]);
    assert_eq!(non_site_plan.code, 0, "{}", non_site_plan.stderr);
    let (_, non_site_head, non_site_actions) = parse_plan_actions(&non_site_plan);
    for step in [
        "docs-site-build",
        "docs-site-links",
        "docs-site-axe",
        "docs-samples-changed",
    ] {
        assert_eq!(
            non_site_actions.get(step).map(String::as_str),
            Some("not-reached"),
            "non-site README edit must skip {step}"
        );
    }
    assert_eq!(
        non_site_actions.get("lint-documents").map(String::as_str),
        Some("run")
    );

    // Missing `lint-documents` must fail `xtask gate verify --form docs`.
    for step in ["dco", "commit-messages", "floor-guard", "commit-leaks"] {
        record_step(&workspace, &records, &non_site_head, step, "pass");
    }
    let missing_lint = verify(&workspace, &records, &non_site_head, "docs");
    assert_ne!(
        missing_lint.code, 0,
        "missing lint-documents must fail docs verify"
    );
    assert!(
        missing_lint.stderr.contains("lint-documents has no result"),
        "{}",
        missing_lint.stderr
    );

    // Recording `lint-documents` green passes `verify --form docs` WITHOUT running
    // docs-site-build, docs-site-links, docs-site-axe, or docs-samples-changed.
    record_step(
        &workspace,
        &records,
        &non_site_head,
        "lint-documents",
        "pass",
    );
    let ok_non_site = verify(&workspace, &records, &non_site_head, "docs");
    assert_eq!(ok_non_site.code, 0, "{}", ok_non_site.stderr);

    // Tampering with the signed record fails `verify --form docs`.
    let active_file = records.join(format!("{non_site_head}.active"));
    let record_file = if let Ok(tag) = std::fs::read_to_string(&active_file) {
        records.join(format!("{non_site_head}--{}.tsv", tag.trim()))
    } else {
        records.join(format!("{non_site_head}.tsv"))
    };
    let original = std::fs::read_to_string(&record_file).unwrap();
    let tampered = original.replacen("lint-documents\tpass", "lint-documents\tfail", 1);
    std::fs::write(&record_file, &tampered).unwrap();
    let bad_sig = verify(&workspace, &records, &non_site_head, "docs");
    assert_ne!(bad_sig.code, 0, "tampered docs record must be rejected");
    std::fs::write(&record_file, &original).unwrap();

    // 2. Non-site R&D non-Markdown edit (`rnd/lab/note.txt`) -> `Form::Quick` skips docs steps
    //    and `xtask gate steps --form quick` never schedules `docs-site-axe`.
    workspace.write("rnd/lab/note.txt", b"experiment note\n");
    commit_all(&workspace, "Edit R&D note");
    let quick_steps_out = workspace.xtask(&["gate", "steps", "--form", "quick"]);
    assert_eq!(quick_steps_out.code, 0, "{}", quick_steps_out.stderr);
    let quick_steps: BTreeSet<&str> = quick_steps_out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("steps="))
        .flat_map(str::split_whitespace)
        .collect();
    assert!(
        !quick_steps.contains("docs-site-axe"),
        "Form::Quick must not schedule docs-site-axe: {quick_steps:?}"
    );
    let rnd_plan = plan_raw(&workspace, &records, "CI=", &["--form", "quick"]);
    assert_eq!(rnd_plan.code, 0, "{}", rnd_plan.stderr);
    let (_, rnd_head, rnd_actions) = parse_plan_actions(&rnd_plan);
    for step in ["docs-site-build", "docs-site-links", "docs-samples-changed"] {
        assert_eq!(
            rnd_actions.get(step).map(String::as_str),
            Some("not-reached"),
            "non-site R&D edit in quick form must skip {step}"
        );
    }
    record_all_planned(&workspace, &records, &rnd_head, &rnd_actions, &[]);
    let ok_rnd = verify(&workspace, &records, &rnd_head, "quick");
    assert_eq!(ok_rnd.code, 0, "{}", ok_rnd.stderr);
}

/// `N5` (#4344) planted-break verification: a `docs` PR touching a docs site
/// page (`docs/guide.md`) and a `t2` PR touching a non-Markdown docs asset
/// (`website/static/logo.svg`) require `docs-site-build`, `docs-site-links`,
/// and incremental `N4` `docs-site-axe` (light + dark), turning red on a
/// broken internal link or WCAG 2.2 AA violation before merge; meanwhile
/// `Form::Quick` (`T1` / `--quick`) keeps `docs-site-build`, `docs-site-links`,
/// and `docs-samples-changed` without scheduling the 32-shard Playwright
/// `docs-site-axe` sweep.
#[test]
fn docs_and_quick_planted_break_broken_link_or_wcag_axe_turns_gate_red_before_merge() {
    assert_planted_docs_link_and_wcag_break("docs", "docs/guide.md", b"# Updated Guide\n");
    assert_planted_docs_link_and_wcag_break(
        "t2",
        "website/static/logo.svg",
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>\n",
    );

    // Non-docs `Form::Quick` (`--quick`) touching a root/CI file must NOT schedule `docs-site-axe`,
    // and `xtask gate verify --form quick` succeeds without recording `docs-site-axe`.
    let (workspace, _folder, records) = gated_repository(&[]);
    workspace.write("Cargo.lock", b"# root lockfile touch\n");
    commit_all(&workspace, "Touch root Cargo.lock");
    let quick_steps_out = workspace.xtask(&["gate", "steps", "--form", "quick"]);
    assert_eq!(quick_steps_out.code, 0, "{}", quick_steps_out.stderr);
    let quick_step_names: BTreeSet<String> = quick_steps_out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("steps="))
        .flat_map(str::split_whitespace)
        .map(str::to_owned)
        .collect();
    assert!(
        !quick_step_names.contains("docs-site-axe"),
        "Form::Quick must omit docs-site-axe for root/CI edits: {quick_step_names:?}"
    );
    let quick_plan = plan_raw(&workspace, &records, "CI=", &["--form", "quick"]);
    assert_eq!(quick_plan.code, 0, "{}", quick_plan.stderr);
    let (_, quick_head, quick_actions) = parse_plan_actions(&quick_plan);
    assert_eq!(
        quick_actions.get("docs-site-build").map(String::as_str),
        Some("run")
    );
    assert_eq!(
        quick_actions.get("docs-site-links").map(String::as_str),
        Some("run")
    );
    let only_quick: BTreeMap<String, String> = quick_actions
        .into_iter()
        .filter(|(step, _)| quick_step_names.contains(step))
        .collect();
    record_all_planned(&workspace, &records, &quick_head, &only_quick, &[]);
    let ok_quick = verify(&workspace, &records, &quick_head, "quick");
    assert_eq!(ok_quick.code, 0, "{}", ok_quick.stderr);
}

fn assert_planted_docs_link_and_wcag_break(form: &str, touched_file: &str, bytes: &[u8]) {
    let (workspace, _folder, records) = gated_repository(&[]);
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, &format!("Seed docs fixture for {form}"));
    write_multi_page_site(
        &workspace,
        &[
            ("collie/a", "<html><body><h1>Page A</h1></body></html>"),
            ("collie/b", "<html><body><h1>Page B</h1></body></html>"),
        ],
        "body { color: #111; }\n",
    );

    let (seed_head, _) = plan_t2_without_docs_axe(&workspace, &records);
    let seed_key = value(
        &docs_axe_lookup(&workspace, &records, &seed_head, NOW, &["--form", "t2"]),
        "content_key",
    );
    let seed_xml = records.join("seed-axe.xml");
    let both = ["/collie/a", "/collie/b"];
    std::fs::write(
        &seed_xml,
        docs_axe_junit_xml_for_pages(None, None, None, &both, &both, 16),
    )
    .unwrap();
    let rec_seed =
        record_docs_axe_fresh(&workspace, &records, &seed_head, NOW, &seed_key, &seed_xml);
    assert_eq!(rec_seed.code, 0, "{}", rec_seed.stderr);

    workspace.write(touched_file, bytes);
    commit_all(&workspace, &format!("Change {touched_file} for {form}"));
    write_multi_page_site(
        &workspace,
        &[
            (
                "collie/a",
                "<html><body><h1>Page A Updated</h1><a href=\"/docs/broken#missing\">Broken</a></body></html>",
            ),
            ("collie/b", "<html><body><h1>Page B</h1></body></html>"),
        ],
        "body { color: #111; }\n",
    );

    let plan_out = plan_raw(&workspace, &records, "CI=", &["--form", form]);
    assert_eq!(plan_out.code, 0, "{}", plan_out.stderr);
    let (_, head, actions) = parse_plan_actions(&plan_out);
    let required_steps: &[&str] = &[
        "docs-site-build",
        "docs-site-links",
        "docs-site-axe",
        "docs-samples-changed",
    ];
    for &step in required_steps {
        assert_eq!(
            actions.get(step).map(String::as_str),
            Some("run"),
            "{form} touching {touched_file} must run {step}, got {:?}",
            actions.get(step)
        );
    }

    let missing_file = records.join("missing.json");
    let lookup = docs_axe_lookup(
        &workspace,
        &records,
        &head,
        "1800000100",
        &[
            "--form",
            form,
            "--write-missing-pages",
            missing_file.to_str().unwrap(),
        ],
    );
    assert_eq!(value(&lookup, "hit"), "false");
    assert_eq!(value(&lookup, "reused_pages"), "1");
    assert_eq!(value(&lookup, "missing_pages"), "1");
    let content_key = value(&lookup, "content_key");

    for (step, action) in &actions {
        if (action == "run" || action == "part") && step != "docs-site-axe" {
            let status = if step == "docs-site-links" || step == "docs-samples-changed" {
                "fail"
            } else {
                "pass"
            };
            record_step(&workspace, &records, &head, step, status);
        }
    }
    assert_wcag_and_link_verify_sequence(
        &workspace,
        &records,
        form,
        &head,
        &seed_head,
        &content_key,
        &missing_file,
    );
}

fn assert_wcag_and_link_verify_sequence(
    workspace: &Workspace,
    records: &Path,
    form: &str,
    head: &str,
    seed_head: &str,
    content_key: &str,
    missing_file: &Path,
) {
    let failed_axe_xml = records.join("wcag-fail.xml");
    std::fs::write(
        &failed_axe_xml,
        docs_axe_junit_xml_for_pages(
            None,
            Some(("light", 1)),
            None,
            &["/collie/a"],
            &["/collie/a"],
            1,
        ),
    )
    .unwrap();
    let rec_wcag_fail = record_docs_axe_incremental(
        workspace,
        records,
        head,
        "1800000100",
        content_key,
        &failed_axe_xml,
        missing_file,
    );
    assert_ne!(
        rec_wcag_fail.code, 0,
        "{form}: WCAG axe failure must refuse recording green"
    );
    record_step(workspace, records, head, "docs-site-axe", "fail");

    let has_docs_samples = matches!(form, "docs" | "t2");
    let red_verify = verify(workspace, records, head, form);
    assert_ne!(
        red_verify.code, 0,
        "{form} must fail verify on broken link + WCAG violation"
    );
    assert!(
        red_verify.stderr.contains("docs-site-links is red on")
            && red_verify.stderr.contains("docs-site-axe is red on")
            && (!has_docs_samples || red_verify.stderr.contains("docs-samples-changed is red on")),
        "{}",
        red_verify.stderr
    );

    let fixed_axe_xml = records.join("wcag-pass.xml");
    std::fs::write(
        &fixed_axe_xml,
        docs_axe_junit_xml_for_pages(None, None, None, &["/collie/a"], &["/collie/a"], 1),
    )
    .unwrap();
    let rec_axe_ok = record_docs_axe_incremental(
        workspace,
        records,
        head,
        "1800000100",
        content_key,
        &fixed_axe_xml,
        missing_file,
    );
    assert_eq!(rec_axe_ok.code, 0, "{}", rec_axe_ok.stderr);
    let still_red_links = verify(workspace, records, head, form);
    assert_ne!(
        still_red_links.code, 0,
        "{form} must still fail verify while docs-site-links is red"
    );

    record_step(workspace, records, head, "docs-site-links", "pass");
    if has_docs_samples {
        let still_red_samples = verify(workspace, records, head, form);
        assert_ne!(
            still_red_samples.code, 0,
            "{form} must still fail verify while docs-samples-changed is red"
        );
        assert!(
            still_red_samples
                .stderr
                .contains("docs-samples-changed is red on"),
            "{}",
            still_red_samples.stderr
        );
        record_step(workspace, records, head, "docs-samples-changed", "pass");
    }
    let green_verify = verify(workspace, records, head, form);
    assert_eq!(green_verify.code, 0, "{}", green_verify.stderr);
    assert!(
        green_verify
            .stdout
            .contains(&format!("origin\t{seed_head}")),
        "{form} verify must report verified reused N4 origin:\n{}",
        green_verify.stdout
    );

    // K3: offline verify (after removing built sitemap.xml, as in a clean merge
    // worktree where docs-site-build was reused) must also succeed on incremental
    // N4 sweeps via the persisted signed SiteEntry.
    let build_sitemap = workspace.path().join("target/docs-site/build/sitemap.xml");
    let saved_sitemap = std::fs::read(&build_sitemap).unwrap();
    std::fs::remove_file(&build_sitemap).unwrap();
    let offline_verify = verify(workspace, records, head, form);
    std::fs::write(&build_sitemap, saved_sitemap).unwrap();
    assert_eq!(
        offline_verify.code, 0,
        "{form} offline verify after incremental N4 sweep must pass:\n{}",
        offline_verify.stderr
    );
}

/// K1: `xtask gate record --step docs-site-axe --status pass` MUST fail closed
/// when `--observe-t2`, `--waived`, or no JUnit/reused proof is given; and a
/// red `docs-site-axe` recorded under `--observe-t2` is accepted by
/// `gate verify --observe-t2` on `t2` while rejected by strict `gate verify`.
#[test]
fn docs_site_axe_record_fails_closed_on_observe_waived_and_bare_pass() {
    let (workspace, _folder, records) = gated_repository(&[]);
    seed_docs_site_fixture(&workspace);
    workspace.write(".gitignore", b"target/\n");
    commit_all(&workspace, "Seed docs fixture for K1");
    let (head, _) = plan_t2_without_docs_axe(&workspace, &records);

    for extra in [&["--observe-t2"][..], &["--waived"][..], &[][..]] {
        let mut args = vec![
            "gate",
            "record",
            "--records",
            records.to_str().unwrap(),
            "--head",
            &head,
            "--by",
            "merge",
            "--step",
            "docs-site-axe",
            "--status",
            "pass",
            "--now",
            NOW,
        ];
        args.extend_from_slice(extra);
        let outcome = workspace.xtask(&args);
        assert_ne!(
            outcome.code, 0,
            "docs-site-axe pass with {extra:?} must fail closed:\nstdout: {}\nstderr: {}",
            outcome.stdout, outcome.stderr
        );
    }

    // Recording `fail` under --observe-t2 is rejected by strict `gate verify`,
    // and accepted only when `--observe-t2` is explicitly passed on `verify`.
    record_step(&workspace, &records, &head, "docs-site-axe", "fail");
    let strict_verify = verify(&workspace, &records, &head, "t2");
    assert_ne!(
        strict_verify.code, 0,
        "strict verify must reject red docs-site-axe:\n{}",
        strict_verify.stderr
    );
    let observe_verify = workspace.xtask(&[
        "gate",
        "verify",
        "--records",
        records.to_str().unwrap(),
        "--form",
        "t2",
        "--head",
        &head,
        "--now",
        NOW,
        "--observe-t2",
    ]);
    assert_eq!(
        observe_verify.code, 0,
        "verify --observe-t2 must accept non-reusable red docs-site-axe on t2:\n{}",
        observe_verify.stderr
    );
}

pub(crate) fn install_empty_js_listing_stubs(workspace: &Workspace) {
    workspace.write(".gitignore", b"node_modules/\n");
    commit_all(workspace, "Ignore node_modules for runner listing stubs");
    let vitest_bin = node_bin("vitest");
    let playwright_bin = node_bin("playwright");
    let (vitest_stub, playwright_stub): (&[u8], &[u8]) = if cfg!(windows) {
        (
            b"@echo off\r\necho []\r\n",
            b"@echo off\r\necho {\"config\":{\"rootDir\":\".\"},\"suites\":[]}\r\n",
        )
    } else {
        (
            b"#!/bin/sh\nprintf '[]\\n'\n",
            b"#!/bin/sh\nprintf '{\"config\":{\"rootDir\":\".\"},\"suites\":[]}\\n'\n",
        )
    };
    workspace.write(vitest_bin.to_str().unwrap(), vitest_stub);
    workspace.write(
        "node_modules/vitest/package.json",
        br#"{"name":"vitest","type":"module","exports":{"./node":"./node.mjs"}}"#,
    );
    workspace.write(
        "node_modules/vitest/node.mjs",
        b"export function parseCLI() { return { filter: [], options: {} }; }\nexport async function createVitest() { return { collect: async () => ({ testModules: [], unhandledErrors: [] }), close: async () => {} }; }\n",
    );
    workspace.write(playwright_bin.to_str().unwrap(), playwright_stub);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        for bin in [&vitest_bin, &playwright_bin] {
            let p = workspace.path().join(bin);
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

fn strip_record_sigs(content: &str) -> Vec<String> {
    content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            line.rsplit_once('\t')
                .map_or_else(|| line.to_owned(), |(body, _)| body.to_owned())
        })
        .collect()
}

fn assert_t2_verify_rejects_tampered_red_and_wrong_tree(
    workspace: &Workspace,
    records: &Path,
    first: &str,
    second: &str,
) {
    let active_tag = |head: &str| {
        std::fs::read_to_string(records.join(format!("{head}.active")))
            .unwrap()
            .trim()
            .to_owned()
    };
    let active_file = |head: &str| records.join(format!("{head}--{}.tsv", active_tag(head)));
    let rewrite_signed_legacy = |head: &str, keyed_path: &Path, body_lines: &[String]| {
        let refs: Vec<&str> = body_lines.iter().map(String::as_str).collect();
        let _ = std::fs::remove_file(keyed_path);
        write_signed_record(workspace, records, head, &refs);
    };

    let second_record = active_file(second);
    let original_second = std::fs::read_to_string(&second_record).unwrap();
    let tampered = original_second.replace(
        "t2-suite:sdks/typescript/collie-client\tpass\t",
        "t2-suite:sdks/typescript/collie-client\tfail\t",
    );
    assert_ne!(
        tampered, original_second,
        "second record must contain carried t2-suite:sdks/typescript/collie-client:\n{original_second}"
    );
    std::fs::write(&second_record, &tampered).unwrap();
    assert_ne!(
        verify_at(workspace, records, second, "t2", "1800000100").code,
        0,
        "verify --form t2 must reject tampered/forged carried unit"
    );

    std::fs::write(&second_record, &original_second).unwrap();
    let first_tag = active_tag(first);
    let first_record = active_file(first);
    let original_first = std::fs::read_to_string(&first_record).unwrap();
    let red_first: Vec<String> = strip_record_sigs(&original_first)
        .into_iter()
        .map(|l| {
            l.replace(
                "t2-suite:sdks/typescript/collie-client\tpass\t",
                "t2-suite:sdks/typescript/collie-client\tfail\t",
            )
        })
        .collect();
    rewrite_signed_legacy(first, &first_record, &red_first);
    assert_ne!(
        verify_at(workspace, records, second, "t2", "1800000100").code,
        0,
        "verify --form t2 must reject carried unit whose ancestor record is red"
    );

    let _ = std::fs::remove_file(records.join(format!("{first}.tsv")));
    std::fs::write(&first_record, &original_first).unwrap();
    std::fs::write(
        records.join(format!("{first}.active")),
        format!("{first_tag}\n"),
    )
    .unwrap();
    let first_tree = workspace
        .git(&["rev-parse", "--verify", &format!("{first}^{{tree}}")])
        .trim()
        .to_owned();
    let fake_tree = "0".repeat(40);
    let wrong_tree_lines: Vec<String> = strip_record_sigs(&original_second)
        .into_iter()
        .map(|l| {
            l.replace(
                &format!("t2-suite:sdks/typescript/collie-client\tpass\t{first}\t{first_tree}\t"),
                &format!("t2-suite:sdks/typescript/collie-client\tpass\t{first}\t{fake_tree}\t"),
            )
        })
        .collect();
    rewrite_signed_legacy(second, &second_record, &wrong_tree_lines);
    let wrong_tree = verify_at(workspace, records, second, "t2", "1800000100");
    assert_ne!(
        wrong_tree.code, 0,
        "verify --form t2 must reject carried unit with wrong tree"
    );
    assert!(
        wrong_tree.stderr.contains(&fake_tree) || wrong_tree.stderr.contains("tree"),
        "expected wrong-tree diagnostic:\n{}",
        wrong_tree.stderr
    );
}

/// `N7` (`#4345`, owner decision `P12`): `xtask gate verify --form t2` accepts
/// carried non-Rust `t2-suite` units against signed ancestor records, and
/// rejects forged, red, stale (past `MAX_AGE`), or wrong-tree carried units.
#[test]
fn t2_verify_accepts_carried_non_rust_units_and_rejects_forged_red_stale_or_wrong_tree() {
    let (workspace, _folder, records) = gated_repository(&[]);
    install_empty_js_listing_stubs(&workspace);
    let first = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let t2_steps_out = workspace.xtask(&["gate", "steps", "--form", "t2"]);
    assert_eq!(t2_steps_out.code, 0, "{}", t2_steps_out.stderr);
    let t2_step_names: BTreeSet<String> = t2_steps_out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("steps="))
        .flat_map(|v| v.split_whitespace())
        .map(str::to_owned)
        .collect();
    let only_t2 = |actions: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        actions
            .iter()
            .filter(|(step, _)| t2_step_names.contains(*step))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    };

    let plan1 = plan_raw(&workspace, &records, "", &["--form", "t2"]);
    assert_eq!(plan1.code, 0, "{}", plan1.stderr);
    let (_, _, actions1) = parse_plan_actions(&plan1);
    record_all_planned(&workspace, &records, &first, &only_t2(&actions1), &[]);
    assert_eq!(verify_at(&workspace, &records, &first, "t2", NOW).code, 0);

    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"pub fn conformance() -> u32 { 2 }\n",
    );
    commit_all(&workspace, "Touch leaf Rust crate only");
    let second = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let plan2 = plan_raw(&workspace, &records, "", &["--form", "t2"]);
    assert_eq!(plan2.code, 0, "{}", plan2.stderr);
    let (_, _, actions2) = parse_plan_actions(&plan2);
    assert_eq!(actions2.get("t2-suite").map(String::as_str), Some("part"));
    assert_eq!(
        value(&plan2, "t2-suite.members"),
        "goodfetch-conformance",
        "untouched non-Rust SDK members must be carried, not rerun:\n{}",
        plan2.stdout
    );

    record_all_planned(&workspace, &records, &second, &only_t2(&actions2), &[]);
    let ok = verify_at(&workspace, &records, &second, "t2", "1800000100");
    assert_eq!(ok.code, 0, "{}", ok.stderr);
    assert!(ok.stdout.contains(&format!("origin\t{first}")));

    let stale = verify_at(&workspace, &records, &second, "t2", "1800090000");
    assert_ne!(stale.code, 0);
    assert!(stale.stderr.contains("stale"), "{}", stale.stderr);

    assert_t2_verify_rejects_tampered_red_and_wrong_tree(&workspace, &records, &first, &second);
}

/// `R3` (`#4346`, owner decision `P19`) end-to-end verification:
/// 1. An intervening closed partial gate (`Form::Quick --full`) writes signed
///    `not-run` rows for omitted steps (`perf`, `tlc`, ...) and a signed
///    `closed\tcomplete` marker; a descendant `Form::All` run walks past it to
///    reuse `perf`/`tlc` from `h0` while reusing `lint` from `h1` (multi-ancestor
///    plan), and `xtask gate verify --form all` verifies both origins.
/// 2. `xtask gate verify` rejects any required unit that has only `not-run`.
/// 3. Removing the closed marker (unclosed) or tampering with `h1` stops the
///    ancestor walk immediately and forces `perf` to rerun instead of walking
///    back to `h0`.
/// 4. `xtask gate compare` and `xtask gate duplicates` handle `not-run` and
///    `closed` markers cleanly without false positives.
#[test]
fn r3_p19_per_unit_ancestor_walk_not_run_closed_marker_and_verify_end_to_end() {
    let (workspace, _folder, records) = gated_repository(&[]);

    // 1. `h0`: full gate passes and closes cleanly.
    let plan0 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(plan0.code, 0, "{}", plan0.stderr);
    let (_, h0, actions0) = parse_plan_actions(&plan0);
    record_all_planned(&workspace, &records, &h0, &actions0, &[]);

    // 2. `h1`: doc edit runs a forced-full `quick` gate (simulating a partial
    //    gate that omits `perf`, `tlc`, etc. without carrying them), writing
    //    explicit signed `not-run` rows and closing cleanly.
    workspace.write("README.md", b"# Intervening quick run\n");
    commit_all(&workspace, "Intervening quick commit");
    let plan1 = plan_raw(&workspace, &records, "CI=", &["--form", "quick", "--full"]);
    assert_eq!(plan1.code, 0, "{}", plan1.stderr);
    let (_, h1, actions1) = parse_plan_actions(&plan1);
    let quick_steps: BTreeSet<&str> = [
        "dco",
        "commit-messages",
        "floor-guard",
        "commit-leaks",
        "audit",
        "notices",
        "cross-compile",
        "lint",
        "quick",
        "counts-fast",
        "journeys-tasks",
        "codegen-tests",
    ]
    .into_iter()
    .collect();
    let h1_quick: BTreeMap<String, String> = actions1
        .into_iter()
        .filter(|(step, _)| quick_steps.contains(step.as_str()))
        .collect();
    record_all_planned(&workspace, &records, &h1, &h1_quick, &[]);

    // Confirm `h1`'s ledger carries signed `not-run` for `perf` and `closed\tcomplete`.
    let h1_tag = std::fs::read_to_string(records.join(format!("{h1}.active")))
        .unwrap()
        .trim()
        .to_owned();
    let h1_ledger_path = records.join(format!("{h1}--{h1_tag}.tsv"));
    let h1_ledger = std::fs::read_to_string(&h1_ledger_path).unwrap();
    assert!(
        h1_ledger.contains("perf\tnot-run\t"),
        "partial quick run must record explicit `not-run` for omitted perf:\n{h1_ledger}"
    );
    assert!(
        h1_ledger.contains("closed\tcomplete\t"),
        "closed quick run must record signed `closed\\tcomplete` marker:\n{h1_ledger}"
    );

    // `verify --form all` on `h1` must reject required steps holding only `not-run`.
    let verify_h1_all = verify(&workspace, &records, &h1, "all");
    assert_ne!(verify_h1_all.code, 0);
    assert!(
        verify_h1_all.stderr.contains("perf was not run"),
        "verify must reject required `not-run` unit:\n{}",
        verify_h1_all.stderr
    );

    // 3. `h2`: full gate after `h1` walks past `h1`'s closed `not-run` rows to
    //    reuse `perf` and `tlc` from `h0`, while `verify` validates multi-ancestor
    //    origins (`h0` and `h1`).
    workspace.write("README.md", b"# Full gate after partial quick\n");
    commit_all(&workspace, "Full gate after partial quick");
    let plan2 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(plan2.code, 0, "{}", plan2.stderr);
    let (_, h2, actions2) = parse_plan_actions(&plan2);
    assert_eq!(
        actions2.get("perf").map(String::as_str),
        Some("reuse"),
        "perf must walk past closed not-run h1 to reuse h0:\n{}",
        plan2.stderr
    );
    assert_eq!(
        actions2.get("tlc").map(String::as_str),
        Some("reuse"),
        "tlc must walk past closed not-run h1 to reuse h0:\n{}",
        plan2.stderr
    );
    assert!(
        value(&plan2, "perf.why").contains(&h0[..10]),
        "perf.why must name older origin h0: {}",
        value(&plan2, "perf.why")
    );
    record_all_planned(&workspace, &records, &h2, &actions2, &[]);
    let ok2 = verify(&workspace, &records, &h2, "all");
    assert_eq!(ok2.code, 0, "multi-ancestor verify failed:\n{}", ok2.stderr);
    assert!(
        ok2.stdout.contains(&format!("origin\t{h0}")),
        "verify must report older origin h0:\n{}",
        ok2.stdout
    );

    // `duplicates` must pass cleanly without flagging `not-run` rows.
    let dups = workspace.xtask(&[
        "gate",
        "duplicates",
        "--records",
        &records.to_string_lossy(),
    ]);
    assert_eq!(
        dups.code, 0,
        "duplicates must ignore not-run rows:\n{}\n{}",
        dups.stdout, dups.stderr
    );

    // 4. Fail-closed check: strip `closed\tcomplete` from `h1` (unclosed) and
    //    plan a fresh child `h3` of `h1` -> `perf` MUST NOT walk back to `h0`.
    let mut unclosed_h1 = String::new();
    for line in h1_ledger
        .lines()
        .filter(|line| !line.starts_with("closed\t"))
    {
        unclosed_h1.push_str(line);
        unclosed_h1.push('\n');
    }
    std::fs::write(&h1_ledger_path, &unclosed_h1).unwrap();
    workspace.git(&["checkout", "--quiet", &h1]);
    workspace.write("README.md", b"# Child of unclosed h1\n");
    commit_all(&workspace, "Child of unclosed h1");
    let plan3 = plan_raw(&workspace, &records, "CI=", &["--form", "all", "--dry-run"]);
    assert_eq!(plan3.code, 0, "{}", plan3.stderr);
    let (_, _, actions3) = parse_plan_actions(&plan3);
    assert_eq!(
        actions3.get("perf").map(String::as_str),
        Some("run"),
        "unclosed h1 must stop ancestor walk and force perf rerun:\n{}",
        plan3.stderr
    );

    // 5. Fail-closed check: tamper `h1` (invalid signature) -> must stop walk
    //    and force `perf` rerun instead of walking past to `h0`.
    let tampered_h1 = format!("{h1_ledger}perf\tnot-run\t{h1}\tdeadbeef\t{NOW}\tmerge\tbadmac\n");
    std::fs::write(&h1_ledger_path, &tampered_h1).unwrap();
    let plan4 = plan_raw(&workspace, &records, "CI=", &["--form", "all", "--dry-run"]);
    assert_eq!(plan4.code, 0, "{}", plan4.stderr);
    let (_, _, actions4) = parse_plan_actions(&plan4);
    assert_eq!(
        actions4.get("perf").map(String::as_str),
        Some("run"),
        "tampered h1 must stop ancestor walk and force perf rerun:\n{}",
        plan4.stderr
    );

    // 6. Restore `h1` and verify `xtask gate compare` treats `not-run` in full
    //    run cleanly as `unchecked` (never false-positive `miss`/`suspect`).
    std::fs::write(&h1_ledger_path, &h1_ledger).unwrap();
    workspace.git(&["checkout", "--quiet", &h0]);
    let cmp = workspace.xtask(&[
        "gate",
        "compare",
        "--records",
        &records.to_string_lossy(),
        "--full",
        &h0,
    ]);
    assert_eq!(cmp.code, 0, "compare failed:\n{}", cmp.stderr);
    assert_eq!(
        cmp.stdout.trim(),
        "[]",
        "unexpected compare findings: {}",
        cmp.stdout
    );
}

fn read_shadow_plan_keys(records: &Path, head: &str, host_tag: &str) -> BTreeMap<String, String> {
    let path = records
        .join("shadow")
        .join("plans")
        .join(format!("{head}--{host_tag}.tsv"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("reading shadow plan {}: {err}", path.display()));
    let mut keys = BTreeMap::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("key\t")
            && let Some((unit, key)) = rest.split_once('\t')
        {
            keys.insert(unit.to_owned(), key.to_owned());
        }
    }
    keys
}

fn record_step_raw(
    workspace: &Workspace,
    records: &Path,
    head: &str,
    step: &str,
    status: &str,
) -> Outcome {
    workspace.xtask(&[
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
    ])
}

/// R5 (#4349): Shadow content keys are deterministic for identical inputs,
/// change on source, transitive dependency, narrowed recipe/CI, and host/tool
/// input edits, stay isolated from signed gate records, and never alter plan
/// actions or verify verdicts.
#[test]
fn shadow_keys_determinism_narrowing_and_isolation_end_to_end() {
    let workspace = repository();
    let (_folder, records) = records_dir();

    let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(p1.code, 0, "{}", p1.stderr);
    let (_, h1, actions1) = parse_plan_actions(&p1);
    let tag1 = value(&p1, "host.tag");
    let keys1 = read_shadow_plan_keys(&records, &h1, &tag1);
    assert_eq!(keys1["t2-suite:goodfetch-engine"].len(), 64);

    // Record every planned step and verify signed `.tsv`/`.plan` stay clean.
    record_all_planned(&workspace, &records, &h1, &actions1, &[]);
    let signed_tsv = std::fs::read_to_string(records.join(format!("{h1}--{tag1}.tsv"))).unwrap();
    assert!(!signed_tsv.contains("shadow"));
    let v1 = verify(&workspace, &records, &h1, "t2");
    assert_eq!(v1.code, 0, "verify h1: {}", v1.stderr);

    // Re-plan identically with --full: keys must match 1:1, real plan still
    // runs every step (zero shadow interference), and recording yields `hit`.
    let p2 = plan_raw(&workspace, &records, "CI=", &["--form", "t2", "--full"]);
    assert_eq!(p2.code, 0, "{}", p2.stderr);
    let (_, h2, actions2) = parse_plan_actions(&p2);
    assert_eq!(actions2.get("t2-suite").map(String::as_str), Some("run"));
    let keys2 = read_shadow_plan_keys(&records, &h2, &tag1);
    assert_eq!(keys1, keys2);
    let rec_hit = record_step_raw(&workspace, &records, &h2, "t2-suite", "pass");
    assert_eq!(rec_hit.code, 0, "{}", rec_hit.stderr);
    assert!(
        rec_hit.stderr.contains("Gate shadow: step=t2-suite hits=")
            && rec_hit.stderr.contains("false_hits=0"),
        "expected agreeing shadow hits:\n{}",
        rec_hit.stderr
    );

    // Transitive dependency edit: changing goodfetch-engine changes both
    // goodfetch-engine and dependant goodfetch-frontier, not unrelated
    // goodfetch-conformance.
    workspace.write(
        "crates/goodfetch-engine/src/lib.rs",
        b"//! Engine v2.\npub fn version() -> u32 { 2 }\n",
    );
    commit_all(&workspace, "Modify goodfetch-engine source");
    let p3 = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(p3.code, 0, "{}", p3.stderr);
    let (_, h3, _) = parse_plan_actions(&p3);
    let keys3 = read_shadow_plan_keys(&records, &h3, &tag1);
    assert_ne!(
        keys3["t2-suite:goodfetch-engine"],
        keys1["t2-suite:goodfetch-engine"]
    );
    assert_ne!(
        keys3["t2-suite:goodfetch-frontier"],
        keys1["t2-suite:goodfetch-frontier"]
    );
    assert_eq!(
        keys3["t2-suite:goodfetch-conformance"],
        keys1["t2-suite:goodfetch-conformance"]
    );

    // Narrowed recipe edit: changing `ci/just/perf.just` changes `counts-fast`
    // (mapped by `ci/just/perf.just`) without changing `t2-suite:goodfetch-conformance`.
    workspace.write("ci/just/perf.just", b"# perf recipe v2\n");
    commit_all(&workspace, "Edit narrowed perf recipe");
    let p4 = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(p4.code, 0, "{}", p4.stderr);
    let (_, h4, _) = parse_plan_actions(&p4);
    let keys4 = read_shadow_plan_keys(&records, &h4, &tag1);
    assert_ne!(keys4["counts-fast"], keys3["counts-fast"]);
    assert_eq!(
        keys4["t2-suite:goodfetch-conformance"],
        keys3["t2-suite:goodfetch-conformance"]
    );

    // Host/tool environment input change alters shadow keys.
    let p5 = plan_raw(&workspace, &records, "CI=1", &["--form", "t2"]);
    assert_eq!(p5.code, 0, "{}", p5.stderr);
    let (_, h5, _) = parse_plan_actions(&p5);
    let tag5 = value(&p5, "host.tag");
    let keys5 = read_shadow_plan_keys(&records, &h5, &tag5);
    assert_ne!(
        keys5["t2-suite:goodfetch-conformance"],
        keys4["t2-suite:goodfetch-conformance"]
    );
}

/// R5 (#4349): Planted undeclared-input test.
/// (a) Mutating a runtime file omitted from a step's declared inputs flips the
///     step `pass -> fail` under an identical shadow key: the shadow comparator
///     detects and reports the false hit while the real gate verdict fails
///     accurately.
/// (b) Declaring the planted input (via Cargo dep-info `include_str!`) changes
///     the computed content key and eliminates the shadow false hit.
#[test]
fn shadow_planted_undeclared_input_detects_false_hit_and_declaration_eliminates_it() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    let unit = "t2-suite:goodfetch-conformance";

    let tag = assert_undeclared_input_flags_false_hit(&workspace, &records, unit);
    assert_declared_input_eliminates_false_hit(&workspace, &records, unit, &tag);
}

fn assert_undeclared_input_flags_false_hit(
    workspace: &Workspace,
    records: &Path,
    unit: &str,
) -> String {
    // Phase (a): undeclared runtime file read via std::fs (outside crate folder
    // and absent from dep-info, GATE_INPUTS, and NARROWED).
    workspace.write("runtime-flag.txt", b"ok\n");
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Conformance.\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn flag_is_ok() {\n        let path = std::path::Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../../runtime-flag.txt\");\n        assert_eq!(std::fs::read_to_string(path).unwrap().trim(), \"ok\");\n    }\n}\n",
    );
    let run1 = cargo_test(workspace, records, &["-p", "goodfetch-conformance"]);
    assert!(
        run1.status.success(),
        "{}",
        String::from_utf8_lossy(&run1.stderr)
    );
    commit_all(workspace, "Add undeclared runtime flag reader");

    let p1 = plan_raw(workspace, records, "CI=", &["--form", "t2", "--full"]);
    assert_eq!(p1.code, 0, "{}", p1.stderr);
    let (_, h1, actions1) = parse_plan_actions(&p1);
    let tag = value(&p1, "host.tag");
    let key_c1 = read_shadow_plan_keys(records, &h1, &tag)[unit].clone();
    record_all_planned(workspace, records, &h1, &actions1, &[]);
    assert_eq!(verify(workspace, records, &h1, "t2").code, 0);

    // Mutate the undeclared input -> real test flips pass -> fail under the
    // IDENTICAL shadow key.
    workspace.write("runtime-flag.txt", b"broken\n");
    commit_all(workspace, "Mutate undeclared runtime flag");
    let p2 = plan_raw(workspace, records, "CI=", &["--form", "t2"]);
    assert_eq!(p2.code, 0, "{}", p2.stderr);
    let (_, h2, actions2) = parse_plan_actions(&p2);
    let key_c2 = read_shadow_plan_keys(records, &h2, &tag)[unit].clone();
    assert_eq!(
        key_c2, key_c1,
        "undeclared input mutation must keep shadow key identical"
    );
    assert_ne!(actions2.get("t2-suite").map(String::as_str), Some("reuse"));
    let run2 = cargo_test(workspace, records, &["-p", "goodfetch-conformance"]);
    assert!(!run2.status.success(), "planted break must turn test red");

    let rec_fail = record_step_raw(workspace, records, &h2, "t2-suite", "fail");
    assert_eq!(rec_fail.code, 0, "{}", rec_fail.stderr);
    assert!(
        rec_fail.stderr.contains(&format!(
            "Gate shadow [false-hit]: unit={unit} key={key_c2} prior=pass"
        )),
        "expected false-hit diagnostic on stderr:\n{}",
        rec_fail.stderr
    );
    let verdicts = std::fs::read_to_string(records.join("shadow").join("verdicts.tsv")).unwrap();
    assert!(
        verdicts.lines().any(|line| {
            line.contains(&h2)
                && line.contains(unit)
                && line.contains(&key_c2)
                && line.contains("\tfail\tfalse-hit\tpass\t")
        }),
        "expected false-hit row in verdicts.tsv:\n{verdicts}"
    );
    close_run(workspace, records, &h2);
    assert_eq!(
        verify(workspace, records, &h2, "t2").code,
        1,
        "real gate verify must fail accurately on red h2"
    );
    tag
}

fn assert_declared_input_eliminates_false_hit(
    workspace: &Workspace,
    records: &Path,
    unit: &str,
    tag: &str,
) {
    // Phase (b): declare the planted input via Cargo dep-info (`include_str!`)
    // so the computed key includes it and eliminates the false hit.
    workspace.write("runtime-flag.txt", b"ok\n");
    workspace.write(
        "crates/goodfetch-conformance/src/lib.rs",
        b"//! Conformance.\npub const FLAG: &str = include_str!(\"../../../runtime-flag.txt\");\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn flag_is_ok() {\n        assert_eq!(super::FLAG.trim(), \"ok\");\n    }\n}\n",
    );
    let run3 = cargo_test(workspace, records, &["-p", "goodfetch-conformance"]);
    assert!(
        run3.status.success(),
        "{}",
        String::from_utf8_lossy(&run3.stderr)
    );
    commit_all(workspace, "Declare runtime flag via include_str! dep-info");

    let p3 = plan_raw(workspace, records, "CI=", &["--form", "t2", "--full"]);
    assert_eq!(p3.code, 0, "{}", p3.stderr);
    let (_, h3, actions3) = parse_plan_actions(&p3);
    let key_c3 = read_shadow_plan_keys(records, &h3, tag)[unit].clone();
    record_all_planned(workspace, records, &h3, &actions3, &[]);
    assert_eq!(verify(workspace, records, &h3, "t2").code, 0);

    workspace.write("runtime-flag.txt", b"broken\n");
    commit_all(workspace, "Mutate declared runtime flag");
    let p4 = plan_raw(workspace, records, "CI=", &["--form", "t2", "--full"]);
    assert_eq!(p4.code, 0, "{}", p4.stderr);
    let (_, h4, _) = parse_plan_actions(&p4);
    let key_c4 = read_shadow_plan_keys(records, &h4, tag)[unit].clone();
    assert_ne!(
        key_c4, key_c3,
        "declaring the planted input must change the computed shadow key"
    );
    let run4 = cargo_test(workspace, records, &["-p", "goodfetch-conformance"]);
    assert!(
        !run4.status.success(),
        "declared break must still turn test red"
    );

    let rec_declared_fail = record_step_raw(workspace, records, &h4, "t2-suite", "fail");
    assert_eq!(rec_declared_fail.code, 0, "{}", rec_declared_fail.stderr);
    assert!(
        !rec_declared_fail.stderr.contains(&format!(
            "Gate shadow [false-hit]: unit={unit} key={key_c4}"
        )),
        "declaring input must eliminate false hit for {unit}:\n{}",
        rec_declared_fail.stderr
    );
    let verdicts2 = std::fs::read_to_string(records.join("shadow").join("verdicts.tsv")).unwrap();
    assert!(
        verdicts2.lines().any(|line| {
            line.contains(&h4)
                && line.contains(unit)
                && line.contains(&key_c4)
                && line.contains("\tfail\tmiss\t-\t-")
        }),
        "expected miss (not false-hit) for declared input mutation:\n{verdicts2}"
    );
    close_run(workspace, records, &h4);
    assert_eq!(verify(workspace, records, &h4, "t2").code, 1);
}

/// R5 (#4349): Shadow recording or comparison errors emit diagnostics without
/// failing a green gate run or masking a red gate verdict.
#[test]
fn shadow_errors_emit_diagnostics_without_failing_green_or_masking_red() {
    let workspace = repository();
    let (_folder, records) = records_dir();
    std::fs::create_dir_all(&records).unwrap();
    // Block `<records>/shadow` with a regular file so every shadow write/read fails.
    std::fs::write(records.join("shadow"), b"not-a-directory").unwrap();

    // 1. Green run succeeds despite shadow storage error, emitting diagnostic.
    let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(p1.code, 0, "shadow error must not fail plan: {}", p1.stderr);
    assert!(
        p1.stderr.contains("Gate shadow:"),
        "expected shadow diagnostic in plan stderr:\n{}",
        p1.stderr
    );
    let (_, h1, actions1) = parse_plan_actions(&p1);
    let mut saw_record_diag = false;
    for (step, action) in &actions1 {
        if action == "run" || action == "part" {
            if step == "docs-site-axe" {
                record_step(&workspace, &records, &h1, step, "pass");
            } else {
                let rec = record_step_raw(&workspace, &records, &h1, step, "pass");
                assert_eq!(
                    rec.code, 0,
                    "shadow error must not fail green record: {}",
                    rec.stderr
                );
                if rec.stderr.contains("Gate shadow:") {
                    saw_record_diag = true;
                }
            }
        }
    }
    assert!(saw_record_diag, "expected shadow diagnostic during record");
    close_run(&workspace, &records, &h1);
    let v1 = verify(&workspace, &records, &h1, "t2");
    assert_eq!(v1.code, 0, "green verify must still pass: {}", v1.stderr);

    // 2. Red run still fails verify despite shadow error (never masks red).
    workspace.write("README.md", b"# Second commit\n");
    commit_all(
        &workspace,
        "Second commit for red verdict under shadow error",
    );
    let p2 = plan_raw(&workspace, &records, "CI=", &["--form", "t2"]);
    assert_eq!(p2.code, 0, "{}", p2.stderr);
    let (_, h2, _) = parse_plan_actions(&p2);
    let rec_red = record_step_raw(&workspace, &records, &h2, "lint", "fail");
    assert_eq!(rec_red.code, 0, "{}", rec_red.stderr);
    assert!(
        rec_red.stderr.contains("Gate shadow:"),
        "expected shadow diagnostic on red record:\n{}",
        rec_red.stderr
    );
    close_run(&workspace, &records, &h2);
    let v2 = verify(&workspace, &records, &h2, "t2");
    assert_eq!(
        v2.code, 1,
        "shadow error must never mask a red gate verdict"
    );
}

/// K1 (`R3`, #4346): Re-planning an already-recorded commit `h1` with a
/// narrower form (`quick` or `quick --full`) must preserve `fail` and unclosed
/// barriers on `h1` rather than overwriting them with `not-run` and allowing
/// descendant `h2` (`all`) to walk past `h1` and resurrect `h0`'s older green.
#[test]
fn same_head_narrower_replan_preserves_fail_and_unclosed_barriers() {
    // Case A: h0(All: perf=pass, closed) -> h1(All: perf=fail, closed) -> h1(Quick, closed) -> h2(All)
    {
        let (workspace, _folder, records) = gated_repository(&[]);

        let p0 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
        assert_eq!(p0.code, 0, "{}", p0.stderr);
        let (_, h0, a0) = parse_plan_actions(&p0);
        record_all_planned(&workspace, &records, &h0, &a0, &[]);

        workspace.write("docs/note-1.md", b"# Note 1\n");
        commit_all(&workspace, "Doc edit for h1");
        let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "all", "--full"]);
        assert_eq!(p1.code, 0, "{}", p1.stderr);
        let (_, h1, a1) = parse_plan_actions(&p1);
        record_all_planned(&workspace, &records, &h1, &a1, &["perf"]);

        // Re-plan h1 with narrower Form::Quick (which does not run `perf`) and close it.
        let p1_q = plan_raw(&workspace, &records, "CI=", &["--form", "quick"]);
        assert_eq!(p1_q.code, 0, "{}", p1_q.stderr);
        let (_, _, a1_q) = parse_plan_actions(&p1_q);
        let quick_only: BTreeMap<String, String> = a1_q
            .into_iter()
            .filter(|(step, _)| step == "lint")
            .collect();
        record_all_planned(&workspace, &records, &h1, &quick_only, &[]);

        workspace.write("docs/note-2.md", b"# Note 2\n");
        commit_all(&workspace, "Doc edit for h2");
        let p2 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
        assert_eq!(p2.code, 0, "{}", p2.stderr);
        let (_, _, a2) = parse_plan_actions(&p2);
        assert_eq!(
            a2.get("perf").map(String::as_str),
            Some("run"),
            "perf must rerun on h2 after h1 recorded perf=fail then replanned quick: {a2:?}"
        );
    }

    // Case B: h0(All: perf=pass, closed) -> h1(All: unclosed) -> h1(Quick --full, closed) -> h2(All)
    {
        let (workspace, _folder, records) = gated_repository(&[]);

        let p0 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
        assert_eq!(p0.code, 0, "{}", p0.stderr);
        let (_, h0, a0) = parse_plan_actions(&p0);
        record_all_planned(&workspace, &records, &h0, &a0, &[]);

        workspace.write("docs/note-1.md", b"# Note 1\n");
        commit_all(&workspace, "Doc edit for h1 unclosed");
        let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "all", "--full"]);
        assert_eq!(p1.code, 0, "{}", p1.stderr);
        let (_, h1, _) = parse_plan_actions(&p1);
        // Leave h1 unclosed (perf never recorded).

        let p1_qf = plan_raw(&workspace, &records, "CI=", &["--form", "quick", "--full"]);
        assert_eq!(p1_qf.code, 0, "{}", p1_qf.stderr);
        let (_, _, a1_qf) = parse_plan_actions(&p1_qf);
        let quick_only: BTreeMap<String, String> = a1_qf
            .into_iter()
            .filter(|(step, _)| step == "lint")
            .collect();
        record_all_planned(&workspace, &records, &h1, &quick_only, &[]);

        workspace.write("docs/note-2.md", b"# Note 2\n");
        commit_all(&workspace, "Doc edit for h2 after unclosed h1");
        let p2 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
        assert_eq!(p2.code, 0, "{}", p2.stderr);
        let (_, _, a2) = parse_plan_actions(&p2);
        assert_eq!(
            a2.get("perf").map(String::as_str),
            Some("run"),
            "perf must rerun on h2 after unclosed h1 was replanned quick --full: {a2:?}"
        );
    }
}

/// K2 (`R3`, #4346): When a closed legacy `<h0>.tsv` and a tampered
/// `<h0>--<host_tag>.tsv` coexist on the same ancestor `h0`, descendant `h1`
/// must fail closed and rerun instead of reusing the legacy record.
#[test]
fn same_distance_unreadable_record_blocks_reuse_of_sibling_legacy_record() {
    let (workspace, _folder, records) = gated_repository(&[]);

    let p0 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(p0.code, 0, "{}", p0.stderr);
    let (_, h0, a0) = parse_plan_actions(&p0);
    let tag = value(&p0, "host.tag");
    record_all_planned(&workspace, &records, &h0, &a0, &[]);

    let keyed_file = records.join(format!("{h0}--{tag}.tsv"));
    let legacy_file = records.join(format!("{h0}.tsv"));
    std::fs::copy(&keyed_file, &legacy_file).unwrap();
    // Tamper the keyed record so its signature fails verification.
    let mut tampered = std::fs::read_to_string(&keyed_file).unwrap();
    tampered.push_str("perf\tpass\t0000\t0000\t0\tmerge\tdeadbeef\n");
    std::fs::write(&keyed_file, tampered).unwrap();

    workspace.write("docs/sibling-tamper.md", b"# Tamper test\n");
    commit_all(&workspace, "Doc edit after tampered sibling");
    let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(p1.code, 0, "{}", p1.stderr);
    let (_, _, a1) = parse_plan_actions(&p1);
    assert_eq!(
        a1.get("perf").map(String::as_str),
        Some("run"),
        "tampered same-host record must block reuse of sibling legacy record: {a1:?}"
    );
}

/// K3 (`R3`, #4346): `xtask gate verify` must reject carried units whose
/// origin record lacks the signed `closed\tcomplete` marker.
#[test]
fn verify_rejects_carried_unit_whose_origin_record_is_unclosed() {
    let (workspace, _folder, records) = gated_repository(&[]);

    let p0 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(p0.code, 0, "{}", p0.stderr);
    let (_, h0, a0) = parse_plan_actions(&p0);
    let tag = value(&p0, "host.tag");
    record_all_planned(&workspace, &records, &h0, &a0, &[]);

    workspace.write("docs/carry-origin-unclosed.md", b"# Carry\n");
    commit_all(&workspace, "Doc edit carrying perf from h0");
    let p1 = plan_raw(&workspace, &records, "CI=", &["--form", "all"]);
    assert_eq!(p1.code, 0, "{}", p1.stderr);
    let (_, h1, a1) = parse_plan_actions(&p1);
    assert_eq!(a1.get("perf").map(String::as_str), Some("reuse"));
    record_all_planned(&workspace, &records, &h1, &a1, &[]);

    // Strip `closed\tcomplete` from h0's record file.
    let h0_file = records.join(format!("{h0}--{tag}.tsv"));
    let original = std::fs::read_to_string(&h0_file).unwrap();
    let mut stripped = original
        .lines()
        .filter(|line| !line.starts_with("closed\t"))
        .collect::<Vec<_>>()
        .join("\n");
    stripped.push('\n');
    std::fs::write(&h0_file, stripped).unwrap();

    let verdict = verify(&workspace, &records, &h1, "all");
    assert_ne!(verdict.code, 0, "verify must fail when origin is unclosed");
    assert!(
        verdict.stderr.contains("is unclosed"),
        "expected 'is unclosed' in verify stderr, got:\n{}",
        verdict.stderr
    );
}

/// K5 (`R3`, #4346): `xtask gate close` must fail closed (non-zero exit) when
/// `<head>--<tag>.plan` is missing.
#[test]
fn gate_close_fails_closed_when_plan_file_is_missing() {
    let (workspace, _folder, records) = gated_repository(&[]);

    let p0 = plan_raw(&workspace, &records, "CI=", &["--form", "quick"]);
    assert_eq!(p0.code, 0, "{}", p0.stderr);
    let (_, h0, _) = parse_plan_actions(&p0);
    let tag = value(&p0, "host.tag");
    std::fs::remove_file(records.join(format!("{h0}--{tag}.plan"))).unwrap();

    let close_out = workspace.xtask(&[
        "gate",
        "close",
        "--records",
        &records.to_string_lossy(),
        "--head",
        &h0,
    ]);
    assert_ne!(
        close_out.code, 0,
        "gate close must exit non-zero when plan file is missing:\nstdout:{}\nstderr:{}",
        close_out.stdout, close_out.stderr
    );
    assert!(
        close_out.stderr.contains("no plan for"),
        "expected missing-plan error message, got:\n{}",
        close_out.stderr
    );
}

/// X-42 (#4527): `gate_acquire_quiet_share_lock` and `xtask gate host-check`
/// retry up to 5 s when a transient `LOCK_SH` holds the lock with no `.holder`
/// record, fail immediately when `.holder` is present, and fail closed after
/// 5 s if contention persists.
#[test]
fn quiet_share_lock_backoff_retries_transient_lock_sh_and_fails_fast_on_holder() {
    use std::io::BufRead as _;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let gate_host = repo_root.join("ci/gate-host.sh");
    let dir = tempfile::tempdir().unwrap();
    let lock_path = dir.path().join("goodfetch-bench-host.lock");
    let holder_path = dir.path().join("goodfetch-bench-host.lock.holder");
    std::fs::write(&lock_path, "").unwrap();

    let spawn_locker = |mode: &str, hold_us: u64| {
        let mut child = Command::new("perl")
            .args([
                "-MFcntl=:flock",
                "-MTime::HiRes=usleep",
                "-e",
                &format!(
                    "open(my $fh, '+<', $ARGV[0]) or die $!; flock($fh, {mode}) or die $!; $| = 1; print \"LOCKED\\n\"; usleep({hold_us});"
                ),
            ])
            .arg(&lock_path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn perl locker");
        let mut ready = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "LOCKED");
        child
    };

    let run_shell_acquire = || {
        Command::new("bash")
            .args([
                "-euo",
                "pipefail",
                "-c",
                &format!(
                    "source '{}'\ngate_acquire_quiet_share_lock test-owner '{}'\ngate_release_quiet_share_lock\n",
                    gate_host.display(),
                    dir.path().display()
                ),
            ])
            .env("GOODFETCH_QUIET_SHARE_LOCK", &lock_path)
            .env_remove("GOODFETCH_QUIET_SHARE_LOCK_HELD")
            .output()
            .unwrap()
    };

    // 1. Transient LOCK_SH for 0.5 s with no .holder -> succeeds after backoff.
    let mut transient = spawn_locker("LOCK_SH", 500_000);
    let ok = run_shell_acquire();
    let _ = transient.wait();
    assert!(
        ok.status.success(),
        "transient LOCK_SH without .holder should succeed:\nstderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 2. Active LOCK_EX with .holder -> fails immediately (< 2 s) naming holder.
    std::fs::write(&holder_path, "pid=4242 owner=bench-strict-exclusive\n").unwrap();
    let mut active = spawn_locker("LOCK_EX", 15_000_000);
    let start_active = Instant::now();
    let fast_fail = run_shell_acquire();
    let elapsed_active = start_active.elapsed();
    let _ = active.kill();
    let _ = active.wait();
    let _ = std::fs::remove_file(&holder_path);
    assert!(
        !fast_fail.status.success(),
        "active holder must fail closed"
    );
    assert!(
        elapsed_active < Duration::from_secs(2),
        "active holder must fail immediately, took {elapsed_active:?}"
    );
    assert!(
        String::from_utf8_lossy(&fast_fail.stderr).contains("bench-strict-exclusive"),
        "expected holder name in stderr: {}",
        String::from_utf8_lossy(&fast_fail.stderr)
    );

    // 3. Persistent LOCK_SH (> 5 s) with no .holder -> fails closed after ~5 s.
    let mut persistent = spawn_locker("LOCK_SH", 15_000_000);
    let start_persist = Instant::now();
    let timed_out = run_shell_acquire();
    let elapsed_persist = start_persist.elapsed();
    let _ = persistent.kill();
    let _ = persistent.wait();
    assert!(
        !timed_out.status.success(),
        "persistent LOCK_SH (> 5 s) must fail closed"
    );
    assert!(
        elapsed_persist >= Duration::from_millis(4_500),
        "expected ~5 s backoff before failing closed, took {elapsed_persist:?}"
    );
    assert!(
        String::from_utf8_lossy(&timed_out.stderr).contains("unknown holder"),
        "expected unknown holder in stderr: {}",
        String::from_utf8_lossy(&timed_out.stderr)
    );
}
