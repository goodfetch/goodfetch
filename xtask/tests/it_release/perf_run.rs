//! `xtask perf run`, under the deny (ADR 0071, amended 2026-12-04): it
//! measures all uncached base, head, and reference targets in one bounded
//! wait-any token pool (isolated `GUNGRAUN_HOME`, no `--baseline` flags,
//! joined in `xtask`), then runs each new benchmark 20 more times filtered by
//! benchmark module path (`--bench <name> -- <filter>`) for its admission.
//! A stand-in Cargo, a shell script, plays `cargo bench` here, so these tests
//! run on Unix only.

use std::os::unix::fs::PermissionsExt as _;

use crate::common::workspace::Workspace;
use crate::perf::{bench_summary, metric};

const TARGET: &str = "goodfetch-frontier/instructions";
const FILTER: &str = "instructions::frontier::push";

/// A stand-in for `cargo bench` that prints one new benchmark's gungraun
/// summary. Rejects any legacy `--baseline`/`--save-baseline` flag. An
/// admission run (identified by `GUNGRAUN_HOME` containing `admission-gungraun`)
/// asserts the exact benchmark module-path filter is passed and waits until
/// another admission run overlaps beside it.
fn stand_in_cargo(workspace: &Workspace) -> std::path::PathBuf {
    let summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        FILTER,
        None,
        &[metric("Ir", None, Some(1_000_000))],
    );
    workspace.write("stand-in/summary.jsonl", format!("{summary}\n").as_bytes());
    let folder = workspace.path().join("stand-in");
    let runs = folder.join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *--baseline=*|*--save-baseline=*)
    echo "unexpected legacy baseline flag: $*" >&2
    exit 1
    ;;
esac
case "$GUNGRAUN_HOME" in
  *admission-gungraun*)
    case "$*" in
      *"-- {filter}"*) ;;
      *)
        echo "expected benchmark-name filter '{filter}' in admission args: $*" >&2
        exit 1
        ;;
    esac
    touch "{runs}/running.$$"
    waited=0
    until [ -e "{runs}/overlapped" ]; do
      if [ "$(ls "{runs}" | grep -c '^running\.')" -gt 1 ]; then
        touch "{runs}/overlapped"
      elif [ "$waited" -ge 200 ]; then
        echo "no other admission run started beside this one" >&2
        exit 1
      else
        sleep 0.05
        waited=$((waited + 1))
      fi
    done
    rm "{runs}/running.$$"
    ;;
esac
cat "{summary}"
"#,
        filter = FILTER,
        runs = runs.display(),
        summary = folder.join("summary.jsonl").display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    cargo
}

#[test]
fn admission_runs_several_runs_at_once_and_admits_on_all_20() {
    let workspace = Workspace::from_fixture("empty");
    let base = workspace.commit_all();
    let cargo = stand_in_cargo(&workspace);
    let plan = serde_json::json!({
        "base": base,
        "head_targets": [TARGET],
        "base_targets": [],
        "target_directory": workspace.path().join("target"),
    });
    workspace.write(
        "target/perf/plan.json",
        serde_json::to_vec(&plan).unwrap().as_slice(),
    );

    let outcome = workspace.xtask_with_env(&["perf", "run"], &[("CARGO", cargo.as_os_str())]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        outcome
            .stderr
            .matches("goodfetch-perf-tail-active <=2")
            .count(),
        1,
        "tail marker must fire exactly once even when admission runs:\n{}",
        outcome.stderr
    );
}

/// The targets the base and the head measure, each one benchmark.
const MEASURED: [(&str, &str); 3] = [
    (
        "goodfetch-frontier/instructions",
        "instructions::frontier::push",
    ),
    ("goodfetch-frontier/heap", "heap::frontier::push"),
    ("goodfetch-frontier/admission", "admission::frontier::push"),
];

