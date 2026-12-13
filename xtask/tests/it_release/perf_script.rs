//! `just perf` and `just counted-rows` on a Linux host (`ci/perf.sh`, ADRs
//! 0071 and 0140): perf builds the bench targets (`xtask perf build`) and
//! measures them (`xtask perf run`), and the counted rows (`xtask counts`),
//! which read neither, are a run of their own, so the gate records them as a
//! step apart and `just preflight` runs them alone (ADR 0135's amendment of
//! 2026-11-22). A stand-in Cargo plays xtask and records each call.
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use crate::common::workspace::Workspace;

/// The counted rows' calls, in the order the script makes them: fast rows
/// with conditional `--prove-if-changed`, then deep Callgrind/DHAT/strace rows
/// with conditional `--prove-if-changed`.
const COUNTS: [&str; 5] = [
    "counts --fast",
    "counts --fast --prove-if-changed HEAD",
    "counts --deep",
    "counts --deep --prove-if-changed HEAD",
    "counts --strace --prove-if-changed HEAD",
];

/// A folder of stand-ins: Valgrind and gungraun-runner, which the script
/// only looks for, and a Cargo whose `run … -- <xtask arguments>` appends
/// those arguments to `calls`, and its niceness and them to `niceness`; a
/// call that `failing` names fails with status 3.
fn stand_ins(workspace: &Workspace) -> PathBuf {
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let cargo = format!(
        r#"#!/bin/sh
while [ $# -gt 0 ] && [ "$1" != -- ]; do shift; done
shift
echo "$*" >>"{folder}/calls"
echo "$(nice) $*" >>"{folder}/niceness"
case "$*" in
  affected*) echo "bench-targets=goodfetch-frontier/instructions" ;;
esac
if [ -f "{folder}/failing" ] && [ "$*" = "$(cat "{folder}/failing")" ]; then exit 3; fi
exit 0
"#,
        folder = folder.display(),
    );
    for (name, script) in [
        ("cargo", cargo.as_str()),
        ("valgrind", "#!/bin/sh\nexit 0\n"),
        ("gungraun-runner", "#!/bin/sh\nexit 0\n"),
    ] {
        let path = folder.join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    folder
}

struct Run {
    code: Option<i32>,
    calls: Vec<String>,
    /// Each call's niceness, beside its xtask arguments.
    niceness: Vec<(i32, String)>,
    stderr: String,
    /// `target/skipped.txt`, the parts a local run listed as skipped.
    skipped: String,
}

/// Runs a copy of the repository's `ci/perf.sh` in the workspace with
/// `argument`, its own head for `just perf`, with the stand-ins first on
/// `PATH`.
fn perf(workspace: &Workspace, stand_ins: &Path, argument: &str) -> Run {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for script in ["ci/perf.sh", "ci/container.sh", "ci/output-value.sh"] {
        workspace.write(script, &std::fs::read(repository.join(script)).unwrap());
        std::fs::set_permissions(
            workspace.path().join(script),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    workspace.commit_all();
    let output = workspace
        .command(workspace.path().join("ci/perf.sh"))
        .arg(argument)
        .env("PATH", format!("{}:/usr/bin:/bin", stand_ins.display()))
        .env("CARGO", stand_ins.join("cargo"))
        .env_remove("CI")
        .output()
        .unwrap();
    Run {
        code: output.status.code(),
        calls: std::fs::read_to_string(stand_ins.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        niceness: std::fs::read_to_string(stand_ins.join("niceness"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (niceness, call) = line.split_once(' ').unwrap();
                (niceness.parse().unwrap(), call.to_owned())
            })
            .collect(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        skipped: std::fs::read_to_string(workspace.path().join("target/skipped.txt"))
            .unwrap_or_default(),
    }
}

#[test]
fn perf_builds_the_bench_targets_then_measures_them_and_counts_no_row() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);

    let run = perf(&workspace, &stand_ins, "HEAD");

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.calls,
        [
            "affected --base HEAD --head HEAD",
            "perf build --base HEAD --bench-targets goodfetch-frontier/instructions",
            "perf run",
        ],
        "{}",
        run.stderr
    );
}

/// The rows alone, in their order, each at `nice -n 10` (TESTING.md's
/// priority for load beside other work), so they yield the CPU to the gate's
/// other steps.
#[test]
fn the_counted_rows_run_alone_at_low_priority() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    let own: i32 = String::from_utf8(std::process::Command::new("nice").output().unwrap().stdout)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    let run = perf(&workspace, &stand_ins, "--counted-rows");

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.calls, COUNTS, "{}", run.stderr);
    for (niceness, call) in &run.niceness {
        assert_eq!(*niceness, (own + 10).min(19), "{call}: {:?}", run.niceness);
    }
}

