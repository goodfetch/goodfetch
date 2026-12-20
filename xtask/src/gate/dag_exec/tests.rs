//! Unit tests for `gate::dag_exec` argument builders, env filters, and
//! non-Rust JUnit cleanup semantics.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use super::super::dag::{
    DagNode, KeyValues, NonRustScope, ResourceDemand, StepAction, StepExecutionRequest, TokenPool,
};
use super::super::steps::{Form, Kind, Stage};
use super::super::subblock_key::StressTier;
use super::args::{
    ChunkedPaths, QuickNonRustRecordScope, append_prebuilt_nextest_env, build_fresh_non_rust_args,
    build_non_rust_extra_env, build_quick_partial_args, build_stress_select_args,
    is_fallback_gate_variable, quick_non_rust_record_scope, resolve_stress_saved_dir,
    sanitize_non_rust_just_args, shuffled_all_fallback_packages, standard_step_args,
    standard_step_env,
};
use super::process::{ActiveProcessGroups, resolve_windows_just_in_path};
use super::{ProcessStepExecutor, RunMode, T2SelectionFlags, needs_docs_site_build};
use crate::runners::Runner;

fn write_metadata_dir(
    dir: &std::path::Path,
    head: Option<&str>,
    profile: Option<&str>,
    cargo_profile: Option<&str>,
) {
    std::fs::write(dir.join("binaries-metadata.json"), "{}").unwrap();
    std::fs::write(dir.join("cargo-metadata.json"), "{}").unwrap();
    if let Some(h) = head {
        std::fs::write(dir.join("head.txt"), format!("{h}\n")).unwrap();
    }
    if let Some(p) = profile {
        std::fs::write(dir.join("profile.txt"), format!("{p}\n")).unwrap();
    }
    if let Some(cp) = cargo_profile {
        std::fs::write(dir.join("cargo-profile.txt"), format!("{cp}\n")).unwrap();
    }
}

#[test]
fn append_prebuilt_nextest_env_rejects_stale_or_unstamped_head() {
    let dir = tempfile::tempdir().unwrap();
    let head_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let head_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // Stamped with commit A, queried on commit B -> refused.
    write_metadata_dir(dir.path(), Some(head_a), Some("ci"), Some("test"));
    let mut env = Vec::new();
    append_prebuilt_nextest_env(dir.path(), Some(head_b), Some("ci"), &mut env);
    assert!(
        env.is_empty(),
        "stale commit-A metadata must not be exported on commit B: {env:?}"
    );

    // Unstamped (no head.txt) -> refused.
    std::fs::remove_file(dir.path().join("head.txt")).unwrap();
    append_prebuilt_nextest_env(dir.path(), Some(head_a), Some("ci"), &mut env);
    assert!(
        env.is_empty(),
        "unstamped metadata without head.txt must be refused: {env:?}"
    );
}