/// A stand-in for `cargo bench` that rejects legacy `--baseline`/`--save-baseline`
/// flags, identifies the side from `$CARGO_TARGET_DIR`, verifies base and head
/// targets run concurrently inside ONE merged pool with isolated `GUNGRAUN_HOME`
/// directories, and emits `new`-only summaries so `xtask` joins them directly.
fn measuring_cargo(workspace: &Workspace) -> std::path::PathBuf {
    let folder = workspace.path().join("stand-in");
    let runs = folder.join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    for (target, module) in MEASURED {
        let package = "crates/foxhound/goodfetch-frontier";
        let name = target.replace('/', "-");
        let base = bench_summary(package, module, None, &[metric("Ir", None, Some(1_000))]);
        let head = bench_summary(package, module, None, &[metric("Ir", None, Some(1_020))]);
        workspace.write(
            &format!("stand-in/{name}.base.jsonl"),
            format!("{base}\n").as_bytes(),
        );
        workspace.write(
            &format!("stand-in/{name}.head.jsonl"),
            format!("{head}\n").as_bytes(),
        );
    }
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *--baseline=*|*--save-baseline=*)
    echo "unexpected legacy baseline flag: $*" >&2
    exit 1
    ;;
esac
package="" bench=""
while [ $# -gt 0 ]; do
  case "$1" in
    --package) package=$2; shift ;;
    --bench) bench=$2; shift ;;
  esac
  shift
done
case "$CARGO_TARGET_DIR" in
  */perf-base) side=base ;;
  *) side=head ;;
esac
echo "$GUNGRAUN_HOME" >> "{runs}/homes.log"
name="$package-$bench"
touch "{runs}/running.$side.$name"
waited=0
until [ -e "{runs}/pooled" ]; do
  base_n=$(ls "{runs}" | grep -c '^running\.base\.')
  head_n=$(ls "{runs}" | grep -c '^running\.head\.')
  if [ "$base_n" -ge 1 ] && [ "$head_n" -ge 1 ]; then
    touch "{runs}/pooled"
  elif [ "$waited" -ge 200 ]; then
    echo "base and head did not overlap in one merged pool" >&2
    exit 1
  else
    sleep 0.05
    waited=$((waited + 1))
  fi
done
rm "{runs}/running.$side.$name"
cat "{folder}/$name.$side.jsonl"
"#,
        runs = runs.display(),
        folder = folder.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    cargo
}

/// Base and head targets run concurrently in one bounded wait-any pool without
/// `--save-baseline`/`--baseline`, each in an isolated `GUNGRAUN_HOME`,
/// preserving plan order in `base.jsonl` and `head.jsonl`, joining in `xtask`,
/// and emitting the tail marker when the pool drains to `<= 2` active runs.
#[test]
fn base_and_head_targets_run_in_one_pool_and_join_in_xtask() {
    let workspace = Workspace::from_fixture("empty");
    let base = workspace.commit_all();
    let cargo = measuring_cargo(&workspace);
    let targets: Vec<&str> = MEASURED.iter().map(|(target, _)| *target).collect();
    let plan = serde_json::json!({
        "base": base,
        "head_targets": targets,
        "base_targets": targets,
        "target_directory": workspace.path().join("target"),
    });
    workspace.write(
        "target/perf/plan.json",
        serde_json::to_vec(&plan).unwrap().as_slice(),
    );
    workspace.write("target/perf-base-tree/Cargo.toml", b"");

    let outcome = workspace.xtask_with_env(
        &["perf", "run"],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.findings(), vec![]);
    assert!(
        outcome.stdout.contains("+2.00%"),
        "expected joined +2.00% delta in comparison table:\n{}",
        outcome.stdout
    );
    assert!(
        outcome.stderr.contains("goodfetch-perf-tail-active <=2"),
        "expected tail marker on stderr:\n{}",
        outcome.stderr
    );
    let homes: Vec<String> = String::from_utf8(workspace.read("stand-in/runs/homes.log").unwrap())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    let unique_homes: std::collections::BTreeSet<&String> = homes.iter().collect();
    assert_eq!(
        unique_homes.len(),
        MEASURED.len() * 2,
        "every base and head target must use an isolated GUNGRAUN_HOME: {homes:?}"
    );
    for side in ["base", "head"] {
        let report = String::from_utf8(
            workspace
                .read(&format!("target/perf/{side}.jsonl"))
                .unwrap(),
        )
        .unwrap();
        let expected: String = MEASURED
            .iter()
            .map(|(target, _)| {
                String::from_utf8(
                    workspace
                        .read(&format!(
                            "stand-in/{}.{side}.jsonl",
                            target.replace('/', "-")
                        ))
                        .unwrap(),
                )
                .unwrap()
            })
            .collect();
        assert_eq!(report, expected, "{side}");
    }
}