#[test]
fn a_red_counted_row_fails_the_counted_rows_with_its_status() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    std::fs::write(stand_ins.join("failing"), "counts --deep").unwrap();

    let run = perf(&workspace, &stand_ins, "--counted-rows");

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert_eq!(run.calls, COUNTS[..3], "{}", run.stderr);
}

/// The rows read under Valgrind run through gungraun-runner: a local host
/// without it runs the fast rows and lists the deep rows as skipped.
#[test]
fn without_gungraun_the_counted_rows_list_the_valgrind_rows_as_skipped() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    std::fs::remove_file(stand_ins.join("gungraun-runner")).unwrap();

    let run = perf(&workspace, &stand_ins, "--counted-rows");

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.calls, COUNTS[..2], "{}", run.stderr);
    assert!(
        run.skipped.starts_with("just counted-rows: skipped"),
        "{}",
        run.skipped
    );
}

/// A local Linux host without Valgrind still runs `counts --fast` (which needs
/// zero Valgrind) and skips only the deep Callgrind/DHAT/strace rows.
#[test]
fn without_valgrind_the_counted_rows_still_run_fast_and_skip_deep() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    std::fs::remove_file(stand_ins.join("valgrind")).unwrap();
    // Build a PATH without any system `/usr/bin/valgrind` so `command -v valgrind`
    // misses even on hosts where Valgrind is installed.
    let bin = workspace.path().join("bin-no-valgrind");
    std::fs::create_dir_all(&bin).unwrap();
    for dir in ["/usr/bin", "/bin"] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name == "valgrind" || bin.join(&name).exists() {
                    continue;
                }
                let _ = std::os::unix::fs::symlink(entry.path(), bin.join(&name));
            }
        }
    }
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for script in ["ci/perf.sh", "ci/container.sh", "ci/output-value.sh"] {
        workspace.write(script, &std::fs::read(repository.join(script)).unwrap());
        std::fs::set_permissions(
            workspace.path().join(script),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    workspace.commit_all();
    let output = workspace
        .command(workspace.path().join("ci/perf.sh"))
        .arg("--counted-rows")
        .env("PATH", format!("{}:{}", stand_ins.display(), bin.display()))
        .env("CARGO", stand_ins.join("cargo"))
        .env_remove("CI")
        .output()
        .unwrap();
    let calls: Vec<String> = std::fs::read_to_string(stand_ins.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let skipped =
        std::fs::read_to_string(workspace.path().join("target/skipped.txt")).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(calls, COUNTS[..2], "{stderr}");
    assert!(
        skipped.starts_with("just counted-rows: skipped"),
        "{skipped}"
    );
}

/// `xtask perf drift-scan` rejects invalid `--alpha` and `--permutations 0`.
#[test]
fn drift_scan_rejects_invalid_alpha_and_zero_permutations() {
    let workspace = Workspace::from_fixture("empty");
    let series = workspace.path().join("local-series/checkpoints.jsonl");
    for args in [
        &[
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--alpha",
            "0",
        ][..],
        &[
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--alpha",
            "1.5",
        ][..],
        &[
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--permutations",
            "0",
        ][..],
    ] {
        let outcome = workspace.xtask(args);
        assert_ne!(outcome.code, 0, "expected rejection for {args:?}");
    }
}

/// `ci/perf.sh drift-scan` dispatches directly to `xtask perf drift-scan`
/// without requiring Valgrind or gungraun-runner.
#[test]
fn perf_script_dispatches_drift_scan_without_valgrind() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    std::fs::remove_file(stand_ins.join("valgrind")).unwrap();
    std::fs::remove_file(stand_ins.join("gungraun-runner")).unwrap();

    let run = perf(&workspace, &stand_ins, "drift-scan");

    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(run.calls, ["perf drift-scan"], "{}", run.stderr);
}

/// `xtask perf checkpoint` appends manual/milestone checkpoints locally, and
/// `xtask perf drift-scan` performs a read-only E-Divisive scan localizing a
/// `+3%` step change to its introducing commit once 15+ checkpoints exist.
#[test]
fn checkpoint_writer_and_read_only_drift_scan_localize_step_change() {
    let workspace = Workspace::from_fixture("empty");
    let series = workspace.path().join("local-series/checkpoints.jsonl");
    let noise: [f64; 20] = [
        -3.0, 2.5, -1.5, 3.5, -2.0, 1.5, -3.5, 2.0, -1.0, 1.0, -2.0, 3.0, -1.5, 2.5, -3.0, 1.0,
        -2.5, 3.0, -1.0, 2.0,
    ];
    for (i, delta) in noise.iter().enumerate() {
        let base = if i < 12 { 1000.0 } else { 1030.0 };
        let value = base + delta;
        let kind = if i % 6 == 0 { "milestone" } else { "manual" };
        let outcome = workspace.xtask(&[
            "perf",
            "checkpoint",
            "--kind",
            kind,
            "--commit",
            &format!("main-{i:02}"),
            "--metric",
            &format!("goodfetch-engine/dispatch Ir={value:.2}"),
            "--series",
            series.to_str().unwrap(),
        ]);
        assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    }

    let before_bytes = std::fs::read(&series).unwrap();
    let scan = workspace.xtask(&["perf", "drift-scan", "--series", series.to_str().unwrap()]);
    let after_bytes = std::fs::read(&series).unwrap();

    assert_eq!(scan.code, 0, "{}\n{}", scan.stdout, scan.stderr);
    assert_eq!(before_bytes, after_bytes, "drift-scan must be read-only");
    assert!(
        scan.stdout.contains("main-12"),
        "expected step change localized to commit main-12:\n{}",
        scan.stdout
    );
}

#[test]
fn a_red_bench_build_fails_perf_before_it_measures() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    std::fs::write(
        stand_ins.join("failing"),
        "perf build --base HEAD --bench-targets goodfetch-frontier/instructions",
    )
    .unwrap();

    let run = perf(&workspace, &stand_ins, "HEAD");

    assert_eq!(run.code, Some(3), "{}", run.stderr);
    assert!(
        !run.calls.iter().any(|call| call == "perf run"),
        "{:?}",
        run.calls
    );
}

