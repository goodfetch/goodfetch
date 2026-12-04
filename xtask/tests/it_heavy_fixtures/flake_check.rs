//! Integration tests for `xtask flake-check` (`just flake-check`) and
//! `xtask quarantine triage` (ADR 0064; spec #4186, issue 4204).

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use rstest::rstest;
use serde_json::Value;

use crate::common::workspace::Workspace;

/// Writes a stand-in executable on `PATH` for `program` (`cargo`, `pnpm`, or
/// `uv`) that fails on iterations listed in `fail_iterations` and passes on
/// all others, logging each invocation's seeds to `log_file`.
fn install_stand_in_runner(
    bin_dir: &Path,
    program: &str,
    fail_iterations: &[u32],
    log_file: &Path,
) -> PathBuf {
    std::fs::create_dir_all(bin_dir).unwrap();
    let fail_case = if fail_iterations.is_empty() {
        "__never__".to_owned()
    } else {
        fail_iterations
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join("|")
    };
    let script = format!(
        r#"#!/bin/sh
echo "iter=${{GOODFETCH_FLAKE_CHECK_ITERATION}}|order=${{GOODFETCH_ORDER_SEED}}|entropy=${{GOODFETCH_TEST_SEED}}|args=$*" >>"{log}"
case "${{GOODFETCH_FLAKE_CHECK_ITERATION}}" in
  {fail_case}) exit 1 ;;
  *) exit 0 ;;
esac
"#,
        log = log_file.display()
    );
    let path = bin_dir.join(program);
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[rstest]
#[case::nextest("nextest", "goodfetch-engine::it durable::test_case", "cargo")]
#[case::vitest("vitest", "sdk > connects cleanly", "pnpm")]
#[case::playwright("playwright", "e2e/page.spec.ts › page › loads", "pnpm")]
#[case::pytest("pytest", "tests/test_client.py::test_connect", "uv")]
fn flake_check_reports_deterministic_pass_fail_and_flaky_splits_without_touching_gate_records(
    #[case] runner: &str,
    #[case] test_id: &str,
    #[case] program: &str,
) {
    let workspace = Workspace::from_fixture("empty");
    let bin_dir = workspace.path().join("stand-in-bin");
    let log_file = workspace.path().join("runner.log");
    let gate_records = workspace.path().join("goodfetch-gate-runs");
    std::fs::create_dir_all(&gate_records).unwrap();

    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let path_os = std::ffi::OsStr::new(&path_env);
    let records_os = gate_records.as_os_str();
    let cargo_bin = bin_dir.join("cargo");
    let env_for = |cargo_override: bool| -> Vec<(&str, &std::ffi::OsStr)> {
        let mut vars = vec![("PATH", path_os), ("GOODFETCH_GATE_RECORDS", records_os)];
        if cargo_override {
            vars.push(("CARGO", cargo_bin.as_os_str()));
        }
        vars
    };

    // 1. Deterministic pass (5/5 passed, 0/5 failed).
    install_stand_in_runner(&bin_dir, program, &[], &log_file);
    let pass = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "1000",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(pass.code, 0, "{}", pass.stderr);
    let pass_json: Value = serde_json::from_str(&pass.stdout).unwrap();
    assert_eq!(pass_json["passed"], 5);
    assert_eq!(pass_json["failed"], 0);
    assert_eq!(pass_json["classification"], "deterministic-pass");
    assert_eq!(pass_json["repetitions"].as_array().unwrap().len(), 5);
    assert_eq!(pass_json["repetitions"][0]["order_seed"], 1001);
    assert_eq!(pass_json["repetitions"][4]["order_seed"], 1005);

    // 2. Flaky fixture (fails on runs 2 and 4 -> 3/5 passed, 2/5 failed).
    install_stand_in_runner(&bin_dir, program, &[2, 4], &log_file);
    let flaky = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "2000",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(flaky.code, 1, "{}", flaky.stderr);
    assert!(
        flaky.stdout.contains("3/5 passed, 2/5 failed [flaky]")
            && flaky.stdout.contains("order_seed=2002")
            && flaky.stdout.contains("quarantine-triage"),
        "{}",
        flaky.stdout
    );

    // 3. Deterministic fail (0/5 passed, 5/5 failed).
    install_stand_in_runner(&bin_dir, program, &[1, 2, 3, 4, 5], &log_file);
    let fail = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            runner,
            "--test",
            test_id,
            "--seed",
            "3000",
            "--json",
        ],
        &env_for(program == "cargo"),
    );
    assert_eq!(fail.code, 1, "{}", fail.stderr);
    let fail_json: Value = serde_json::from_str(&fail.stdout).unwrap();
    assert_eq!(fail_json["passed"], 0);
    assert_eq!(fail_json["failed"], 5);
    assert_eq!(fail_json["classification"], "deterministic-fail");

    // Verify `flake-check` never touches `goodfetch-gate-runs/`.
    let entries: Vec<_> = std::fs::read_dir(&gate_records).unwrap().collect();
    assert!(
        entries.is_empty(),
        "flake-check must never touch gate records: {entries:?}"
    );
    // Verify Playwright forwards `--shuffle=<seed>` (#4204).
    if runner == "playwright" {
        let log = std::fs::read_to_string(&log_file).unwrap();
        assert!(
            log.contains("--shuffle=1001"),
            "Playwright flake-check must pass --shuffle=<order_seed>: {log}"
        );
    }
}