/// Unchanged head bench executables reuse the SHA-256 executable cache without
/// invoking `cargo bench`, while `GOODFETCH_PERF_CACHE_SHADOW=1` re-measures
/// and fails loudly when the measured count drifts past `0.5%`.
#[test]
fn head_executable_sha256_cache_reuses_and_shadow_mode_catches_drift() {
    let workspace = Workspace::from_fixture("empty");
    let base = workspace.commit_all();
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let head_log = folder.join("head-calls.log");
    let base_summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        FILTER,
        None,
        &[metric("Ir", None, Some(100_000))],
    );
    let head_v1 = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        FILTER,
        None,
        &[metric("Ir", None, Some(100_000))],
    );
    let head_drift = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        FILTER,
        None,
        &[metric("Ir", None, Some(101_000))],
    );
    std::fs::write(folder.join("base.jsonl"), format!("{base_summary}\n")).unwrap();
    std::fs::write(folder.join("head.jsonl"), format!("{head_v1}\n")).unwrap();
    std::fs::write(folder.join("head-drift.jsonl"), format!("{head_drift}\n")).unwrap();

    let script = format!(
        r#"#!/bin/sh
case "$CARGO_TARGET_DIR" in
  */perf-base)
    cat "{folder}/base.jsonl"
    ;;
  *)
    echo "head-run" >> "{head_log}"
    if [ "${{TEST_HEAD_DRIFT:-0}}" = "1" ]; then
      cat "{folder}/head-drift.jsonl"
    else
      cat "{folder}/head.jsonl"
    fi
    ;;
esac
"#,
        folder = folder.display(),
        head_log = head_log.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cache_file = workspace.path().join("local-cache/perf-cache.json");
    let fp = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let plan = serde_json::json!({
        "base": base,
        "head_targets": [TARGET],
        "base_targets": [TARGET],
        "head_executable_hashes": {
            (TARGET): "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
        },
        "target_directory": workspace.path().join("target"),
        "reference_cache": cache_file,
    });
    workspace.write(
        "target/perf/plan.json",
        serde_json::to_vec(&plan).unwrap().as_slice(),
    );
    workspace.write("target/perf-base-tree/Cargo.toml", b"");

    // 1. Cold run measures head and populates the head executable SHA-256 cache.
    let cold = workspace.xtask_with_env(
        &["perf", "run", "--host-fingerprint", fp],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(cold.code, 0, "{}", cold.stderr);
    assert_eq!(
        std::fs::read_to_string(&head_log).unwrap().lines().count(),
        1
    );

    // 2. Warm run with identical executable SHA-256 reuses cache with ZERO head calls.
    let warm = workspace.xtask_with_env(
        &["perf", "run", "--host-fingerprint", fp],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(warm.code, 0, "{}", warm.stderr);
    assert_eq!(
        std::fs::read_to_string(&head_log).unwrap().lines().count(),
        1,
        "unchanged head executable SHA-256 must skip re-measuring"
    );

    // 3. Shadow mode re-measures on cache hit and fails loudly on +1.0% (> 0.5%) drift.
    let shadow = workspace.xtask_with_env(
        &["perf", "run", "--host-fingerprint", fp],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_CACHE_SHADOW", std::ffi::OsStr::new("1")),
            ("TEST_HEAD_DRIFT", std::ffi::OsStr::new("1")),
        ],
    );
    assert_ne!(shadow.code, 0, "shadow mode must fail loudly on >0.5% diff");
    assert!(
        shadow.stderr.contains("perf cache shadow mismatch"),
        "expected explicit shadow mismatch error:\n{}",
        shadow.stderr
    );
}