/// `ci/perf.sh` dispatches directly to `GOODFETCH_XTASK_BIN` when it points to
/// an executable regular file, and falls back to `cargo run --quiet --bin xtask --`
/// when it points to a missing path or an executable directory.
#[test]
fn perf_script_uses_goodfetch_xtask_bin_and_falls_back_on_directory_or_missing() {
    let workspace = Workspace::from_fixture("empty");
    let stand_ins = stand_ins(&workspace);
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for script in ["ci/perf.sh", "ci/container.sh", "ci/output-value.sh"] {
        workspace.write(script, &std::fs::read(repository.join(script)).unwrap());
        std::fs::set_permissions(
            workspace.path().join(script),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    workspace.commit_all();

    let xtask_calls = stand_ins.join("xtask-bin-calls");
    let xtask_bin = stand_ins.join("fake-xtask");
    std::fs::write(
        &xtask_bin,
        format!(
            "#!/bin/sh\necho \"$*\" >>\"{}\"\nexit 0\n",
            xtask_calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&xtask_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Valid executable file -> invoked directly, Cargo is never called.
    let direct = workspace
        .command(workspace.path().join("ci/perf.sh"))
        .arg("drift-scan")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_ins.display()))
        .env("CARGO", stand_ins.join("cargo"))
        .env("GOODFETCH_XTASK_BIN", &xtask_bin)
        .env_remove("CI")
        .output()
        .unwrap();
    assert_eq!(
        direct.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&direct.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&xtask_calls).unwrap_or_default(),
        "perf drift-scan\n"
    );
    assert!(
        !stand_ins.join("calls").exists(),
        "cargo must not run when GOODFETCH_XTASK_BIN is an executable file"
    );

    // 2. Executable directory -> falls back to cargo run.
    let dir_fallback = workspace
        .command(workspace.path().join("ci/perf.sh"))
        .arg("drift-scan")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_ins.display()))
        .env("CARGO", stand_ins.join("cargo"))
        .env("GOODFETCH_XTASK_BIN", &stand_ins)
        .env_remove("CI")
        .output()
        .unwrap();
    assert_eq!(
        dir_fallback.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dir_fallback.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(stand_ins.join("calls")).unwrap_or_default(),
        "perf drift-scan\n"
    );

    // 3. Non-existent path -> falls back to cargo run.
    std::fs::remove_file(stand_ins.join("calls")).unwrap();
    let missing_fallback = workspace
        .command(workspace.path().join("ci/perf.sh"))
        .arg("drift-scan")
        .env("PATH", format!("{}:/usr/bin:/bin", stand_ins.display()))
        .env("CARGO", stand_ins.join("cargo"))
        .env("GOODFETCH_XTASK_BIN", stand_ins.join("does-not-exist"))
        .env_remove("CI")
        .output()
        .unwrap();
    assert_eq!(
        missing_fallback.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&missing_fallback.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(stand_ins.join("calls")).unwrap_or_default(),
        "perf drift-scan\n"
    );
}

