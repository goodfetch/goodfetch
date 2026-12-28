//! Integration tests for the two-lane Rust DAG `T3` scheduler (`xtask gate t3
//! schedule`), `PR-E` `fuzz-run` fold (`--schedule lanes-fold`),
//! `ci/t3-run.sh` wiring, and `ci/test-health/constrained.sh --t3` lane
//! containment (ADR 0135, ADR 0067, spec W2-D).
//!
//! Repository tooling: declares no Feature.
#![cfg(unix)]

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::common::workspace::{repo_root, write_executable};

struct SchedulerFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    records: PathBuf,
    stand_in: PathBuf,
    systemd_log: PathBuf,
    timings: PathBuf,
    commit: String,
}

fn xtask_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_xtask"))
}

fn strip_gate_runtime_env(cmd: &mut Command) {
    for key in ["CARGO_TARGET_DIR", "GATE_CGROUP_ROOT", "GATE_PROC_CGROUP"] {
        cmd.env_remove(key);
    }
    for (key, _) in std::env::vars() {
        if key.starts_with("GOODFETCH_") || key.starts_with("NEXTEST_") || key.starts_with("INSTA_")
        {
            cmd.env_remove(&key);
        }
    }
}

fn path_with_stand_in(stand_in: &Path) -> String {
    let base = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    format!("{}:{base}", stand_in.display())
}

fn setup_scheduler_fixture() -> SchedulerFixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    let stand_in = dir.path().join("stand-in");
    let systemd_log = dir.path().join("systemd-run.log");
    let timings = dir.path().join("t3-timings.jsonl");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&records).unwrap();
    std::fs::create_dir_all(&stand_in).unwrap();

    // Stand-in `systemd-run`: logs every invocation's arguments, then `exec`s
    // the command after `--` so tests prove exact `--slice` / `AllowedCPUs` /
    // `MemoryHigh` flags without depending on a live host systemd user bus.
    write_executable(
        &stand_in.join("systemd-run"),
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
             if [ \"$#\" -gt 0 ]; then shift; fi\n\
             exec \"$@\"\n",
            log = systemd_log.display(),
        ),
    );

    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-verify",
            "-m",
            "base",
        ],
    ] {
        let status = Command::new("git")
            .current_dir(&root)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
    let commit_out = Command::new("git")
        .current_dir(&root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .unwrap();
    assert!(commit_out.status.success());
    let commit = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_owned();

    SchedulerFixture {
        _dir: dir,
        root,
        records,
        stand_in,
        systemd_log,
        timings,
        commit,
    }
}

fn schedule_command(fx: &SchedulerFixture, extra_args: &[&str]) -> Command {
    let mut cmd = Command::new(xtask_bin());
    strip_gate_runtime_env(&mut cmd);
    cmd.current_dir(&fx.root)
        .args(["gate", "t3", "schedule"])
        .args(extra_args)
        .env("PATH", path_with_stand_in(&fx.stand_in))
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0");
    cmd
}

fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.is_file() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    path.is_file()
}

fn is_pid_alive(pid: u32) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "linux")]
fn write_overlap_phase_runner(
    phase_runner: &Path,
    events_log: &Path,
    active_dir: &Path,
    lock_dir: &Path,
) {
    // `nextest-t3` (Lane T) and `fuzz-build` (Lane M) synchronize on a barrier
    // proving true parallel execution across disjoint lanes.
    // `perf` (Lane M) and `heavy-stress` (Lane T) both require `GitCommon`:
    // atomic `mkdir` fails immediately if they ever overlap.
    write_executable(
        phase_runner,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             phase=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --run-phase) phase=$2; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             printf 'START %s lane=%s cpus=%s\\n' \"$phase\" \"${{GOODFETCH_GATE_RUNTIME_T3_LANE:-}}\" \"${{GOODFETCH_GATE_RUNTIME_T3_ALLOWED_CPUS:-}}\" >>\"{events}\"\n\
             case \"$phase\" in\n\
               nextest-t3)\n\
                 : >\"{active}/nextest-t3\"\n\
                 waited=0\n\
                 while [[ ! -f \"{active}/fuzz-build\" ]] && ((waited < 250)); do\n\
                   sleep 0.02\n\
                   waited=$((waited + 1))\n\
                 done\n\
                 if [[ ! -f \"{active}/fuzz-build\" ]]; then\n\
                   echo 'error: nextest-t3 never overlapped with fuzz-build' >&2\n\
                   exit 11\n\
                 fi\n\
                 ;;\n\
               fuzz-build)\n\
                 : >\"{active}/fuzz-build\"\n\
                 waited=0\n\
                 while [[ ! -f \"{active}/nextest-t3\" ]] && ((waited < 250)); do\n\
                   sleep 0.02\n\
                   waited=$((waited + 1))\n\
                 done\n\
                 if [[ ! -f \"{active}/nextest-t3\" ]]; then\n\
                   echo 'error: fuzz-build never overlapped with nextest-t3' >&2\n\
                   exit 12\n\
                 fi\n\
                 ;;\n\
               perf | heavy-stress)\n\
                 if ! mkdir \"{locks}/git-common\" 2>/dev/null; then\n\
                   echo \"error: GitCommon token overlapped during $phase\" >&2\n\
                   exit 13\n\
                 fi\n\
                 sleep 0.15\n\
                 rmdir \"{locks}/git-common\"\n\
                 ;;\n\
             esac\n\
             printf 'END %s\\n' \"$phase\" >>\"{events}\"\n",
            events = events_log.display(),
            active = active_dir.display(),
            locks = lock_dir.display(),
        ),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn disjoint_lanes_overlap_and_shared_tokens_serialize() {
    let fx = setup_scheduler_fixture();
    let state = fx.root.join("sched-state");
    let active_dir = state.join("active");
    let lock_dir = state.join("locks");
    let events_log = state.join("events.log");
    let phase_runner = fx.stand_in.join("phase-runner.sh");
    std::fs::create_dir_all(&active_dir).unwrap();
    std::fs::create_dir_all(&lock_dir).unwrap();
    write_overlap_phase_runner(&phase_runner, &events_log, &active_dir, &lock_dir);

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .output()
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "scheduler failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(stdout.contains("Realized schedule order:"), "{stdout}");
    assert!(
        stdout.contains("=== T3 Phase Summary (quiet-window @"),
        "{stdout}"
    );

    let systemd_calls = std::fs::read_to_string(&fx.systemd_log).unwrap();
    assert!(
        systemd_calls.contains("--slice=goodfetch-gate.slice")
            && systemd_calls.contains("AllowedCPUs=0-23")
            && systemd_calls.contains("AllowedCPUs=24-31")
            && systemd_calls.contains("MemoryHigh=infinity"),
        "unexpected systemd-run calls:\n{systemd_calls}"
    );

    let events = std::fs::read_to_string(&events_log).unwrap();
    assert!(
        events.contains("START nextest-t3 lane=T cpus=0-23"),
        "{events}"
    );
    assert!(
        events.contains("START fuzz-build lane=M cpus=24-31"),
        "{events}"
    );
    let ps = events
        .lines()
        .position(|l| l.starts_with("START perf "))
        .unwrap();
    let pe = events.lines().position(|l| l == "END perf").unwrap();
    let ss = events
        .lines()
        .position(|l| l.starts_with("START heavy-stress "))
        .unwrap();
    let se = events
        .lines()
        .position(|l| l == "END heavy-stress")
        .unwrap();
    assert!(
        pe < ss || se < ps,
        "perf ({ps}..{pe}) and heavy-stress ({ss}..{se}) overlapped:\n{events}"
    );

    let timings_text = std::fs::read_to_string(&fx.timings).unwrap();
    let rows: Vec<serde_json::Value> = timings_text
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid timing JSONL"))
        .collect();
    assert_eq!(rows.len(), 16, "expected 16 quiet-window lane phases");
}

#[cfg(target_os = "linux")]
fn write_sleeping_phase_runner(phase_runner: &Path, pids_dir: &Path) {
    write_executable(
        phase_runner,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             phase=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --run-phase) phase=$2; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             sleep 60 &\n\
             bg_pid=$!\n\
             printf '%s\\n' \"$bg_pid\" >\"{pids}/$phase.pid.tmp\"\n\
             mv \"{pids}/$phase.pid.tmp\" \"{pids}/$phase.pid\"\n\
             wait \"$bg_pid\"\n",
            pids = pids_dir.display(),
        ),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn sigterm_terminates_child_process_groups_zero_orphans_and_releases_quiet_share_lock() {
    let fx = setup_scheduler_fixture();
    let pids_dir = fx.root.join("child-pids");
    let lock_path = fx.root.join("quiet-share.lock");
    let holder_path = fx.root.join("quiet-share.lock.holder");
    let phase_runner = fx.stand_in.join("sleeping-runner.sh");
    std::fs::create_dir_all(&pids_dir).unwrap();
    write_sleeping_phase_runner(&phase_runner, &pids_dir);

    let child = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--quiet-share-lock",
            lock_path.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .env("GOODFETCH_GATE_RUNTIME_T3_SHUTDOWN_GRACE_MS", "500")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();

    let nextest_pid_file = pids_dir.join("nextest-t3.pid");
    let fuzz_pid_file = pids_dir.join("fuzz-build.pid");
    assert!(
        wait_for_file(&nextest_pid_file, Duration::from_secs(10))
            && wait_for_file(&fuzz_pid_file, Duration::from_secs(10)),
        "both concurrent lanes did not start within 10s"
    );
    assert!(
        holder_path.is_file(),
        "quiet-share holder missing while running"
    );

    let nextest_grandchild: u32 = std::fs::read_to_string(&nextest_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let fuzz_grandchild: u32 = std::fs::read_to_string(&fuzz_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(nextest_grandchild));
    assert!(is_pid_alive(fuzz_grandchild));

    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(143));

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && (is_pid_alive(nextest_grandchild) || is_pid_alive(fuzz_grandchild))
    {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(nextest_grandchild),
        "orphan nextest grandchild"
    );
    assert!(!is_pid_alive(fuzz_grandchild), "orphan fuzz grandchild");
    assert!(
        !holder_path.exists(),
        "quiet-share holder leaked after SIGTERM"
    );

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(lock_file.try_lock().is_ok(), "quiet-share lock still held");
}