fn setup_size_limit_workspace() -> (Workspace, std::path::PathBuf) {
    let workspace = Workspace::from_fixture("empty");
    let base = workspace.commit_all();
    let cargo = measuring_cargo(&workspace);
    let targets: Vec<&str> = MEASURED.iter().map(|(target, _)| *target).collect();
    let plan = serde_json::json!({
        "base": base,
        "head_targets": targets,
        "base_targets": targets,
        "target_directory": workspace.path().join("target"),
    });
    workspace.write(
        "target/perf/plan.json",
        serde_json::to_vec(&plan).unwrap().as_slice(),
    );
    workspace.write("target/perf-base-tree/Cargo.toml", b"");
    workspace.write(".size-limit.json", b"[]");
    workspace.write("target/perf-base-tree/.size-limit.json", b"[]");

    let expected_modules = std::fs::canonicalize(workspace.path())
        .unwrap()
        .join("node_modules");
    let bin = workspace.path().join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("size-limit");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
set -e
case ":$NODE_PATH:" in
  *:{modules}:*) ;;
  *) echo "missing head node_modules in NODE_PATH: $NODE_PATH" >&2; exit 1 ;;
esac
cwd=$(pwd)
case "$cwd" in
  */perf-base-tree) side=base ;;
  *) side=head ;;
esac
if [ "${{TEST_SIZE_BREACH:-0}}" = "1" ] && [ "$side" = "head" ]; then
  printf '[{{"name":"collie-client","passed":false,"size":90000,"sizeLimit":83968}}]\n'
  exit 1
fi
if [ "${{TEST_BASE_BREACH:-0}}" = "1" ] && [ "$side" = "base" ]; then
  printf '[{{"name":"collie-client","passed":false,"size":90000,"sizeLimit":83968}}]\n'
  exit 1
fi
printf '[{{"name":"collie-client","passed":true,"size":42000,"sizeLimit":83968}}]\n'
"#,
            modules = expected_modules.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (workspace, cargo)
}

fn assert_size_limit_artifacts(workspace: &Workspace, summary_path: &std::path::Path) {
    assert!(
        !workspace.path().join("target/perf/reference").exists(),
        "head ceiling breach must still remove target/perf/reference worktree"
    );
    assert!(
        workspace
            .path()
            .join("target/junit/perf-figures.json")
            .is_file(),
        "head ceiling breach must still write target/junit/perf-figures.json"
    );
    assert!(
        summary_path.is_file(),
        "head ceiling breach must still write summary file"
    );
    assert!(
        std::fs::symlink_metadata(workspace.path().join("target/perf-base-tree/node_modules"))
            .is_err(),
        "perf run must create zero node_modules symlinks even when size-limit fails"
    );
}