#[test]
fn append_prebuilt_nextest_env_enforces_profile_and_exports_cargo_profile() {
    let dir = tempfile::tempdir().unwrap();
    let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    // Built for `t2`, requested for `ci` (stress) -> refused.
    write_metadata_dir(dir.path(), Some(head), Some("t2"), Some("test"));
    let mut env = Vec::new();
    append_prebuilt_nextest_env(dir.path(), Some(head), Some("ci"), &mut env);
    assert!(
        env.is_empty(),
        "t2-profile metadata must not be exported for stress (--profile ci): {env:?}"
    );

    // Built for `t2`, requested for `t2` -> accepted with cargo-profile exported.
    append_prebuilt_nextest_env(dir.path(), Some(head), Some("t2"), &mut env);
    assert!(
        env.iter()
            .any(|(k, _)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA"),
        "matching head and profile must export binaries metadata: {env:?}"
    );
    assert!(
        env.iter()
            .any(|(k, v)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE" && v == "test"),
        "cargo-profile.txt must be exported as GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_PROFILE: {env:?}"
    );

    // Built for `ci`, requested for `t2` -> accepted (ci is a superset).
    let dir_ci = tempfile::tempdir().unwrap();
    write_metadata_dir(dir_ci.path(), Some(head), Some("ci"), Some("test"));
    let mut env_ci = Vec::new();
    append_prebuilt_nextest_env(dir_ci.path(), Some(head), Some("t2"), &mut env_ci);
    assert!(
        env_ci
            .iter()
            .any(|(k, v)| k == "GOODFETCH_GATE_RUNTIME_NEXTEST_LISTING_PROFILE" && v == "ci"),
        "ci-profile metadata must be reusable for t2: {env_ci:?}"
    );
}

#[test]
fn smoke_journeys_standard_step_skips_docs_samples_check() {
    let t2_env = standard_step_env(
        Form::T2,
        "smoke-journeys",
        Some("target/gate-evidence/002-smoke-journeys"),
        Some("target/t2-smoke-evidence"),
    );
    assert!(t2_env.contains(&(
        "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
        "1".to_owned(),
    )));
    assert!(t2_env.contains(&("GOODFETCH_TEST_KEEP_GOING".to_owned(), "1".to_owned())));
    assert!(t2_env.contains(&(
        "GOODFETCH_T2_SMOKE_EVIDENCE".to_owned(),
        "target/t2-smoke-evidence".to_owned(),
    )));

    let all_env = standard_step_env(
        Form::All,
        "smoke-journeys",
        Some("target/gate-evidence/001-smoke-journeys"),
        None,
    );
    assert!(all_env.contains(&(
        "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK".to_owned(),
        "1".to_owned(),
    )));
    assert!(
        !all_env
            .iter()
            .any(|(k, _)| k == "GOODFETCH_TEST_KEEP_GOING")
    );

    let other_env = standard_step_env(Form::T2, "lint", None, None);
    assert!(
        !other_env
            .iter()
            .any(|(k, _)| k == "GOODFETCH_GATE_RUNTIME_SKIP_DOCS_SAMPLES_CHECK")
    );
}

#[test]
fn t2_selection_flags_append_runner_scoped_env() {
    let flags = T2SelectionFlags {
        vitest_t2_tags_filter: Some("hermetic".to_owned()),
        t2_playwright: false,
        pytest_t2_attached: false,
        mcp_conformance_t2: false,
        t2_docker_sinks: false,
        rust_browser_canary: false,
    };
    let mut vitest_env = Vec::new();
    flags.append_t2_env(Some(Runner::Vitest), &mut vitest_env);
    assert_eq!(
        vitest_env,
        vec![
            (
                "GOODFETCH_VITEST_T2_TAGS_FILTER".to_owned(),
                "hermetic".to_owned()
            ),
            (
                "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                "1".to_owned()
            ),
        ]
    );
    let mut playwright_env = Vec::new();
    flags.append_t2_env(Some(Runner::Playwright), &mut playwright_env);
    assert_eq!(
        playwright_env,
        vec![("GOODFETCH_T2_SKIP_PLAYWRIGHT".to_owned(), "1".to_owned())]
    );
    let mut pytest_env = Vec::new();
    flags.append_t2_env(Some(Runner::Pytest), &mut pytest_env);
    assert_eq!(
        pytest_env,
        vec![
            (
                "GOODFETCH_T2_SKIP_PYTEST_ATTACHED".to_owned(),
                "1".to_owned()
            ),
            (
                "GOODFETCH_T2_SKIP_MCP_CONFORMANCE".to_owned(),
                "1".to_owned()
            ),
        ]
    );
    let default_flags = T2SelectionFlags::default();
    assert!(
        default_flags.t2_docker_sinks && default_flags.rust_browser_canary,
        "conservative default must fail closed for C4 suites"
    );
    let mut all_env = Vec::new();
    default_flags.append_t2_env(None, &mut all_env);
    assert!(
        all_env.is_empty(),
        "conservative default must emit no skip flags: {all_env:?}"
    );
}

#[test]
fn unowned_non_rust_args_strip_packages_to_preserve_unowned_tests() {
    // L-03 fallback appends `:unowned` without duplicating.
    let fallback = shuffled_all_fallback_packages(vec!["sdks/ts/collie".to_owned()]);
    assert_eq!(
        fallback,
        vec![
            "sdks/ts/collie".to_owned(),
            crate::affected::UNOWNED.to_owned()
        ]
    );
    assert_eq!(shuffled_all_fallback_packages(fallback.clone()), fallback);

    // NonRustSubExecutor::execute sanitizer strips trailing args when any unowned sentinel is present.
    assert_eq!(
        sanitize_non_rust_just_args(&[
            "test".to_owned(),
            "t2".to_owned(),
            "--vitest-only".to_owned(),
            "sdks/ts/collie".to_owned(),
            ":unowned".to_owned(),
        ]),
        vec!["test", "t2", "--vitest-only"]
    );
    assert_eq!(
        sanitize_non_rust_just_args(&[
            "test".to_owned(),
            "t2".to_owned(),
            "--pytest-only".to_owned(),
            "::unowned".to_owned(),
        ]),
        vec!["test", "t2", "--pytest-only"]
    );
    assert_eq!(
        sanitize_non_rust_just_args(&[
            "test".to_owned(),
            "t2".to_owned(),
            "--playwright-only".to_owned(),
            "website".to_owned(),
        ]),
        vec!["test", "t2", "--playwright-only", "website"]
    );

    // run_fresh_non_rust_packages drops explicit args & returns None slice whenever None (unowned) is included.
    assert_eq!(
        build_fresh_non_rust_args("t2", Runner::Vitest, &[None]),
        (
            vec![
                "test".to_owned(),
                "t2".to_owned(),
                "--vitest-only".to_owned()
            ],
            None
        )
    );
    assert_eq!(
        build_fresh_non_rust_args(
            "t2",
            Runner::Pytest,
            &[Some("sdks/python/collie".to_owned()), None]
        ),
        (
            vec![
                "test".to_owned(),
                "t2".to_owned(),
                "--pytest-only".to_owned()
            ],
            None
        )
    );
    assert_eq!(
        build_fresh_non_rust_args(
            "pre-merge",
            Runner::Vitest,
            &[Some("sdks/ts/collie".to_owned())]
        ),
        (
            vec![
                "test".to_owned(),
                "pre-merge".to_owned(),
                "--vitest-only".to_owned(),
                "sdks/ts/collie".to_owned(),
            ],
            Some(vec!["sdks/ts/collie".to_owned()])
        )
    );
}

#[test]
fn quick_partial_args_handle_unowned_without_crashing_nextest() {
    // Only `:unowned` / `::unowned` -> `--non-rust-only` so reused Rust crates are not re-run
    // and all vitest+pytest (including unowned) run via `--shuffled-all`.
    assert_eq!(
        build_quick_partial_args(&[":unowned".to_owned()]),
        vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
    );
    assert_eq!(
        build_quick_partial_args(&["-".to_owned(), "::unowned".to_owned()]),
        vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
    );
    // Concrete crate + `:unowned` -> strips `:unowned` (never crashes nextest with package(=:unowned))
    // while `--shuffled-all` still runs all vitest+pytest including unowned.
    assert_eq!(
        build_quick_partial_args(&["goodfetch-core".to_owned(), ":unowned".to_owned()]),
        vec!["test", "quick", "--shuffled-all", "goodfetch-core"]
    );
    assert_eq!(
        build_quick_partial_args(&["goodfetch-core".to_owned(), "xtask".to_owned()]),
        vec!["test", "quick", "--shuffled-all", "goodfetch-core", "xtask"]
    );
}

#[test]
fn quick_shuffled_all_splits_single_concrete_non_rust_package() {
    let single_ts = vec!["sdks/typescript/collie".to_owned()];
    let shuffled_args =
        build_quick_partial_args(&["sdks/typescript/collie".to_owned(), ":unowned".to_owned()]);
    // Single concrete package under `--shuffled-all` (with or without `:unowned`)
    // must return `SplitAll` so full-workspace XML is split per owning package.
    assert_eq!(
        quick_non_rust_record_scope(
            &single_ts,
            &shuffled_args,
            &["sdks/typescript/collie".to_owned(), ":unowned".to_owned()],
        ),
        QuickNonRustRecordScope::SplitAll
    );
    assert_eq!(
        quick_non_rust_record_scope(&single_ts, &shuffled_args, &single_ts),
        QuickNonRustRecordScope::SplitAll
    );
    // Only `:unowned` remaining still records via split (`SplitAll`).
    assert_eq!(
        quick_non_rust_record_scope(
            &[],
            &build_quick_partial_args(&[":unowned".to_owned()]),
            &[":unowned".to_owned()],
        ),
        QuickNonRustRecordScope::SplitAll
    );
    // No missing non-Rust packages and no `:unowned` -> skip recording.
    assert_eq!(
        quick_non_rust_record_scope(
            &[],
            &build_quick_partial_args(&["goodfetch-core".to_owned()]),
            &["goodfetch-core".to_owned()],
        ),
        QuickNonRustRecordScope::Skip
    );
    // Without `--shuffled-all` and without `:unowned`, single-package shortcut stays intact.
    let scoped_args = vec![
        "test".to_owned(),
        "quick".to_owned(),
        "sdks/typescript/collie".to_owned(),
    ];
    assert_eq!(
        quick_non_rust_record_scope(&single_ts, &scoped_args, &single_ts),
        QuickNonRustRecordScope::Scoped(single_ts.as_slice())
    );
}

#[test]
fn stress_saved_dir_and_select_args_match_test_just() {
    let dir = tempfile::tempdir().expect("tempdir");
    let abs_target = std::env::temp_dir().join("gf-target");
    assert_eq!(
        resolve_stress_saved_dir(dir.path(), Some(abs_target.as_os_str())),
        abs_target.join("stress-listings")
    );
    assert_eq!(
        resolve_stress_saved_dir(dir.path(), Some(std::ffi::OsStr::new("custom-target"))),
        dir.path().join("custom-target").join("stress-listings")
    );
    assert_eq!(
        resolve_stress_saved_dir(dir.path(), None),
        dir.path().join("target").join("stress-listings")
    );

    let earned_file = dir.path().join("head.earned");
    std::fs::write(&earned_file, "ok\n").expect("write earned");
    let node = DagNode {
        name: "stress".to_owned(),
        kind: Kind::Step,
        stage: Stage::T2Integration,
        just: vec!["stress".to_owned()],
        depends_on: Vec::new(),
        skip_if_failed: Vec::new(),
        pre_skipped_reason: None,
        env_overrides: Vec::new(),
        junit_path: None,
        demand: ResourceDemand {
            cpu_tokens: 1,
            memory_gib_tokens: 1,
            exclusive: None,
        },
    };
    let request = StepExecutionRequest {
        node,
        action: StepAction::Part,
        members: vec!["xtask".to_owned()],
        all_plan_members: vec!["xtask".to_owned()],
        plan_members_raw: Some("xtask".to_owned()),
        previous: "1111111".to_owned(),
        planned_head: "head".to_owned(),
        earned_file: Some("head.earned".to_owned()),
        perf_base: None,
        scope: None,
    };
    let saved = Path::new("/var/tmp/gf-target/stress-listings");
    let args = build_stress_select_args(
        "aaaaaaa",
        StressTier::T2,
        saved,
        &request,
        dir.path().to_str().expect("utf8 path"),
    );
    assert_eq!(
        args,
        vec![
            "stress",
            "select",
            "--base",
            "aaaaaaa",
            "--tier",
            "t2",
            "--saved",
            "/var/tmp/gf-target/stress-listings",
            "--cargo-profile",
            "test",
            "--within",
            "xtask",
            "--since",
            "1111111",
            "--earned",
            earned_file.to_str().expect("utf8 earned"),
        ]
    );

    // Also verify `standard_step_args` for quick Part never emits `:unowned` verbatim.
    let mut quick_req = request;
    quick_req.node.name = "quick".to_owned();
    quick_req.members = vec![":unowned".to_owned()];
    assert_eq!(
        standard_step_args(&quick_req, ""),
        vec!["test", "quick", "--shuffled-all", "--non-rust-only"]
    );
    quick_req.members = vec!["goodfetch-core".to_owned(), ":unowned".to_owned()];
    assert_eq!(
        standard_step_args(&quick_req, ""),
        vec!["test", "quick", "--shuffled-all", "goodfetch-core"]
    );
}

#[test]
fn build_non_rust_extra_env_emits_explicit_docs_site_prebuilt_zero_when_false() {
    let dir = tempfile::tempdir().expect("tempdir");
    let step_evidence_dirs = Arc::new(Mutex::new(Vec::new()));
    let paths = ChunkedPaths {
        t2_junit_dir: dir.path(),
        t2_refs_dir: dir.path(),
        t2_metadata_dir: dir.path(),
        docs_counts_dir: dir.path(),
        docs_run_id: "run-1",
        quarantine_file: dir.path(),
        tools_manifest: dir.path(),
        step_evidence_dirs: &step_evidence_dirs,
    };

    let env_false = build_non_rust_extra_env(&[], &paths, false);
    assert!(
        env_false.contains(&("GOODFETCH_DOCS_SITE_PREBUILT".to_owned(), "0".to_owned())),
        "build_non_rust_extra_env(..., false) must explicitly emit GOODFETCH_DOCS_SITE_PREBUILT=0: {env_false:?}"
    );
    let env_true = build_non_rust_extra_env(&[], &paths, true);
    assert!(
        env_true.contains(&("GOODFETCH_DOCS_SITE_PREBUILT".to_owned(), "1".to_owned())),
        "build_non_rust_extra_env(..., true) must emit GOODFETCH_DOCS_SITE_PREBUILT=1: {env_true:?}"
    );
}

fn test_process_executor(root: PathBuf) -> ProcessStepExecutor {
    ProcessStepExecutor {
        records: root.join("records").display().to_string(),
        root,
        form: Form::T2,
        run_mode: RunMode::Unplanned,
        layer: "local".to_owned(),
        planned_head: "deadbeef".to_owned(),
        host_tag: None,
        fail_fast: false,
        observe_t2: false,
        cache_env: crate::environment::GateCacheEnv::default(),
        t2_chunk_size: 4,
        budget_cores: 4,
        budget_memory_gib: 16,
        timing_file: None,
        min_free_gb: 0,
        xtask_bin: None,
        active_groups: Arc::new(ActiveProcessGroups::new()),
        output_lock: Arc::new(Mutex::new(())),
        shared_pool: Arc::new(Mutex::new(TokenPool::new(4, 16))),
        evidence_seq: Arc::new(AtomicUsize::new(0)),
        dirty_worktree_halted: Arc::new(Mutex::new(None)),
        t2_smoke_evidence: Arc::new(Mutex::new(None)),
        docs_site_build_reused: true,
        t2_flags: T2SelectionFlags::default(),
        stress_tier: None,
        head_oid: None,
        subblock: Arc::new(Mutex::new(None)),
    }
}

#[test]
fn run_non_rust_dag_preserves_docs_playwright_junits_while_removing_stale_runner_xmls() {
    let dir = tempfile::tempdir().expect("tempdir");
    let junit_dir = dir.path().join("target/junit");
    std::fs::create_dir_all(&junit_dir).expect("create junit dir");
    for name in [
        "playwright-docs-axe.xml",
        "playwright-docs-links.xml",
        "vitest.xml",
        "pytest.xml",
    ] {
        std::fs::write(junit_dir.join(name), "<testsuite/>").expect("write junit xml");
    }
    std::fs::write(dir.path().join("target/non-junit-failure.txt"), "stale")
        .expect("write stale marker");

    let exec = test_process_executor(dir.path().to_path_buf());
    let step_evidence_dirs = Arc::new(Mutex::new(Vec::new()));
    let paths = ChunkedPaths {
        t2_junit_dir: dir.path(),
        t2_refs_dir: dir.path(),
        t2_metadata_dir: dir.path(),
        docs_counts_dir: dir.path(),
        docs_run_id: "run-1",
        quarantine_file: dir.path(),
        tools_manifest: dir.path(),
        step_evidence_dirs: &step_evidence_dirs,
    };
    let empty_scope = NonRustScope::Members {
        vitest: Vec::new(),
        playwright: Vec::new(),
        pytest: Vec::new(),
    };

    let outcome = exec
        .run_non_rust_dag(
            "t2-suite",
            "t2",
            &empty_scope,
            &[],
            true,
            ResourceDemand {
                cpu_tokens: 1,
                memory_gib_tokens: 1,
                exclusive: None,
            },
            true,
            true,
            &paths,
            Arc::new(Mutex::new(Vec::new())),
            Arc::new(AtomicUsize::new(0)),
        )
        .expect("run_non_rust_dag");
    assert_eq!(outcome.status, 0);

    assert!(junit_dir.join("playwright-docs-axe.xml").is_file());
    assert!(junit_dir.join("playwright-docs-links.xml").is_file());
    assert!(!junit_dir.join("vitest.xml").exists());
    assert!(!junit_dir.join("pytest.xml").exists());
    assert!(!dir.path().join("target/non-junit-failure.txt").exists());

    // Re-seed stale runner XMLs and confirm `clear_evidence("t2-suite")`
    // shares the same sibling-XML guard.
    std::fs::write(junit_dir.join("vitest.xml"), "<testsuite/>").expect("write vitest.xml");
    exec.clear_evidence("t2-suite");
    assert!(junit_dir.join("playwright-docs-axe.xml").is_file());
    assert!(junit_dir.join("playwright-docs-links.xml").is_file());
    assert!(!junit_dir.join("vitest.xml").exists());
}

#[test]
fn fallback_gate_variable_filter_includes_proptest_cases() {
    assert!(is_fallback_gate_variable("PROPTEST_CASES"));
    assert!(is_fallback_gate_variable("CI"));
    assert!(is_fallback_gate_variable("GOODFETCH_FOO"));
    assert!(!is_fallback_gate_variable("GOODFETCH_GATE_RUNTIME_FOO"));
    assert!(!is_fallback_gate_variable("HOME"));
}

fn stub_dag_node(name: &str) -> DagNode {
    DagNode {
        name: name.to_owned(),
        kind: Kind::Step,
        stage: Stage::T2Integration,
        just: vec![name.to_owned()],
        depends_on: Vec::new(),
        skip_if_failed: Vec::new(),
        pre_skipped_reason: None,
        env_overrides: Vec::new(),
        junit_path: None,
        demand: ResourceDemand {
            cpu_tokens: 1,
            memory_gib_tokens: 1,
            exclusive: None,
        },
    }
}

#[test]
fn needs_docs_site_build_matches_active_docs_consumers_only() {
    let nodes = vec![
        stub_dag_node("lint"),
        stub_dag_node("docs-site-build"),
        stub_dag_node("docs-site-axe"),
        stub_dag_node("t2-suite"),
    ];

    // Active docs-site-axe (run) requires pre-materializing docs-site-build.
    let plan_axe_runs = KeyValues::parse(
        "docs-site-build.action=reuse\ndocs-site-axe.action=run\nt2-suite.action=reuse\n",
    );
    assert!(needs_docs_site_build(&nodes, None, Some(&plan_axe_runs)));
    assert!(needs_docs_site_build(
        &nodes,
        Some("docs-site-axe"),
        Some(&plan_axe_runs)
    ));

    // Active t2-suite (part) requires pre-materializing docs-site-build.
    let plan_t2_part = KeyValues::parse(
        "docs-site-build.action=reuse\ndocs-site-axe.action=reuse\nt2-suite.action=part\n",
    );
    assert!(needs_docs_site_build(&nodes, None, Some(&plan_t2_part)));

    // `--only lint` does not need docs-site-build even when docs-site-axe would run.
    assert!(!needs_docs_site_build(
        &nodes,
        Some("lint"),
        Some(&plan_axe_runs)
    ));

    // All consumers reused/skipped -> no pre-materialization needed.
    let plan_all_reused = KeyValues::parse(
        "docs-site-build.action=reuse\ndocs-site-axe.action=reuse\nt2-suite.action=covered\n",
    );
    assert!(!needs_docs_site_build(&nodes, None, Some(&plan_all_reused)));

    // Unplanned run (no plan) with consumer present -> true; without consumers -> false.
    assert!(needs_docs_site_build(&nodes, None, None));
    assert!(!needs_docs_site_build(&[stub_dag_node("lint")], None, None));
}

#[test]
fn resolve_windows_just_in_path_respects_path_order_for_cmd_and_exe() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stand_in = dir.path().join("stand-in");
    let host_bin = dir.path().join("host-bin");
    let both = dir.path().join("both");
    std::fs::create_dir_all(&stand_in).unwrap();
    std::fs::create_dir_all(&host_bin).unwrap();
    std::fs::create_dir_all(&both).unwrap();
    std::fs::write(stand_in.join("just"), "#!/usr/bin/env bash\n").unwrap();
    std::fs::write(stand_in.join("just.cmd"), "@echo off\r\n").unwrap();
    std::fs::write(host_bin.join("just.exe"), b"exe").unwrap();
    std::fs::write(both.join("just.exe"), b"exe").unwrap();
    std::fs::write(both.join("just.cmd"), "@echo off\r\n").unwrap();

    // Earlier directory's `just.cmd` beats a later directory's `just.exe`.
    let stand_in_first = std::env::join_paths([&stand_in, &host_bin]).unwrap();
    assert_eq!(
        resolve_windows_just_in_path(&stand_in_first),
        Some(stand_in.join("just.cmd"))
    );

    // Earlier directory's `just.exe` beats a later directory's `just.cmd`.
    let host_first = std::env::join_paths([&host_bin, &stand_in]).unwrap();
    assert_eq!(
        resolve_windows_just_in_path(&host_first),
        Some(host_bin.join("just.exe"))
    );

    // Within one directory, `just.exe` takes precedence over `just.cmd`.
    let both_only = std::env::join_paths([&both]).unwrap();
    assert_eq!(
        resolve_windows_just_in_path(&both_only),
        Some(both.join("just.exe"))
    );

    // Empty PATH yields None (caller falls back to `just`).
    let empty_dir = dir.path().join("empty");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let empty_path = std::env::join_paths([&empty_dir]).unwrap();
    assert_eq!(resolve_windows_just_in_path(&empty_path), None);
}

#[test]
fn resolve_windows_just_in_path_skips_empty_segments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stand_in = dir.path().join("stand-in");
    std::fs::create_dir_all(&stand_in).unwrap();
    std::fs::write(stand_in.join("just.cmd"), "@echo off\r\n").unwrap();

    // Completely empty PATH and empty-only segments resolve to None rather than CWD.
    assert_eq!(resolve_windows_just_in_path(std::ffi::OsStr::new("")), None);
    let empty_only = std::env::join_paths([Path::new(""), Path::new("")]).unwrap();
    assert_eq!(resolve_windows_just_in_path(&empty_only), None);

    // Leading, doubled, and trailing empty segments are skipped in favor of real dirs.
    let with_empty =
        std::env::join_paths([Path::new(""), Path::new(""), &stand_in, Path::new("")]).unwrap();
    assert_eq!(
        resolve_windows_just_in_path(&with_empty),
        Some(stand_in.join("just.cmd"))
    );
}