#[cfg(target_os = "linux")]
#[test]
fn junit_snapshots_land_in_per_phase_directories_without_collision() {
    let fx = setup_scheduler_fixture();
    let junit_dir = fx.root.join("target/t3-junit");
    let phase_runner = fx.stand_in.join("junit-runner.sh");

    write_executable(
        &phase_runner,
        "#!/usr/bin/env bash\n\
         set -euo pipefail\n\
         phase=\"\"\n\
         while [[ $# -gt 0 ]]; do\n\
           case \"$1\" in\n\
             --run-phase) phase=$2; shift 2 ;;\n\
             *) shift ;;\n\
           esac\n\
         done\n\
         case \"$phase\" in\n\
           nextest-t3)\n\
             mkdir -p target/nextest/t3\n\
             printf '<testsuite name=\"nextest-t3\"/>\\n' > target/nextest/t3/junit.xml\n\
             ;;\n\
           ts-python)\n\
             mkdir -p target/junit\n\
             printf '<testsuite name=\"ts-python\"/>\\n' > target/junit/vitest.xml\n\
             ;;\n\
           docker-sinks)\n\
             mkdir -p target/nextest/container\n\
             printf '<testsuite name=\"docker-sinks\"/>\\n' > target/nextest/container/junit.xml\n\
             ;;\n\
           constrained-shuffled)\n\
             mkdir -p target/nextest/ci\n\
             printf '<testsuite name=\"constrained\"/>\\n' > target/nextest/ci/junit.xml\n\
             ;;\n\
         esac\n",
    );

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--junit-dir",
            junit_dir.to_str().unwrap(),
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let expected = [
        ("nextest-t3/nextest-t3.xml", "nextest-t3"),
        ("ts-python/vitest.xml", "ts-python"),
        ("docker-sinks/nextest-container.xml", "docker-sinks"),
        ("constrained-shuffled/nextest-ci.xml", "constrained"),
    ];
    for (rel, needle) in expected {
        let path = junit_dir.join(rel);
        assert!(
            path.is_file(),
            "missing snapshotted JUnit {}",
            path.display()
        );
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(
            body.contains(needle),
            "unexpected JUnit body in {rel}: {body}"
        );
    }
    assert!(!fx.root.join("target/nextest/t3/junit.xml").exists());
    assert!(!fx.root.join("target/junit/vitest.xml").exists());
    assert!(!fx.root.join("target/nextest/container/junit.xml").exists());
    assert!(!fx.root.join("target/nextest/ci/junit.xml").exists());
}

#[cfg(target_os = "linux")]
fn write_serialized_record_stand_ins(
    stand_in_xtask: &Path,
    phase_runner: &Path,
    lock_guard_dir: &Path,
    subblocks_tsv: &Path,
    checkpoint_log: &Path,
    barrier_dir: &Path,
) {
    write_executable(
        stand_in_xtask,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             if [[ $1 == gate && $2 == t3 && $3 == phase-record ]]; then\n\
               phase=\"\"\n\
               while [[ $# -gt 0 ]]; do\n\
                 if [[ $1 == --phase ]]; then phase=$2; shift 2; else shift; fi\n\
               done\n\
               if ! mkdir \"{lock_dir}\" 2>/dev/null; then\n\
                 echo \"CONCURRENT_RECORD_BUG:$phase\" >&2\n\
                 exit 99\n\
               fi\n\
               prev=\"\"\n\
               if [[ -f \"{tsv}\" ]]; then prev=$(cat \"{tsv}\"); fi\n\
               sleep 0.04\n\
               {{\n\
                 if [[ -n $prev ]]; then printf '%s\\n' \"$prev\"; fi\n\
                 printf '%s\\tpass\\n' \"$phase\"\n\
               }} > \"{tsv}.tmp\"\n\
               mv \"{tsv}.tmp\" \"{tsv}\"\n\
               rmdir \"{lock_dir}\"\n\
               printf 'recorded=true\\n'\n\
               exit 0\n\
             fi\n\
             if [[ $1 == gate && $2 == phase-checkpoint && $3 == record ]]; then\n\
               phase=\"\"\n\
               while [[ $# -gt 0 ]]; do\n\
                 if [[ $1 == --phase ]]; then phase=$2; shift 2; else shift; fi\n\
               done\n\
               printf '%s\\n' \"$phase\" >> \"{ck_log}\"\n\
               printf 'recorded=true\\n'\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            lock_dir = lock_guard_dir.display(),
            tsv = subblocks_tsv.display(),
            ck_log = checkpoint_log.display(),
        ),
    );
    write_executable(
        phase_runner,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             phase=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --run-phase) phase=$2; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             defer=\"$GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE\"\n\
             case \"$phase\" in\n\
               nextest-t3)\n\
                 : >\"{barrier}/nextest-t3\"\n\
                 i=0; while [[ ! -f \"{barrier}/fuzz-build\" ]] && ((i < 200)); do sleep 0.01; i=$((i+1)); done\n\
                 printf '{{\"kind\":\"phase-record\",\"phase\":\"nextest-t3\",\"exit_status\":0,\"interrupted\":false}}\\n' >>\"$defer\"\n\
                 ;;\n\
               fuzz-build)\n\
                 : >\"{barrier}/fuzz-build\"\n\
                 i=0; while [[ ! -f \"{barrier}/nextest-t3\" ]] && ((i < 200)); do sleep 0.01; i=$((i+1)); done\n\
                 printf '{{\"kind\":\"phase-record\",\"phase\":\"fuzz-build\",\"exit_status\":0,\"interrupted\":false}}\\n' >>\"$defer\"\n\
                 ;;\n\
               ts-python | docker-sinks | heavy-stress)\n\
                 printf '{{\"kind\":\"phase-record\",\"phase\":\"%s\",\"exit_status\":0,\"interrupted\":false}}\\n' \"$phase\" >>\"$defer\"\n\
                 ;;\n\
               visual-docs)\n\
                 printf '{{\"kind\":\"phase-record\",\"phase\":\"visual\",\"exit_status\":0,\"interrupted\":false}}\\n' >>\"$defer\"\n\
                 printf '{{\"kind\":\"phase-record\",\"phase\":\"lint-docs\",\"exit_status\":0,\"interrupted\":false}}\\n' >>\"$defer\"\n\
                 ;;\n\
               fuzz-run)\n\
                 printf '{{\"kind\":\"phase-checkpoint\",\"phase\":\"fuzz-32\",\"extra_env\":\"GOODFETCH_FUZZ_MODE=deep\"}}\\n' >>\"$defer\"\n\
                 ;;\n\
             esac\n",
            barrier = barrier_dir.display(),
        ),
    );
}

#[cfg(target_os = "linux")]
#[test]
fn serialized_subblocks_recording_loses_zero_records_under_concurrent_completion() {
    let fx = setup_scheduler_fixture();
    let subblocks_tsv = fx.records.join("subblocks.tsv");
    let checkpoint_log = fx.records.join("checkpoints.log");
    let lock_guard_dir = fx.root.join("record-serial-lock");
    let barrier_dir = fx.root.join("record-barrier");
    let stand_in_xtask = fx.stand_in.join("record-xtask.sh");
    let phase_runner = fx.stand_in.join("defer-runner.sh");
    std::fs::create_dir_all(&barrier_dir).unwrap();
    write_serialized_record_stand_ins(
        &stand_in_xtask,
        &phase_runner,
        &lock_guard_dir,
        &subblocks_tsv,
        &checkpoint_log,
        &barrier_dir,
    );

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes-fold",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--xtask-bin",
            stand_in_xtask.to_str().unwrap(),
        ],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr:\n{stderr}");
    assert!(!stderr.contains("CONCURRENT_RECORD_BUG"), "{stderr}");

    let recorded = std::fs::read_to_string(&subblocks_tsv).unwrap();
    let recorded_phases: Vec<&str> = recorded
        .lines()
        .map(|l| l.split('\t').next().unwrap())
        .collect();
    for expected in [
        "nextest-t3",
        "fuzz-build",
        "ts-python",
        "visual",
        "lint-docs",
        "docker-sinks",
        "heavy-stress",
    ] {
        assert!(
            recorded_phases.contains(&expected),
            "lost record `{expected}` in {recorded_phases:?}"
        );
    }
    assert_eq!(recorded_phases.len(), 7);

    let checkpoints = std::fs::read_to_string(&checkpoint_log).unwrap();
    assert!(checkpoints.lines().any(|l| l == "fuzz-32"), "{checkpoints}");
}