fn seed_otava_series(workspace: &Workspace, series: &std::path::Path) {
    let noise: [f64; 18] = [
        -2.0, 1.5, -1.0, 2.0, -1.5, 1.0, -2.5, 1.5, -0.5, 1.0, -1.5, 2.0, -1.0, 1.5, -2.0, 0.5,
        -1.0, 1.5,
    ];
    for (i, delta) in noise.iter().enumerate() {
        let base = if i < 10 { 1000.0 } else { 1040.0 };
        let value = base + delta;
        let outcome = workspace.xtask(&[
            "perf",
            "checkpoint",
            "--commit",
            &format!("otava-{i:02}"),
            "--metric",
            &format!("engine/dispatch Ir={value:.2}"),
            "--series",
            series.to_str().unwrap(),
        ]);
        assert_eq!(outcome.code, 0, "{}\n{}", outcome.stdout, outcome.stderr);
    }
}

/// Ticket #4722: `xtask perf drift-scan` dispatches to external Apache Otava
/// (`GOODFETCH_OTAVA_BIN`) with `OTAVA_CONFIG` YAML + per-`HostIdentityHard`
/// isolation, and fails closed when `--detector otava` is missing.
#[test]
fn drift_scan_wires_external_otava_and_fails_closed_when_missing() {
    let workspace = Workspace::from_fixture("empty");
    let series = workspace
        .path()
        .join("controlled-reports/performance-series/host/perf-checkpoints.jsonl");
    seed_otava_series(&workspace, &series);

    let otava_log = workspace.path().join("otava-invocations.log");
    let fake_otava = workspace.path().join("fake-otava");
    std::fs::write(
        &fake_otava,
        format!(
            "#!/bin/sh\nset -eu\necho \"$* | cfg=$OTAVA_CONFIG\" >>\"{}\"\ntest -f \"$OTAVA_CONFIG\"\nprintf '{{\"goodfetch_series\":[{{\"time\":1767225610,\"attributes\":{{\"commit\":\"otava-10\"}},\"changes\":[{{\"metric\":\"m_0\",\"index\":10,\"forward_change_percent\":\"4\",\"backward_change_percent\":\"-4\",\"magnitude\":\"0.040000\",\"mean_before\":\"1000.000000\",\"stddev_before\":\"1.500000\",\"mean_after\":\"1040.000000\",\"stddev_after\":\"1.500000\",\"pvalue\":\"0.000260\"}}]}}]}}\\n'\n",
            otava_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake_otava, std::fs::Permissions::from_mode(0o755)).unwrap();

    let otava_out = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--detector",
            "otava",
            "--fdr",
            "bh",
            "--json",
        ])
        .env("GOODFETCH_OTAVA_BIN", &fake_otava)
        .output()
        .unwrap();
    assert_eq!(
        otava_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&otava_out.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&otava_out.stdout).expect("valid ScanReport JSON");
    assert_eq!(report["detector"], "apache-otava-0.8.1-incubating");
    assert_eq!(report["otava_version"], "0.8.1-incubating");
    assert_eq!(report["permutations"], 3839);
    assert_eq!(
        report["metrics"][0]["change_points"][0]["commit"],
        "otava-10"
    );
    let parsed_pvalue = report["metrics"][0]["change_points"][0]["p_value"]
        .as_f64()
        .expect("string pvalue decoded to f64");
    assert!((parsed_pvalue - 0.000_26).abs() < 1e-9, "{parsed_pvalue}");
    let log_text = std::fs::read_to_string(&otava_log).unwrap();
    assert!(
        log_text.contains("analyze goodfetch_series --output json --p-value 0.05"),
        "expected real Apache Otava CLI flags in log: {log_text}"
    );
    assert!(log_text.contains("cfg="), "{log_text}");

    // `--detector auto` must also enforce the >= 3,839 permutations floor when Otava is found.
    let auto_low = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--detector",
            "auto",
            "--permutations",
            "100",
        ])
        .env("GOODFETCH_OTAVA_BIN", &fake_otava)
        .output()
        .unwrap();
    assert_ne!(
        auto_low.status.code(),
        Some(0),
        "--detector auto must fail closed when Otava is available and permutations < 3839"
    );

    let missing = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "perf",
            "drift-scan",
            "--series",
            series.to_str().unwrap(),
            "--detector",
            "otava",
        ])
        .env(
            "GOODFETCH_OTAVA_BIN",
            workspace.path().join("no-such-otava"),
        )
        .output()
        .unwrap();
    assert_ne!(
        missing.status.code(),
        Some(0),
        "missing external otava binary must fail closed under --detector otava"
    );
}