#[test]
fn perf_run_uses_node_path_for_size_limit_and_fails_closed_on_ceiling_breach() {
    let (workspace, cargo) = setup_size_limit_workspace();

    // 1. Passing size-limit uses NODE_PATH and creates zero node_modules symlinks in base worktree.
    let passing = workspace.xtask_with_env(
        &["perf", "run"],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
        ],
    );
    assert_eq!(passing.code, 0, "{}", passing.stderr);
    assert!(
        std::fs::symlink_metadata(workspace.path().join("target/perf-base-tree/node_modules"))
            .is_err(),
        "perf run must create zero node_modules symlinks in base worktree"
    );

    // 2. Pre-existing base size-limit ceiling breach must NOT poison a fix PR whose head passes,
    //    even under enforced gating.
    let base_breaching = workspace.xtask_with_env(
        &["perf", "run", "--gating", "enforced"],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
            ("TEST_BASE_BREACH", std::ffi::OsStr::new("1")),
        ],
    );
    assert_eq!(
        base_breaching.code, 0,
        "base ceiling breach must not abort a fix PR whose head is within ceiling:\n{}",
        base_breaching.stderr
    );
    assert_eq!(base_breaching.findings(), vec![]);

    // 3. Under default informational gating (ADR 0134 / X20), a head size-limit
    //    ceiling breach is noted (not blocking) while cleaning up and writing artifacts.
    workspace.write("target/perf/reference/Cargo.toml", b"");
    let summary_path = workspace.path().join("target/junit/perf-summary.md");
    let informational = workspace.xtask_with_env(
        &["perf", "run", "--summary", summary_path.to_str().unwrap()],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
            ("TEST_SIZE_BREACH", std::ffi::OsStr::new("1")),
        ],
    );
    assert_eq!(informational.code, 0, "{}", informational.stderr);
    assert_eq!(informational.findings(), vec![]);
    assert!(
        informational
            .notes()
            .iter()
            .any(|n| n.kind == "size-limit-ceiling" && n.subject.contains("collie-client")),
        "expected size-limit-ceiling note:\nnotes={:?}\nstdout={}",
        informational.notes(),
        informational.stdout
    );
    assert_size_limit_artifacts(&workspace, &summary_path);

    // 4. Under enforced gating, head size-limit ceiling breach cleans up, writes
    //    artifacts, and fails closed via compare() findings.
    workspace.write("target/perf/reference/Cargo.toml", b"");
    let _ = std::fs::remove_file(&summary_path);
    let breaching = workspace.xtask_with_env(
        &[
            "perf",
            "run",
            "--gating",
            "enforced",
            "--summary",
            summary_path.to_str().unwrap(),
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
            ("TEST_SIZE_BREACH", std::ffi::OsStr::new("1")),
        ],
    );
    assert_ne!(
        breaching.code, 0,
        "enforced perf run must fail closed when head size-limit breaches its ceiling"
    );
    assert!(
        breaching
            .findings()
            .iter()
            .any(|f| f.kind == "size-limit-ceiling" && f.subject.contains("collie-client")),
        "expected size-limit-ceiling finding from compare():\nfindings={:?}\nstderr={}",
        breaching.findings(),
        breaching.stderr
    );
    assert_size_limit_artifacts(&workspace, &summary_path);
}

#[test]
fn perf_run_skips_aux_reports_when_skip_aux_env_is_set() {
    let (workspace, cargo) = setup_size_limit_workspace();
    // Make `size-limit` fail unconditionally so any accidental invocation fails the test.
    let bin = workspace.path().join("node_modules/.bin/size-limit");
    std::fs::write(
        &bin,
        "#!/bin/sh\necho 'size-limit must not run' >&2\nexit 99\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    let skipped = workspace.xtask_with_env(
        &["perf", "run"],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
            ("GOODFETCH_PERF_SKIP_AUX", std::ffi::OsStr::new("1")),
        ],
    );
    assert_eq!(skipped.code, 0, "{}", skipped.stderr);
    for aux in [
        "target/junit/perf/size-base.json",
        "target/junit/perf/size-head.json",
        "target/junit/perf/size-reference.json",
        "target/junit/perf/protocol-base.json",
        "target/junit/perf/protocol-head.json",
        "target/junit/perf/protocol-reference.json",
    ] {
        assert!(
            !workspace.path().join(aux).exists(),
            "GOODFETCH_PERF_SKIP_AUX=1 must not emit {aux}"
        );
    }
    let figures =
        std::fs::read_to_string(workspace.path().join("target/junit/perf-figures.json")).unwrap();
    assert!(
        !figures.contains("\"brotli\"") && !figures.contains("\"wire-bytes\""),
        "GOODFETCH_PERF_SKIP_AUX=1 must not record aux figures:\n{figures}"
    );

    let invalid = workspace.xtask_with_env(
        &["perf", "run"],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("16")),
            ("GOODFETCH_PERF_SKIP_AUX", std::ffi::OsStr::new("maybe")),
        ],
    );
    assert_ne!(invalid.code, 0, "invalid GOODFETCH_PERF_SKIP_AUX must fail");
    assert!(
        invalid.stderr.contains("GOODFETCH_PERF_SKIP_AUX"),
        "expected error naming GOODFETCH_PERF_SKIP_AUX:\n{}",
        invalid.stderr
    );
}