fn print_plan_text(fx: &SchedulerFixture, extra_args: &[&str]) -> String {
    let mut args = vec!["--mem-available-gib", "100", "--print-plan"];
    args.extend_from_slice(extra_args);
    let out = schedule_command(fx, &args).output().unwrap();
    assert!(
        out.status.success(),
        "print-plan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn lanes_fold_scaling_and_host_size_fallbacks() {
    let fx = setup_scheduler_fixture();

    #[cfg(target_os = "linux")]
    {
        let deep = print_plan_text(
            &fx,
            &[
                "--schedule",
                "lanes-fold",
                "--fuzz-mode",
                "deep",
                "--cpus",
                "0-31",
            ],
        );
        assert!(deep.contains("effective_schedule=lanes-fold"), "{deep}");
        assert!(deep.contains("fold_active=true"), "{deep}");
        assert!(deep.contains("lane_t_cpus=0-23"), "{deep}");
        assert!(deep.contains("lane_m_cpus=24-31"), "{deep}");
        assert!(deep.contains("fold_constrained_cpus=0-7"), "{deep}");
        assert!(deep.contains("fold_fuzz_cpus=8-31"), "{deep}");
        assert!(
            deep.lines()
                .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=2400")),
            "{deep}"
        );

        let quick = print_plan_text(
            &fx,
            &[
                "--schedule",
                "lanes-fold",
                "--fuzz-mode",
                "quick",
                "--cpus",
                "0-31",
            ],
        );
        assert!(
            quick
                .lines()
                .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=800")),
            "{quick}"
        );

        let c20 = print_plan_text(
            &fx,
            &[
                "--schedule",
                "lanes-fold",
                "--fuzz-mode",
                "deep",
                "--cpus",
                "0-19",
            ],
        );
        assert!(c20.contains("fold_fuzz_cpus=8-19"), "{c20}");
        assert!(
            c20.lines()
                .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=1800")),
            "{c20}"
        );

        let c14 = print_plan_text(&fx, &["--schedule", "lanes-fold", "--cpus", "0-13"]);
        assert!(c14.contains("effective_schedule=lanes"), "{c14}");
        assert!(c14.contains("fold_active=false"), "{c14}");
        assert!(c14.contains("fallback="), "{c14}");
    }

    let c8 = print_plan_text(&fx, &["--schedule", "lanes-fold", "--cpus", "0-7"]);
    assert!(c8.contains("effective_schedule=serial"), "{c8}");
    assert!(c8.contains("fold_active=false"), "{c8}");
    assert!(c8.contains("fallback="), "{c8}");
}

#[cfg(target_os = "linux")]
#[test]
fn lanes_fold_honors_caller_fuzz_seconds_and_16c_disjoint_cores() {
    let fx = setup_scheduler_fixture();

    let c16 = print_plan_text(
        &fx,
        &[
            "--mode",
            "disjoint-cores",
            "--schedule",
            "lanes-fold",
            "--fuzz-mode",
            "deep",
            "--cpus",
            "0-15",
        ],
    );
    assert!(c16.contains("fold_fuzz_cpus=8-15"), "{c16}");
    assert!(
        c16.lines()
            .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=1200")),
        "{c16}"
    );

    let plan_args = [
        "--mem-available-gib",
        "100",
        "--print-plan",
        "--schedule",
        "lanes-fold",
        "--fuzz-mode",
        "deep",
        "--cpus",
        "0-31",
    ];
    let out_7200 = schedule_command(&fx, &plan_args)
        .env("GOODFETCH_FUZZ_SECONDS", "7200")
        .output()
        .unwrap();
    assert!(out_7200.status.success());
    let plan_7200 = String::from_utf8_lossy(&out_7200.stdout);
    assert!(
        plan_7200
            .lines()
            .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=4800")),
        "{plan_7200}"
    );

    let out_zero_share = schedule_command(&fx, &plan_args)
        .env("GOODFETCH_FUZZ_SECONDS", "1")
        .output()
        .unwrap();
    assert!(out_zero_share.status.success());
    let plan_zero_share = String::from_utf8_lossy(&out_zero_share.stdout);
    assert!(
        plan_zero_share
            .lines()
            .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=-")),
        "{plan_zero_share}"
    );

    let out_invalid = schedule_command(&fx, &plan_args)
        .env("GOODFETCH_FUZZ_SECONDS", "0")
        .output()
        .unwrap();
    assert!(
        !out_invalid.status.success(),
        "GOODFETCH_FUZZ_SECONDS=0 must be rejected"
    );
}

fn write_constrained_stand_ins(stand_in: &Path, systemd_log: &Path, just_env_log: &Path) {
    // Simulate running inside an `AllowedCPUs=0-7` lane scope where `nproc`
    // reports `8` (which previously caused `8 / 2 = 4` double-halving!).
    write_executable(&stand_in.join("nproc"), "#!/bin/sh\necho 8\n");
    write_executable(
        &stand_in.join("systemd-run"),
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
             if [ \"$#\" -gt 0 ]; then shift; fi\n\
             exec \"$@\"\n",
            log = systemd_log.display(),
        ),
    );
    write_executable(
        &stand_in.join("just"),
        &format!(
            "#!/bin/sh\n\
             printf 'NEXTEST_TEST_THREADS=%s\\nCARGO_BUILD_JOBS=%s\\nVITEST=%s\\nARGS=%s\\n' \
               \"${{NEXTEST_TEST_THREADS:-}}\" \"${{CARGO_BUILD_JOBS:-}}\" \
               \"${{GOODFETCH_GATE_RUNTIME_GRANT_VITEST_WORKERS:-}}\" \"$*\" >\"{env_log}\"\n",
            env_log = just_env_log.display(),
        ),
    );
}

#[test]
fn constrained_t3_avoids_double_halving_and_forwards_slice_and_allowed_cpus() {
    let dir = tempfile::tempdir().unwrap();
    let stand_in = dir.path().join("stand-in");
    let systemd_log = dir.path().join("systemd.log");
    let just_env_log = dir.path().join("just-env.log");
    std::fs::create_dir_all(&stand_in).unwrap();
    write_constrained_stand_ins(&stand_in, &systemd_log, &just_env_log);

    let script = repo_root().join("ci/test-health/constrained.sh");
    let run_constrained = |args: &[&str], envs: &[(&str, &str)]| -> (String, String) {
        let _ = std::fs::remove_file(&systemd_log);
        let _ = std::fs::remove_file(&just_env_log);
        let mut cmd = Command::new("bash");
        strip_gate_runtime_env(&mut cmd);
        cmd.arg(&script)
            .args(args)
            .env("PATH", path_with_stand_in(&stand_in))
            .env("GOODFETCH_ORDER_SEED", "42");
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let env_txt = std::fs::read_to_string(&just_env_log).unwrap();
        let sd_txt = std::fs::read_to_string(&systemd_log).unwrap_or_default();
        (env_txt, sd_txt)
    };

    let (env_a, sd_a) = run_constrained(
        &["--t3"],
        &[
            (
                "GOODFETCH_GATE_RUNTIME_CONSTRAINED_SLICE",
                "goodfetch-gate.slice",
            ),
            ("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-7"),
            ("GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS", "32"),
        ],
    );
    assert!(
        env_a.contains("NEXTEST_TEST_THREADS=8") && env_a.contains("VITEST=8"),
        "{env_a}"
    );
    if cfg!(target_os = "linux") {
        assert!(
            sd_a.contains("--slice=goodfetch-gate.slice")
                && sd_a.contains("CPUQuota=800%")
                && sd_a.contains("AllowedCPUs=0-7"),
            "{sd_a}"
        );
    }

    let (env_b, sd_b) = run_constrained(
        &[
            "--t3",
            "--slice",
            "custom-t3.slice",
            "--allowed-cpus",
            "0-7",
            "--cpus",
            "6",
        ],
        &[],
    );
    assert!(env_b.contains("NEXTEST_TEST_THREADS=6") && env_b.contains("CARGO_BUILD_JOBS=6"));
    if cfg!(target_os = "linux") {
        assert!(
            sd_b.contains("--slice=custom-t3.slice")
                && sd_b.contains("CPUQuota=600%")
                && sd_b.contains("AllowedCPUs=0-7"),
            "{sd_b}"
        );
    }

    let (env_c, sd_c) = run_constrained(
        &["--t3"],
        &[
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_ALLOWED_CPUS", "0-15"),
            ("GOODFETCH_GATE_RUNTIME_LAUNCHER_TOTAL_CPUS", "32"),
        ],
    );
    assert!(env_c.contains("NEXTEST_TEST_THREADS=8"), "{env_c}");
    if cfg!(target_os = "linux") {
        assert!(sd_c.contains("--slice=goodfetch-gate.slice") && sd_c.contains("AllowedCPUs=0-15"));
    }
}

#[test]
fn t3_run_sh_lanes_fold_print_plan_smoke() {
    let fx = setup_scheduler_fixture();
    let script = repo_root().join("ci/t3-run.sh");

    let mut serial_cmd = Command::new("bash");
    strip_gate_runtime_env(&mut serial_cmd);
    serial_cmd
        .current_dir(repo_root())
        .arg(&script)
        .args(["--serial", "--print-plan"])
        .env("PATH", path_with_stand_in(&fx.stand_in))
        .env("GOODFETCH_XTASK_BIN", xtask_bin());
    let serial_out = serial_cmd.output().unwrap();
    assert!(
        serial_out.status.success(),
        "t3-run.sh --serial --print-plan failed: {}",
        String::from_utf8_lossy(&serial_out.stderr)
    );
    let serial_text = String::from_utf8_lossy(&serial_out.stdout);
    assert!(
        serial_text.contains("effective_schedule=serial"),
        "{serial_text}"
    );
    assert!(serial_text.contains("fuzz-32"), "{serial_text}");

    #[cfg(target_os = "linux")]
    {
        let mut fold_cmd = Command::new("bash");
        strip_gate_runtime_env(&mut fold_cmd);
        fold_cmd
            .current_dir(repo_root())
            .arg(&script)
            .args(["--schedule", "lanes-fold", "--print-plan"])
            .env("PATH", path_with_stand_in(&fx.stand_in))
            .env("GOODFETCH_XTASK_BIN", xtask_bin())
            .env("GOODFETCH_GATE_CPUS", "0-31")
            .env("GOODFETCH_T3_MEM_AVAILABLE_GIB", "100");
        let fold_out = fold_cmd.output().unwrap();
        assert!(
            fold_out.status.success(),
            "t3-run.sh --schedule lanes-fold --print-plan failed: {}",
            String::from_utf8_lossy(&fold_out.stderr)
        );
        let fold_text = String::from_utf8_lossy(&fold_out.stdout);
        assert!(
            fold_text.contains("effective_schedule=lanes-fold"),
            "{fold_text}"
        );
        assert!(fold_text.contains("lane_t_cpus=0-23"), "{fold_text}");
        assert!(fold_text.contains("lane_m_cpus=24-31"), "{fold_text}");
        assert!(
            fold_text.contains("fold_constrained_cpus=0-7"),
            "{fold_text}"
        );
        assert!(fold_text.contains("fold_fuzz_cpus=8-31"), "{fold_text}");
        assert!(fold_text.contains("fuzz_target_count=37"), "{fold_text}");
        // With 37 tracked targets on 24 fold-fuzz cores (`37 * 2 > 24 * 3`),
        // `fuzz-run` exceeds the 1.5x single-round cap and stays multi-round
        // at the unscaled base share (`3600 / ceil(37 / 32) = 1800s`).
        assert!(
            fold_text
                .lines()
                .any(|l| l.starts_with("node=fuzz-run ") && l.contains("fuzz_target_s=1800")),
            "expected fuzz_target_s=1800:\n{fold_text}"
        );
    }
}

struct RunPhaseFixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    records: PathBuf,
    stand_in: PathBuf,
    calls_log: PathBuf,
    defer_file: PathBuf,
    meta_file: PathBuf,
    meta_dir: PathBuf,
}