#[test]
fn flake_check_masks_vitest_53bit_seed_and_forwards_nextest_profile_and_lazyfs_filter() {
    let workspace = Workspace::from_fixture("empty");
    let bin_dir = workspace.path().join("stand-in-bin");
    let log_file = workspace.path().join("args.log");
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let path_os = std::ffi::OsStr::new(&path_env);

    // 1. Vitest 64-bit seed is masked to 53 bits (`2^53 - 1`, matching vitest.config.ts).
    install_stand_in_runner(&bin_dir, "pnpm", &[], &log_file);
    let large_seed = (1_u64 << 60) + 41;
    let vitest = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            "vitest",
            "--test",
            "sdk > connects cleanly",
            "--count",
            "1",
            "--seed",
            &large_seed.to_string(),
        ],
        &[("PATH", path_os)],
    );
    assert_eq!(vitest.code, 0, "{}", vitest.stderr);
    let log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        log.contains("--sequence.seed=42"),
        "expected 53-bit masked Vitest seed 42, got: {log}"
    );

    // 2. Nextest forwards `--cargo-profile` and adds `--ignore-default-filter` for `lazyfs::`.
    std::fs::write(&log_file, "").unwrap();
    let cargo_bin = install_stand_in_runner(&bin_dir, "cargo", &[], &log_file);
    let nextest = workspace.xtask_with_env(
        &[
            "flake-check",
            "--runner",
            "nextest",
            "--test",
            "goodfetch-engine::it lazyfs::power_cut",
            "--count",
            "1",
            "--cargo-profile",
            "ci-test",
        ],
        &[("PATH", path_os), ("CARGO", cargo_bin.as_os_str())],
    );
    assert_eq!(nextest.code, 0, "{}", nextest.stderr);
    let nextest_log = std::fs::read_to_string(&log_file).unwrap();
    assert!(
        nextest_log.contains("--cargo-profile ci-test")
            && nextest_log.contains("--ignore-default-filter"),
        "expected --cargo-profile and --ignore-default-filter for lazyfs::, got: {nextest_log}"
    );
}

#[test]
fn quarantine_triage_emits_and_writes_valid_quarantine_toml_entry() {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("quarantine.toml", b"# Quarantine list\n");

    let printed = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--evidence",
        "3/5 passed, 2/5 failed (order_seeds=2001..2005)",
    ]);
    assert_eq!(printed.code, 0, "{}", printed.stderr);
    assert!(
        printed.stdout.contains("[[test]]")
            && printed.stdout.contains("runner = \"nextest\"")
            && printed
                .stdout
                .contains("id = \"goodfetch-engine::it durable::flaky\"")
            && printed.stdout.contains("issue = 4299")
            && printed.stdout.contains("date = 2026-11-30")
            && printed.stdout.contains("# Flake evidence: 3/5 passed"),
        "{}",
        printed.stdout
    );

    // `--write` appends to `quarantine.toml` and `xtask quarantine exclude` accepts it.
    let written = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--evidence",
        "3/5 passed, 2/5 failed",
        "--write",
    ]);
    assert_eq!(written.code, 0, "{}", written.stderr);
    let excluded = workspace.xtask(&["quarantine", "exclude"]);
    assert_eq!(excluded.code, 0, "{}", excluded.stderr);
    assert!(
        excluded.stdout.contains("durable::flaky"),
        "{}",
        excluded.stdout
    );

    // Duplicate `--write` is refused cleanly.
    let dup = workspace.xtask(&[
        "quarantine",
        "triage",
        "--runner",
        "nextest",
        "--id",
        "goodfetch-engine::it durable::flaky",
        "--issue",
        "4299",
        "--date",
        "2026-11-30",
        "--write",
    ]);
    assert_ne!(dup.code, 0);
}