/// Ticket #4722: `xtask perf drift-scan --gate-timings` reports longitudinal
/// gate-timing drift and cost-per-merge on demand without mutating the timings
/// log.
#[test]
fn drift_scan_gate_timings_reports_cost_per_merge_read_only() {
    use std::fmt::Write as _;

    let workspace = Workspace::from_fixture("empty");
    let timings = workspace.path().join("goodfetch-gate-timings.jsonl");
    let mut lines = String::new();
    for i in 0..18_u64 {
        let secs = if i < 10 { 80 + (i % 3) } else { 150 + (i % 3) };
        let outcome = if i % 6 == 0 { "fail" } else { "pass" };
        let exit = i32::from(outcome == "fail");
        let _ = writeln!(
            lines,
            r#"{{"schema_version":2,"recorded_at":"2026-12-13T11:{i:02}:00Z","pr":{pr},"head":"gt-{i:02}","gate":"quick","outcome":"{outcome}","exit_status":{exit},"pre_filter_seconds":2,"lock_wait_seconds":1,"compile_seconds":20,"link_seconds":5,"compat_check_seconds":2,"request_to_verdict_seconds":{secs}}}"#,
            pr = 6000 + i
        );
    }
    std::fs::write(&timings, &lines).unwrap();
    let before = std::fs::read(&timings).unwrap();

    let gt_out = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "perf",
            "drift-scan",
            "--series",
            workspace
                .path()
                .join("empty-series.jsonl")
                .to_str()
                .unwrap(),
            "--gate-timings",
            timings.to_str().unwrap(),
            "--detector",
            "builtin",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        gt_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&gt_out.stderr)
    );
    assert_eq!(
        before,
        std::fs::read(&timings).unwrap(),
        "drift-scan --gate-timings must be read-only"
    );
    let gt_report: serde_json::Value =
        serde_json::from_slice(&gt_out.stdout).expect("valid gate-timings JSON");
    assert_eq!(gt_report["cost_per_merge"]["attempts"], 18);
    assert_eq!(gt_report["cost_per_merge"]["passed_merges"], 15);
    assert_eq!(gt_report["cost_per_merge"]["failed_attempts"], 3);
    let single_wall = gt_report["cost_per_merge"]["total_wall_seconds"]
        .as_f64()
        .expect("total_wall_seconds");

    // Ingesting the timings via `perf checkpoint --gate-timings` and then passing
    // `--gate-timings` again to `perf drift-scan` must NOT double-count attempts or wall seconds.
    let persisted = workspace.path().join("ingested-series.jsonl");
    let cp_out = workspace.xtask(&[
        "perf",
        "checkpoint",
        "--gate-timings",
        timings.to_str().unwrap(),
        "--series",
        persisted.to_str().unwrap(),
    ]);
    assert_eq!(cp_out.code, 0, "{}\n{}", cp_out.stdout, cp_out.stderr);

    let dedup_out = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "perf",
            "drift-scan",
            "--series",
            persisted.to_str().unwrap(),
            "--gate-timings",
            timings.to_str().unwrap(),
            "--detector",
            "builtin",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        dedup_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&dedup_out.stderr)
    );
    let dedup_report: serde_json::Value =
        serde_json::from_slice(&dedup_out.stdout).expect("valid dedup gate-timings JSON");
    assert_eq!(dedup_report["cost_per_merge"]["attempts"], 18);
    assert_eq!(dedup_report["cost_per_merge"]["passed_merges"], 15);
    assert_eq!(dedup_report["cost_per_merge"]["failed_attempts"], 3);
    let dedup_wall = dedup_report["cost_per_merge"]["total_wall_seconds"]
        .as_f64()
        .expect("dedup total_wall_seconds");
    assert!(
        (dedup_wall - single_wall).abs() < 1e-6,
        "double-counted wall_seconds: {dedup_wall} vs {single_wall}"
    );
}