fn setup_run_phase_fixture() -> RunPhaseFixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    let records = dir.path().join("records");
    let stand_in = dir.path().join("stand-in");
    let calls_log = dir.path().join("calls.log");
    let defer_file = dir.path().join("defer.jsonl");
    let meta_file = dir.path().join("meta.kv");
    let meta_dir = root.join("target/t3-nextest-metadata");
    std::fs::create_dir_all(root.join("ci/test-health")).unwrap();
    std::fs::create_dir_all(&records).unwrap();
    std::fs::create_dir_all(&stand_in).unwrap();
    std::fs::create_dir_all(&meta_dir).unwrap();

    for script in [
        "t3-run.sh",
        "gate-host.sh",
        "gate-records.sh",
        "gate-variables.sh",
        "output-value.sh",
        "t3-debt.sh",
    ] {
        std::os::unix::fs::symlink(
            repo_root().join("ci").join(script),
            root.join("ci").join(script),
        )
        .unwrap();
    }
    write_executable(
        &root.join("ci/fuzz-nightly.sh"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf 'fuzz-nightly args=%s stage=%s mode=%s\\n' \"$*\" \"${{GOODFETCH_FUZZ_STAGE:-}}\" \"${{GOODFETCH_FUZZ_MODE:-}}\" >>\"{log}\"\n",
            log = calls_log.display(),
        ),
    );
    write_executable(
        &stand_in.join("xtask"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf 'xtask %s\\n' \"$*\" >>\"{log}\"\n\
             if [[ $1 == gate && $2 == phase-checkpoint && $3 == check ]]; then\n\
               printf 'hit=false\\nrestored_junit_files=0\\n'\n\
             elif [[ $1 == gate && $2 == t3 && $3 == phase-plan ]]; then\n\
               printf 'action=reuse\\nreason=cached\\n'\n\
             fi\n",
            log = calls_log.display(),
        ),
    );
    write_executable(&stand_in.join("just"), "#!/usr/bin/env bash\nexit 0\n");

    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &[
            "commit",
            "--quiet",
            "--allow-empty",
            "--no-verify",
            "-m",
            "base",
        ],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    RunPhaseFixture {
        _dir: dir,
        root,
        records,
        stand_in,
        calls_log,
        defer_file,
        meta_file,
        meta_dir,
    }
}

fn invoke_run_phase(fx: &RunPhaseFixture, phase: &str, extra_env: &[(&str, &str)]) -> Output {
    let _ = std::fs::remove_file(&fx.defer_file);
    let _ = std::fs::remove_file(&fx.meta_file);
    let mut cmd = Command::new("bash");
    strip_gate_runtime_env(&mut cmd);
    cmd.current_dir(&fx.root)
        .args([
            "ci/t3-run.sh",
            "--run-phase",
            phase,
            "--mode",
            "quiet-window",
            "--fuzz",
            "deep",
            "--perf",
            "full",
            "--records",
        ])
        .arg(&fx.records)
        .env("GOODFETCH_XTASK_BIN", fx.stand_in.join("xtask"))
        .env("JUST", fx.stand_in.join("just"))
        .env("GOODFETCH_FUZZ_USER", "")
        .env(
            "GOODFETCH_GATE_RUNTIME_T3_DEFER_RECORD_FILE",
            &fx.defer_file,
        )
        .env("GOODFETCH_GATE_RUNTIME_T3_PHASE_META_FILE", &fx.meta_file)
        .env("GOODFETCH_GATE_RUNTIME_T3_META_DIR", &fx.meta_dir);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().unwrap()
}

#[test]
fn t3_run_sh_run_phase_emits_deferred_records_meta_and_honors_fuzz_checkpoint_contract() {
    let fx = setup_run_phase_fixture();

    let fb = invoke_run_phase(&fx, "fuzz-build", &[]);
    assert!(
        fb.status.success(),
        "{}",
        String::from_utf8_lossy(&fb.stderr)
    );
    assert!(
        !fx.defer_file.exists()
            || std::fs::read_to_string(&fx.defer_file)
                .unwrap()
                .trim()
                .is_empty(),
        "fuzz-build must not record fuzz-32 checkpoint"
    );
    let fb_meta = std::fs::read_to_string(&fx.meta_file).unwrap();
    assert!(fb_meta.contains("reused=false") && fb_meta.contains("skipped=false"));

    let fr = invoke_run_phase(
        &fx,
        "fuzz-run",
        &[("GOODFETCH_GATE_RUNTIME_T3_CORES", "32")],
    );
    assert!(
        fr.status.success(),
        "{}",
        String::from_utf8_lossy(&fr.stderr)
    );
    let defer_text = std::fs::read_to_string(&fx.defer_file).unwrap();
    let rec: serde_json::Value = serde_json::from_str(defer_text.trim()).expect("valid JSONL");
    assert_eq!(rec["kind"], "phase-checkpoint");
    assert_eq!(rec["phase"], "fuzz-32");
    assert_eq!(
        rec["extra_env"],
        "GOODFETCH_FUZZ_MODE=deep\nGOODFETCH_FUZZ_TARGET_SECONDS=1800"
    );

    let nt = invoke_run_phase(&fx, "nextest-t3", &[]);
    assert!(
        nt.status.success(),
        "{}",
        String::from_utf8_lossy(&nt.stderr)
    );
    assert!(fx.meta_dir.join("nextest_t3_reused.flag").is_file());
    assert!(
        std::fs::read_to_string(&fx.meta_file)
            .unwrap()
            .contains("reused=true")
    );

    let junit_dir = fx.root.join("target/t3-junit/nextest-t3");
    std::fs::create_dir_all(&junit_dir).unwrap();
    std::fs::write(junit_dir.join("nextest-t3.xml"), "<testsuite/>\n").unwrap();
    let js = invoke_run_phase(
        &fx,
        "junit-scan",
        &[("GOODFETCH_GATE_RUNTIME_T3_PRIOR_VERDICT", "1")],
    );
    assert!(
        js.status.success(),
        "{}",
        String::from_utf8_lossy(&js.stderr)
    );

    let calls = std::fs::read_to_string(&fx.calls_log).unwrap();
    assert!(calls.contains("--phase fuzz-32"), "{calls}");
    assert!(calls.contains("--stage build"), "{calls}");
    assert!(calls.contains("--stage run"), "{calls}");
    assert!(
        calls.contains("results ingest --local --form t3 --tier t3 --status fail"),
        "{calls}"
    );
}

#[cfg(target_os = "linux")]
fn write_real_sigterm_stand_ins(fx: &RunPhaseFixture, pids_dir: &Path, systemd_log: &Path) {
    write_executable(
        &fx.stand_in.join("systemd-run"),
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             while [ \"$#\" -gt 0 ] && [ \"$1\" != \"--\" ]; do shift; done\n\
             if [ \"$#\" -gt 0 ]; then shift; fi\n\
             exec \"$@\"\n",
            log = systemd_log.display(),
        ),
    );
    write_executable(
        &fx.root.join("ci/fuzz-nightly.sh"),
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             sleep 60 &\n\
             gp=$!\n\
             printf '%s\\n' \"$gp\" >\"{pids}/fuzz-build.pid.tmp\"\n\
             mv \"{pids}/fuzz-build.pid.tmp\" \"{pids}/fuzz-build.pid\"\n\
             wait \"$gp\"\n",
            pids = pids_dir.display(),
        ),
    );
    write_executable(
        &fx.stand_in.join("xtask"),
        "#!/usr/bin/env bash\n\
         if [[ $1 == gate && $2 == phase-checkpoint && $3 == check ]]; then\n\
           printf 'hit=false\\nrestored_junit_files=0\\n'\n\
         elif [[ $1 == gate && $2 == t3 && $3 == phase-plan ]]; then\n\
           printf 'action=reuse\\nreason=cached\\n'\n\
         else\n\
           printf 'recorded=true\\n'\n\
         fi\n",
    );
}

#[cfg(target_os = "linux")]
fn spawn_real_sigterm_scheduler(
    fx: &RunPhaseFixture,
    timings: &Path,
    lock_path: &Path,
) -> std::process::Child {
    let commit_out = Command::new("git")
        .current_dir(&fx.root)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .unwrap();
    let commit = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_owned();
    let mut cmd = Command::new(xtask_bin());
    strip_gate_runtime_env(&mut cmd);
    cmd.current_dir(&fx.root)
        .args([
            "gate",
            "t3",
            "schedule",
            "--mode",
            "disjoint-cores",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "deep",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &commit,
            "--timings-file",
            timings.to_str().unwrap(),
            "--phase-runner",
            fx.root.join("ci/t3-run.sh").to_str().unwrap(),
            "--xtask-bin",
            fx.stand_in.join("xtask").to_str().unwrap(),
            "--quiet-share-lock",
            lock_path.to_str().unwrap(),
        ])
        .env("PATH", path_with_stand_in(&fx.stand_in))
        .env("JUST", fx.stand_in.join("just"))
        .env("GOODFETCH_FUZZ_USER", "")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_RUNTIME_T3_SHUTDOWN_GRACE_MS", "1500");
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn sigterm_through_real_t3_run_sh_timeout_reaps_grandchildren_and_frees_lock() {
    let fx = setup_run_phase_fixture();
    let pids_dir = fx.root.join("grandchild-pids");
    let lock_path = fx.root.join("quiet-share.lock");
    let timings = fx.root.join("t3-timings.jsonl");
    let systemd_log = fx.root.join("systemd-run.log");
    std::fs::create_dir_all(&pids_dir).unwrap();
    write_real_sigterm_stand_ins(&fx, &pids_dir, &systemd_log);

    let child = spawn_real_sigterm_scheduler(&fx, &timings, &lock_path);

    let gp_file = pids_dir.join("fuzz-build.pid");
    assert!(
        wait_for_file(&gp_file, Duration::from_secs(15)),
        "real ci/t3-run.sh fuzz-build phase did not start grandchild within 15s"
    );
    let gp_pid: u32 = std::fs::read_to_string(&gp_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(gp_pid));

    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(143),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_pid_alive(gp_pid) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(gp_pid),
        "grandchild under GNU timeout survived SIGTERM"
    );

    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    assert!(lock_file.try_lock().is_ok(), "quiet-share lock still held");

    let timings_text = std::fs::read_to_string(&timings).unwrap_or_default();
    assert!(
        timings_text.lines().any(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .is_ok_and(|v| v["phase"] == "fuzz-build")
        }),
        "interrupted fuzz-build timing row was not flushed:\n{timings_text}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn t3_run_sh_closes_fd8_lock_before_spawning_scheduler() {
    let fx = setup_run_phase_fixture();
    let fd8_marker = fx.root.join("fd8-check.txt");
    let fd8_xtask = fx.stand_in.join("fd8-xtask.sh");
    write_executable(
        &fx.stand_in.join("just"),
        "#!/usr/bin/env bash\n\
         for arg in \"$@\"; do\n\
           if [[ $arg == _test-nextest-prepare ]]; then\n\
             meta_dir=${!#}\n\
             mkdir -p \"$meta_dir\"\n\
             printf 't3\\n' >\"$meta_dir/profile.txt\"\n\
             printf 'dev\\n' >\"$meta_dir/cargo-profile.txt\"\n\
           fi\n\
         done\n\
         exit 0\n",
    );
    write_executable(
        &fd8_xtask,
        &format!(
            "#!/usr/bin/env bash\n\
             if [[ $1 == quarantine ]]; then\n\
               printf '{{\"nextest\":[],\"vitest\":[],\"playwright\":[],\"pytest\":[]}}\\n'\n\
               exit 0\n\
             fi\n\
             if [[ $1 == gate && $2 == t3 && $3 == schedule ]]; then\n\
               if [[ -e /proc/$$/fd/8 ]]; then\n\
                 printf 'LEAKED\\n' >\"{marker}\"\n\
                 exit 1\n\
               fi\n\
               printf 'CLOSED\\n' >\"{marker}\"\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            marker = fd8_marker.display(),
        ),
    );
    let mut fd8_cmd = Command::new("bash");
    strip_gate_runtime_env(&mut fd8_cmd);
    fd8_cmd
        .current_dir(&fx.root)
        .args([
            "ci/t3-run.sh",
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--fuzz",
            "off",
            "--allow-non-main",
            "--no-resume",
            "--stress-base",
            "HEAD",
            "--records",
        ])
        .arg(&fx.records)
        .env("PATH", path_with_stand_in(&fx.stand_in))
        .env("JUST", fx.stand_in.join("just"))
        .env("GOODFETCH_XTASK_BIN", &fd8_xtask)
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_CGROUP", "off");
    let fd8_out = fd8_cmd.output().unwrap();
    assert!(
        fd8_out.status.success(),
        "fd8 check run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&fd8_out.stdout),
        String::from_utf8_lossy(&fd8_out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&fd8_marker)
            .unwrap_or_default()
            .trim(),
        "CLOSED",
        "FD 8 quiet-share lock leaked into xtask child"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn live_perf_stderr_marker_handles_non_utf8_and_narrows_scope_once() {
    let fx = setup_scheduler_fixture();
    let systemctl_log = fx.root.join("systemctl.log");
    let phase_runner = fx.stand_in.join("perf-tail-runner.sh");

    write_executable(
        &fx.stand_in.join("systemctl"),
        &format!(
            "#!/usr/bin/env bash\n\
             if [[ $1 == --user && $2 == is-active ]]; then\n\
               exit 3\n\
             fi\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             exit 0\n",
            log = systemctl_log.display(),
        ),
    );
    let perf_done = fx.root.join("perf-done.marker");
    write_executable(
        &phase_runner,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             phase=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --run-phase) phase=$2; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             if [[ $phase == nextest-t3 ]]; then\n\
               for _ in $(seq 1 100); do\n\
                 [[ -f \"{perf_done}\" ]] && break\n\
                 sleep 0.05\n\
               done\n\
             elif [[ $phase == perf ]]; then\n\
               printf 'binary-line: \\377\\376 non-utf8\\n' >&2\n\
               printf 'goodfetch-perf-tail-active <=2 (active=2)\\n' >&2\n\
               printf 'goodfetch-perf-tail-active <=2 (active=1)\\n' >&2\n\
               : > \"{perf_done}\"\n\
             fi\n",
            perf_done = perf_done.display(),
        ),
    );

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "off",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .output()
    .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr:\n{stderr}");

    let sc_log = std::fs::read_to_string(&systemctl_log).unwrap_or_default();
    let set_prop_lines: Vec<&str> = sc_log
        .lines()
        .filter(|line| line.contains("set-property"))
        .collect();
    assert_eq!(
        set_prop_lines.len(),
        1,
        "expected single-shot systemctl set-property call, got:\n{sc_log}"
    );
    assert!(
        set_prop_lines[0].contains("--user set-property goodfetch-t3-")
            && set_prop_lines[0].contains("-perf.scope AllowedCPUs=30-31"),
        "unexpected systemctl set-property args: {}",
        set_prop_lines[0]
    );

    let perf_log_bytes =
        std::fs::read(fx.records.join("t3-logs").join(&fx.commit).join("perf.log")).unwrap();
    assert!(
        perf_log_bytes.windows(2).any(|w| w == [0xff, 0xfe]),
        "raw non-UTF-8 bytes should be preserved in perf.log"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn constrained_t3_updates_existing_scope_in_place_without_nested_systemd_run() {
    let dir = tempfile::tempdir().unwrap();
    let stand_in = dir.path().join("stand-in");
    let systemd_log = dir.path().join("systemd.log");
    let systemctl_log = dir.path().join("systemctl.log");
    let just_env_log = dir.path().join("just-env.log");
    std::fs::create_dir_all(&stand_in).unwrap();
    write_constrained_stand_ins(&stand_in, &systemd_log, &just_env_log);
    write_executable(
        &stand_in.join("systemctl"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             exit 0\n",
            log = systemctl_log.display(),
        ),
    );

    let script = repo_root().join("ci/test-health/constrained.sh");
    let mut cmd = Command::new("bash");
    strip_gate_runtime_env(&mut cmd);
    cmd.arg(&script)
        .args(["--t3"])
        .env("PATH", path_with_stand_in(&stand_in))
        .env("GOODFETCH_ORDER_SEED", "42")
        .env(
            "GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT",
            "goodfetch-t3-123-0-constrained-shuffled.scope",
        )
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-7")
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS", "32");
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sc_txt = std::fs::read_to_string(&systemctl_log).unwrap_or_default();
    assert!(
        sc_txt.contains(
            "--user set-property --runtime goodfetch-t3-123-0-constrained-shuffled.scope CPUQuota=800% MemoryAccounting=yes"
        ) && sc_txt.contains("AllowedCPUs=0-7"),
        "expected in-place set-property, got:\n{sc_txt}"
    );
    assert!(
        !systemd_log.exists(),
        "must not spawn nested sibling systemd-run scope when T3 scope unit is set"
    );
}

#[test]
fn constrained_t3_exports_docs_axe_separate_to_avoid_duplicating_ts_python_axe_shards() {
    let dir = tempfile::tempdir().unwrap();
    let stand_in = dir.path().join("bin");
    std::fs::create_dir_all(&stand_in).unwrap();
    let env_log = dir.path().join("just-env.log");
    write_executable(
        &stand_in.join("just"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf 'GOODFETCH_DOCS_AXE_SEPARATE=%s\\n' \"${{GOODFETCH_DOCS_AXE_SEPARATE:-}}\" >\"{log}\"\n\
             exit 0\n",
            log = env_log.display(),
        ),
    );
    write_executable(
        &stand_in.join("systemd-run"),
        "#!/usr/bin/env bash\nexit 1\n",
    );

    let script = repo_root().join("ci/test-health/constrained.sh");
    let mut cmd = Command::new("bash");
    strip_gate_runtime_env(&mut cmd);
    cmd.arg(&script)
        .args(["--t3"])
        .env("PATH", path_with_stand_in(&stand_in))
        .env("GOODFETCH_ORDER_SEED", "42");
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env_txt = std::fs::read_to_string(&env_log).unwrap_or_default();
    assert!(
        env_txt.contains("GOODFETCH_DOCS_AXE_SEPARATE=1"),
        "expected constrained.sh --t3 to export GOODFETCH_DOCS_AXE_SEPARATE=1, got:\n{env_txt}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn constrained_t3_unenforced_fallback_fails_closed_or_marks_partial_without_claiming_limits() {
    let dir = tempfile::tempdir().unwrap();
    let script = repo_root().join("ci/test-health/constrained.sh");

    // 1. Both systemctl and systemd-run fail in Linux quiet-window T3 without --allow-partial:
    //    must fail closed (non-zero, `just` NOT invoked), warn on stderr, and NOT record
    //    enforced `cpu_quota` or `memory_high` in `phase-env.json`.
    let fail_bin = dir.path().join("bin-fail");
    std::fs::create_dir_all(&fail_bin).unwrap();
    let just_ran_fail = dir.path().join("just-ran-fail");
    let phase_env_fail = dir.path().join("phase-env-fail.json");
    write_executable(
        &fail_bin.join("just"),
        &format!(
            "#!/usr/bin/env bash\ntouch \"{}\"\nexit 0\n",
            just_ran_fail.display()
        ),
    );
    write_executable(&fail_bin.join("systemctl"), "#!/usr/bin/env bash\nexit 1\n");
    write_executable(
        &fail_bin.join("systemd-run"),
        "#!/usr/bin/env bash\nexit 1\n",
    );

    let run_fail_case = |args: &[&str], seed: &str, env_path: &Path| {
        let mut cmd = Command::new("bash");
        strip_gate_runtime_env(&mut cmd);
        cmd.arg(&script)
            .args(args)
            .env("PATH", path_with_stand_in(&fail_bin))
            .env("GOODFETCH_ORDER_SEED", seed)
            .env("GOODFETCH_T3_MODE", "quiet-window")
            .env("GOODFETCH_PHASE_ENV_PATH", env_path)
            .env(
                "GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT",
                "goodfetch-t3-123-0-constrained-shuffled.scope",
            )
            .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-7")
            .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS", "32")
            .output()
            .unwrap()
    };

    let fail_out = run_fail_case(&["--t3", "--require-cgroup"], "42", &phase_env_fail);
    assert!(
        !fail_out.status.success(),
        "unenforced constrained.sh in Linux quiet-window T3 must fail closed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr)
    );
    assert!(
        !just_ran_fail.exists(),
        "fail-closed constrained.sh must not invoke `just`"
    );
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        fail_stderr.contains("warning:") && fail_stderr.contains("--allow-partial"),
        "expected warning and fail-closed guidance on stderr:\n{fail_stderr}"
    );
    let fail_env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&phase_env_fail).unwrap()).unwrap();
    assert_eq!(fail_env["cgroup_enforcement"], "unenforced", "{fail_env}");
    assert!(fail_env.get("cpu_quota").is_none(), "{fail_env}");
    assert!(fail_env.get("memory_high").is_none(), "{fail_env}");
    assert!(fail_env.get("allowed_cpus").is_none(), "{fail_env}");
    assert_eq!(fail_env["order_seed"], 42, "{fail_env}");
    assert_eq!(fail_env["detect_async_leaks"], true, "{fail_env}");

    // 2. With --allow-partial and --partial-scope-file: warns, records partial-scope reason,
    //    writes `unenforced` without cpu_quota/memory_high, and runs bare `just`.
    let partial_reasons = dir.path().join("partial-scope.reasons");
    let phase_env_partial = dir.path().join("phase-env-partial.json");
    let partial_out = run_fail_case(
        &[
            "--t3",
            "--require-cgroup",
            "--allow-partial",
            "--partial-scope-file",
            partial_reasons.to_str().unwrap(),
        ],
        "43",
        &phase_env_partial,
    );
    assert!(
        partial_out.status.success(),
        "--allow-partial bare fallback should succeed:\nstderr:\n{}",
        String::from_utf8_lossy(&partial_out.stderr)
    );
    assert!(
        just_ran_fail.exists(),
        "--allow-partial fallback should invoke `just`"
    );
    let reasons_txt = std::fs::read_to_string(&partial_reasons).unwrap();
    assert!(
        reasons_txt.contains("constrained-shuffled") && reasons_txt.contains("cgroup"),
        "expected partial-scope reason, got:\n{reasons_txt}"
    );
    let partial_env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&phase_env_partial).unwrap()).unwrap();
    assert_eq!(
        partial_env["cgroup_enforcement"], "unenforced",
        "{partial_env}"
    );
    assert!(partial_env.get("cpu_quota").is_none(), "{partial_env}");
    assert!(partial_env.get("memory_high").is_none(), "{partial_env}");
}

#[cfg(target_os = "linux")]
#[test]
fn constrained_t3_enforced_happy_paths_record_effective_limits_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let script = repo_root().join("ci/test-health/constrained.sh");

    // 1. `systemctl set-property` succeeds -> records `systemctl-set-property` + applied limits.
    let systemctl_bin = dir.path().join("bin-systemctl");
    std::fs::create_dir_all(&systemctl_bin).unwrap();
    let phase_env_systemctl = dir.path().join("phase-env-systemctl.json");
    write_executable(&systemctl_bin.join("just"), "#!/usr/bin/env bash\nexit 0\n");
    write_executable(
        &systemctl_bin.join("systemctl"),
        "#!/usr/bin/env bash\nexit 0\n",
    );
    write_executable(
        &systemctl_bin.join("systemd-run"),
        "#!/usr/bin/env bash\nexit 1\n",
    );

    let mut systemctl_cmd = Command::new("bash");
    strip_gate_runtime_env(&mut systemctl_cmd);
    let systemctl_out = systemctl_cmd
        .arg(&script)
        .args(["--t3", "--require-cgroup"])
        .env("PATH", path_with_stand_in(&systemctl_bin))
        .env("GOODFETCH_ORDER_SEED", "44")
        .env("GOODFETCH_T3_MODE", "quiet-window")
        .env("GOODFETCH_PHASE_ENV_PATH", &phase_env_systemctl)
        .env(
            "GOODFETCH_GATE_RUNTIME_T3_SCOPE_UNIT",
            "goodfetch-t3-123-0-constrained-shuffled.scope",
        )
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-7")
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS", "32")
        .output()
        .unwrap();
    assert!(
        systemctl_out.status.success(),
        "systemctl enforced happy path should succeed:\nstderr:\n{}",
        String::from_utf8_lossy(&systemctl_out.stderr)
    );
    let systemctl_env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&phase_env_systemctl).unwrap()).unwrap();
    assert_eq!(
        systemctl_env["cgroup_enforcement"], "systemctl-set-property",
        "{systemctl_env}"
    );
    assert_eq!(systemctl_env["allowed_cpus"], "0-7", "{systemctl_env}");
    assert_eq!(systemctl_env["cpu_quota"], "800%", "{systemctl_env}");
    assert!(
        systemctl_env["memory_high"].as_str().is_some(),
        "{systemctl_env}"
    );

    // 2. `systemd-run --user --scope` succeeds -> records `systemd-run-scope` + applied limits.
    let scope_bin = dir.path().join("bin-systemd-run");
    std::fs::create_dir_all(&scope_bin).unwrap();
    let phase_env_scope = dir.path().join("phase-env-systemd-run.json");
    let scope_log = dir.path().join("sd.log");
    let just_log = dir.path().join("just.log");
    write_constrained_stand_ins(&scope_bin, &scope_log, &just_log);
    write_executable(
        &scope_bin.join("systemctl"),
        "#!/usr/bin/env bash\nexit 1\n",
    );

    let mut scope_cmd = Command::new("bash");
    strip_gate_runtime_env(&mut scope_cmd);
    let scope_out = scope_cmd
        .arg(&script)
        .args(["--t3", "--require-cgroup"])
        .env("PATH", path_with_stand_in(&scope_bin))
        .env("GOODFETCH_ORDER_SEED", "45")
        .env("GOODFETCH_T3_MODE", "quiet-window")
        .env("GOODFETCH_PHASE_ENV_PATH", &phase_env_scope)
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_ALLOWED_CPUS", "0-7")
        .env("GOODFETCH_GATE_RUNTIME_CONSTRAINED_HOST_CPUS", "32")
        .output()
        .unwrap();
    assert!(
        scope_out.status.success(),
        "systemd-run enforced happy path should succeed:\nstderr:\n{}",
        String::from_utf8_lossy(&scope_out.stderr)
    );
    let scope_env: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&phase_env_scope).unwrap()).unwrap();
    assert_eq!(
        scope_env["cgroup_enforcement"], "systemd-run-scope",
        "{scope_env}"
    );
    assert_eq!(scope_env["allowed_cpus"], "0-7", "{scope_env}");
    assert_eq!(scope_env["cpu_quota"], "800%", "{scope_env}");
    assert!(scope_env["memory_high"].as_str().is_some(), "{scope_env}");
}

#[cfg(target_os = "linux")]
#[test]
fn post_phase_scope_reaping_and_parent_bindsto_lifecycle() {
    let fx = setup_scheduler_fixture();
    let systemd_log = fx.root.join("systemd-run.log");
    let systemctl_log = fx.root.join("systemctl.log");
    let cg_root = fx.root.join("fake-cg");
    let lingering_cg =
        cg_root.join("user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/lingering");
    std::fs::create_dir_all(&lingering_cg).unwrap();
    std::fs::write(lingering_cg.join("cgroup.procs"), "424242\n424243\n").unwrap();
    let proc_cg = fx.root.join("proc-cgroup");
    std::fs::write(
        &proc_cg,
        "0::/user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/goodfetch-parent-99.scope\n",
    )
    .unwrap();

    write_executable(
        &fx.stand_in.join("systemd-run"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             while [[ $# -gt 0 ]]; do\n\
               if [[ $1 == -- ]]; then shift; break; fi\n\
               shift\n\
             done\n\
             exec \"$@\"\n",
            log = systemd_log.display(),
        ),
    );
    write_executable(
        &fx.stand_in.join("systemctl"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             if [[ $2 == is-active ]]; then\n\
               unit=$4\n\
               if [[ $unit == goodfetch-parent-99.scope || $unit == *constrained-shuffled.scope ]]; then\n\
                 exit 0\n\
               fi\n\
               exit 3\n\
             fi\n\
             if [[ $2 == show ]]; then\n\
               printf '/user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/lingering\\n'\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            log = systemctl_log.display(),
        ),
    );
    let phase_runner = fx.stand_in.join("phase-runner.sh");
    write_executable(&phase_runner, "#!/usr/bin/env bash\nexit 0\n");

    let mut cmd = schedule_command(
        &fx,
        &[
            "--mode",
            "disjoint-cores",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "off",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--xtask-bin",
            xtask_bin().to_str().unwrap(),
            "--no-resume",
        ],
    );
    cmd.env("GATE_PROC_CGROUP", &proc_cg)
        .env("GATE_CGROUP_ROOT", &cg_root);
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "scheduler failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    let sd_txt = std::fs::read_to_string(&systemd_log).unwrap();
    assert!(
        sd_txt.contains("-p CollectMode=inactive-or-failed"),
        "expected CollectMode=inactive-or-failed on systemd-run, got:\n{sd_txt}"
    );
    assert!(
        sd_txt.contains("-p BindsTo=goodfetch-parent-99.scope")
            && sd_txt.contains("-p After=goodfetch-parent-99.scope"),
        "expected BindsTo/After parent user scope, got:\n{sd_txt}"
    );

    let systemctl_txt = std::fs::read_to_string(&systemctl_log).unwrap();
    assert!(
        systemctl_txt.lines().any(|l| {
            l.starts_with("--user kill -s KILL --kill-who=all ")
                && l.ends_with("-constrained-shuffled.scope")
        }),
        "expected lingering constrained-shuffled scope to be killed post-exit, got:\n{systemctl_txt}"
    );
    assert!(
        stderr.contains("still active after exit") && stderr.contains("424242,424243"),
        "expected warning with lingering PIDs on stderr, got:\n{stderr}"
    );
}

#[cfg(unix)]
#[test]
fn t3_phase_meta_and_metrology_junit_cli_delegate_from_t3_run_sh_with_stub_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = repo_root();

    // 1. Real CLI `xtask gate t3 phase-meta`
    let meta_out = Command::new(xtask_bin())
        .current_dir(root)
        .args([
            "gate",
            "t3",
            "phase-meta",
            "--mode",
            "quiet-window",
            "--fuzz-mode",
            "deep",
            "--cpus",
            "32",
        ])
        .output()
        .unwrap();
    assert!(
        meta_out.status.success(),
        "phase-meta failed: {}",
        String::from_utf8_lossy(&meta_out.stderr)
    );
    let meta_stdout = String::from_utf8_lossy(&meta_out.stdout);
    for expected in [
        "serial_phases=nextest-t3 ",
        "junit_phases=nextest-t3 ",
        "timeout.nextest-t3=2400",
        "timeout.junit-scan=900",
        "kill_after.fuzz-32=360",
        "kill_after.nextest-t3=30",
        "fuzz_target_count=",
        "fuzz_target_seconds=",
    ] {
        assert!(
            meta_stdout.contains(expected),
            "expected `{expected}` in phase-meta output:\n{meta_stdout}"
        );
    }

    // 2. Real CLI `xtask gate t3 write-metrology-junit`
    let pass_xml_path = dir.path().join("cli/counts-deep/metrology-counts-deep.xml");
    let pass_out = Command::new(xtask_bin())
        .current_dir(root)
        .args([
            "gate",
            "t3",
            "write-metrology-junit",
            "--phase",
            "counts-deep",
            "--status",
            "0",
            "--out",
            pass_xml_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        pass_out.status.success(),
        "write-metrology-junit pass failed: {}",
        String::from_utf8_lossy(&pass_out.stderr)
    );
    let pass_xml = std::fs::read_to_string(&pass_xml_path).unwrap();
    assert!(
        pass_xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>")
            && pass_xml
                .contains(r#"<testsuite name="t3.metrology" tests="1" failures="0" errors="0">"#)
            && pass_xml
                .contains(r#"<testcase classname="t3.metrology" name="counts-deep" time="0"/>"#),
        "unexpected pass metrology XML:\n{pass_xml}"
    );

    let fail_xml_path = dir.path().join("cli/perf/metrology-perf.xml");
    let fail_out = Command::new(xtask_bin())
        .current_dir(root)
        .args([
            "gate",
            "t3",
            "write-metrology-junit",
            "--phase",
            "perf",
            "--status",
            "2",
            "--out",
            fail_xml_path.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        fail_out.status.success(),
        "write-metrology-junit fail failed: {}",
        String::from_utf8_lossy(&fail_out.stderr)
    );
    let fail_xml = std::fs::read_to_string(&fail_xml_path).unwrap();
    assert!(
        fail_xml.contains(r#"failures="1""#)
            && fail_xml
                .contains(r#"<failure message="T3 metrology phase perf exited with status 2"/>"#),
        "unexpected fail metrology XML:\n{fail_xml}"
    );

    // 3. `ci/t3-run.sh` delegates cleanly to real `GOODFETCH_XTASK_BIN`, honors xtask values over
    //    fallback defaults (sentinel stub), AND falls back on empty stub.
    let empty_stub = dir.path().join("empty-xtask");
    write_executable(&empty_stub, "#!/usr/bin/env bash\nexit 0\n");
    let sentinel_stub = dir.path().join("sentinel-xtask");
    write_executable(
        &sentinel_stub,
        "#!/usr/bin/env bash\n\
         if [[ ${1:-} == gate && ${2:-} == t3 && ${3:-} == phase-meta ]]; then\n\
           printf 'serial_phases=nextest-t3\\njunit_phases=custom-phase\\ntimeout.nextest-t3=4242\\nkill_after.fuzz-run=777\\nfuzz_target_seconds=555\\n'\n\
         fi\n",
    );
    let mut bash = Command::new("bash");
    strip_gate_runtime_env(&mut bash);
    let shell_out = bash
        .current_dir(root)
        .env("REAL_XTASK", xtask_bin())
        .env("EMPTY_STUB", &empty_stub)
        .env("SENTINEL_STUB", &sentinel_stub)
        .env("WORK_DIR", dir.path())
        .args([
            "-c",
            r#"
            set -euo pipefail
            eval "$(awk '/^phase_timeout_seconds\(\)/,/^}/' ci/t3-run.sh)"
            eval "$(awk '/^phase_kill_after_seconds\(\)/,/^}/' ci/t3-run.sh)"
            eval "$(awk '/^junit_producing_phases_recorded\(\)/,/^}/' ci/t3-run.sh)"
            eval "$(awk '/^emit_metrology_junit_if_missing\(\)/,/^}/' ci/t3-run.sh)"
            eval "$(awk '/^checkpoint_name_for_phase\(\)/,/^checkpoint_check\(\)/' ci/t3-run.sh | sed '$d')"

            for label in real sentinel stub; do
              if [[ $label == real ]]; then
                export GOODFETCH_XTASK_BIN="$REAL_XTASK"
              elif [[ $label == sentinel ]]; then
                export GOODFETCH_XTASK_BIN="$SENTINEL_STUB"
              else
                export GOODFETCH_XTASK_BIN="$EMPTY_STUB"
              fi
              t3_junit_dir="$WORK_DIR/junit-$label"
              mkdir -p "$t3_junit_dir/perf" "$t3_junit_dir/custom-phase"
              printf '{"phase":"perf","exit_status":0}\n' >"$t3_junit_dir/perf/phase-exit.json"
              printf '{"phase":"custom-phase","exit_status":0}\n' >"$t3_junit_dir/custom-phase/phase-exit.json"
              emit_metrology_junit_if_missing "counts-deep" 0
              emit_metrology_junit_if_missing "perf" 2
              fuzz_mode="deep"
              gate_cores=16
              printf '%s:to=%s ka=%s jp=%s fz=%s xml_decl=%s\n' \
                "$label" \
                "$(phase_timeout_seconds nextest-t3)" \
                "$(phase_kill_after_seconds fuzz-run)" \
                "$(junit_producing_phases_recorded)" \
                "$(realized_fuzz_target_seconds)" \
                "$(head -n 1 "$t3_junit_dir/counts-deep/metrology-counts-deep.xml")"
            done
            "#,
        ])
        .output()
        .unwrap();
    assert!(
        shell_out.status.success(),
        "shell delegation probe failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&shell_out.stdout),
        String::from_utf8_lossy(&shell_out.stderr)
    );
    let shell_stdout = String::from_utf8_lossy(&shell_out.stdout);
    assert!(
        shell_stdout.contains(
            "real:to=2400 ka=360 jp=perf fz=1200 xml_decl=<?xml version=\"1.0\" encoding=\"UTF-8\"?>"
        ),
        "expected real xtask delegation output, got:\n{shell_stdout}"
    );
    assert!(
        shell_stdout
            .contains("sentinel:to=4242 ka=777 jp=custom-phase fz=555 xml_decl=<testsuites"),
        "expected sentinel xtask values to win over shell fallback, got:\n{shell_stdout}"
    );
    assert!(
        shell_stdout.contains("stub:to=2400 ka=360 jp=perf fz=1200 xml_decl=<testsuites"),
        "expected stub fallback output, got:\n{shell_stdout}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn hard_disk_floor_veto_fails_closed_when_alone_without_spawning_phase() {
    let fx = setup_scheduler_fixture();
    let ran_marker = fx.root.join("phase-ran.marker");
    let phase_runner = fx.stand_in.join("fail-closed-runner.sh");
    write_executable(
        &phase_runner,
        &format!(
            "#!/usr/bin/env bash\nprintf 'ran\\n' >> \"{}\"\nexit 0\n",
            ran_marker.display()
        ),
    );

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "off",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--min-free-gb",
            "9999999",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .output()
    .unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected fail-closed exit 1 on hard disk-floor violation:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("hard disk-floor veto") && stderr.contains("free disk"),
        "expected hard disk-floor veto message on stderr:\n{stderr}"
    );
    assert!(
        !ran_marker.exists(),
        "phase runner must never be spawned when solo hard disk-floor veto triggers"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn scoped_fuzz_sigkill_runs_both_scope_kill_and_sudo_fuzz_user_fallback() {
    let fx = setup_scheduler_fixture();
    let pids_dir = fx.root.join("fuzz-pids");
    let systemctl_log = fx.root.join("systemctl.log");
    let sudo_log = fx.root.join("sudo.log");
    let phase_runner = fx.stand_in.join("fuzz-term-ignoring-runner.sh");
    std::fs::create_dir_all(&pids_dir).unwrap();

    write_executable(
        &fx.stand_in.join("systemctl"),
        &format!(
            "#!/usr/bin/env bash\n\
             if [[ $2 == is-active ]]; then exit 3; fi\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             exit 0\n",
            log = systemctl_log.display(),
        ),
    );
    write_executable(
        &fx.stand_in.join("sudo"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             exit 0\n",
            log = sudo_log.display(),
        ),
    );
    write_executable(
        &phase_runner,
        &format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             phase=\"\"\n\
             while [[ $# -gt 0 ]]; do\n\
               case \"$1\" in\n\
                 --run-phase) phase=$2; shift 2 ;;\n\
                 *) shift ;;\n\
               esac\n\
             done\n\
             if [[ $phase == fuzz-build ]]; then\n\
               trap '' TERM\n\
               sleep 60 &\n\
               bg_pid=$!\n\
               printf '%s\\n' \"$bg_pid\" >\"{pids}/fuzz-build.pid.tmp\"\n\
               mv \"{pids}/fuzz-build.pid.tmp\" \"{pids}/fuzz-build.pid\"\n\
               wait \"$bg_pid\"\n\
             fi\n",
            pids = pids_dir.display(),
        ),
    );

    let child = schedule_command(
        &fx,
        &[
            "--mode",
            "quiet-window",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "deep",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--timings-file",
            fx.timings.to_str().unwrap(),
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--no-resume",
        ],
    )
    .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
    .env("GOODFETCH_GATE_RUNTIME_T3_SHUTDOWN_GRACE_MS", "150")
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();

    let fuzz_pid_file = pids_dir.join("fuzz-build.pid");
    assert!(
        wait_for_file(&fuzz_pid_file, Duration::from_secs(10)),
        "fuzz-build did not start within 10s"
    );
    let fuzz_grandchild: u32 = std::fs::read_to_string(&fuzz_pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(is_pid_alive(fuzz_grandchild));

    assert!(
        Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(143));

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_pid_alive(fuzz_grandchild) {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !is_pid_alive(fuzz_grandchild),
        "fuzz grandchild survived SIGKILL escalation"
    );

    let sc_txt = std::fs::read_to_string(&systemctl_log).unwrap_or_default();
    assert!(
        sc_txt.lines().any(|l| {
            l.starts_with("--user kill -s KILL --kill-who=all goodfetch-t3-")
                && l.ends_with("-fuzz-build.scope")
        }),
        "expected systemctl scope kill for fuzz-build, got:\n{sc_txt}"
    );
    let sudo_txt = std::fs::read_to_string(&sudo_log).unwrap_or_default();
    assert!(
        sudo_txt
            .lines()
            .any(|l| l.starts_with("-n -u goodfetch-fuzz kill -KILL -- -")),
        "expected scoped fuzz SIGKILL fallback via sudo -n -u goodfetch-fuzz kill -KILL, got:\n{sudo_txt}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reap_lingering_fuzz_scope_after_exit_falls_back_to_sudo_for_remaining_pids() {
    let fx = setup_scheduler_fixture();
    let systemctl_log = fx.root.join("systemctl.log");
    let sudo_log = fx.root.join("sudo.log");
    let cg_root = fx.root.join("fake-cg");
    let lingering_cg = cg_root
        .join("user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/lingering-fuzz");
    std::fs::create_dir_all(&lingering_cg).unwrap();
    std::fs::write(lingering_cg.join("cgroup.procs"), "515151\n515152\n").unwrap();

    write_executable(
        &fx.stand_in.join("systemctl"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             if [[ $2 == is-active ]]; then\n\
               if [[ $4 == *-fuzz-build.scope ]]; then exit 0; fi\n\
               exit 3\n\
             fi\n\
             if [[ $2 == show ]]; then\n\
               printf '/user.slice/user-1000.slice/user@1000.service/goodfetch-gate.slice/lingering-fuzz\\n'\n\
               exit 0\n\
             fi\n\
             exit 0\n",
            log = systemctl_log.display(),
        ),
    );
    write_executable(
        &fx.stand_in.join("sudo"),
        &format!(
            "#!/usr/bin/env bash\n\
             printf '%s\\n' \"$*\" >>\"{log}\"\n\
             exit 0\n",
            log = sudo_log.display(),
        ),
    );
    let phase_runner = fx.stand_in.join("noop-runner.sh");
    write_executable(&phase_runner, "#!/usr/bin/env bash\nexit 0\n");

    let out = schedule_command(
        &fx,
        &[
            "--mode",
            "disjoint-cores",
            "--schedule",
            "lanes",
            "--fuzz-mode",
            "deep",
            "--cpus",
            "0-31",
            "--mem-available-gib",
            "100",
            "--records",
            fx.records.to_str().unwrap(),
            "--commit",
            &fx.commit,
            "--phase-runner",
            phase_runner.to_str().unwrap(),
            "--xtask-bin",
            xtask_bin().to_str().unwrap(),
            "--no-resume",
        ],
    )
    .env("GOODFETCH_FUZZ_USER", "goodfetch-fuzz")
    .env("GATE_CGROUP_ROOT", &cg_root)
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "scheduler failed:\nstderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let sudo_txt = std::fs::read_to_string(&sudo_log).unwrap_or_default();
    assert!(
        sudo_txt
            .lines()
            .any(|l| l == "-n -u goodfetch-fuzz kill -KILL -- 515151 515152"),
        "expected lingering fuzz scope reap to fall back to sudo kill -KILL on remaining PIDs, got:\n{sudo_txt}"
    );
}
