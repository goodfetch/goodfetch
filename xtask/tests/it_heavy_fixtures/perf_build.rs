//! `xtask perf build`, before the deny (ADR 0071): it checks the base out
//! and builds the bench targets to measure, writing the plan `xtask perf run`
//! measures under the deny. The base measures every bench target of each
//! selected crate, so a ceiling whose bench target the change renamed or
//! removed still finds its figure missing in the head (ADR 0134).

use serde_json::Value;

use crate::common::workspace::Workspace;

const MANIFEST: &str = "crates/foxhound/goodfetch-frontier/Cargo.toml";

/// A workspace of one crate whose one bench target is `bench`.
fn crate_with_bench(workspace: &Workspace, bench: &str) {
    crate_with_benches(workspace, &[bench]);
}

/// A workspace of one crate with these bench targets.
fn crate_with_benches(workspace: &Workspace, benches: &[&str]) {
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/foxhound/goodfetch-frontier\"]\n",
    );
    workspace.write(
        "Cargo.lock",
        b"version = 4\n\n[[package]]\nname = \"goodfetch-frontier\"\nversion = \"0.0.0\"\n",
    );
    let targets = benches
        .iter()
        .map(|bench| format!("\n[[bench]]\nname = \"{bench}\"\nharness = false\n"))
        .collect::<Vec<_>>()
        .concat();
    workspace.write(
        MANIFEST,
        format!(
            "[package]\nname = \"goodfetch-frontier\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n{targets}"
        )
        .as_bytes(),
    );
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"//! The Frontier.\n",
    );
    for bench in benches {
        workspace.write(
            &format!("crates/foxhound/goodfetch-frontier/benches/{bench}.rs"),
            b"//! A benchmark.\n\nfn main() {}\n",
        );
    }
    workspace.write("ci/perf-reference.toml", b"");
}

/// A stand-in for Cargo that hands every command but `fetch`, `bench` and
/// `run` to the real one. It logs each of the three as it starts and ends,
/// with its folder, `CARGO_TARGET_DIR` and arguments, hands `fetch` on too,
/// runs nothing for `run`, and writes a line to stderr before exiting with
/// `status` for `bench`.
#[cfg(unix)]
fn building_cargo(workspace: &Workspace, status: u8) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch | bench | run) ;;
  *) exec "{real}" "$@" ;;
esac
log() {{ printf '%s\t%s\t%s\t%s\n' "$1" "$(pwd -P)" "$CARGO_TARGET_DIR" "$2" >> "{log}"; }}
log start "$*"
if [ "$1" = run ]; then
  log end "$*"
  exit 0
fi
if [ "$1" = fetch ]; then
  "{real}" "$@" || exit $?
  log end "$*"
  exit 0
fi
echo "built $*" >&2
log end "$*"
exit {status}
"#,
        log = folder.join("log").display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    cargo
}

/// One `fetch` or `bench` the stand-in Cargo logged.
#[cfg(unix)]
#[derive(Debug, PartialEq)]
struct Logged {
    event: String,
    folder: std::path::PathBuf,
    target_directory: String,
    args: String,
}

#[cfg(unix)]
fn logged(workspace: &Workspace) -> Vec<Logged> {
    String::from_utf8(workspace.read("stand-in/log").unwrap())
        .unwrap()
        .lines()
        .map(|line| {
            let [event, folder, target_directory, args] =
                line.split('\t').collect::<Vec<_>>().try_into().unwrap();
            Logged {
                event: event.to_owned(),
                folder: folder.into(),
                target_directory: target_directory.to_owned(),
                args: args.to_owned(),
            }
        })
        .collect()
}

/// The head's bench targets build in one batched `cargo bench --no-run`
/// invocation, followed sequentially by the base's batched `cargo bench
/// --no-run`, so each side gets all host cores uncontended and compiles its
/// bench binaries in parallel. Each line a side's command writes carries the
/// side's name.
#[cfg(unix)]
#[test]
fn the_bases_and_the_heads_bench_targets_build_batched_and_uncontended() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_benches(&workspace, &["instructions", "heap"]);
    let base = workspace.commit_all();
    let cargo = building_cargo(&workspace, 0);

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions goodfetch-frontier/heap",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("8")),
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    let target_directory = plan["target_directory"].as_str().unwrap().to_owned();
    let root = workspace.path().canonicalize().unwrap();
    let tree = root.join("target/perf-base-tree");
    let logged = logged(&workspace);
    let head_end = logged
        .iter()
        .position(|logged| logged.event == "end" && logged.folder == root)
        .unwrap();
    let base_start = logged
        .iter()
        .position(|logged| logged.event == "start" && logged.folder == tree)
        .unwrap();
    assert!(
        head_end < base_start,
        "head must finish before base starts to avoid dual-Cargo contention: {logged:#?}"
    );
    let started = |folder: &std::path::Path| -> Vec<(String, String)> {
        logged
            .iter()
            .filter(|logged| logged.event == "start" && logged.folder == folder)
            .map(|logged| (logged.target_directory.clone(), logged.args.clone()))
            .collect()
    };
    let base_directory = format!("{target_directory}/perf-base");
    let base_batched =
        "bench --locked --package goodfetch-frontier --bench heap --bench instructions --no-run";
    let head_batched = format!("{base_batched} --message-format=json-render-diagnostics");
    assert_eq!(
        started(&tree),
        vec![
            (base_directory.clone(), "fetch --locked".to_owned()),
            (base_directory, base_batched.to_owned()),
        ]
    );
    assert_eq!(
        started(&root),
        vec![(target_directory, head_batched.clone())]
    );
    for (side, expected) in [("base", base_batched), ("head", head_batched.as_str())] {
        let line = format!("[{side}] built {expected}");
        assert!(
            outcome.stderr.lines().any(|written| written == line),
            "no `{line}` in:\n{}",
            outcome.stderr
        );
    }
}

/// A side whose tree still has a Console, as a base that predates the
/// Console's removal does (ADR 0137, issue 2516), builds it with its own
/// packages and its own `xtask console build`, in its tree and target
/// folder, before its bench targets, whose Collie executable embeds it. The
/// head, which has none, builds none.
#[cfg(unix)]
#[test]
fn a_side_that_still_has_a_console_builds_it_with_its_own_xtask_before_its_bench_targets() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    workspace.write("xtask/src/console.rs", b"//! The Console's build.\n");
    let base = workspace.commit_all();
    workspace.remove("xtask/src/console.rs");
    workspace.commit_all();
    let cargo = building_cargo(&workspace, 0);
    let stand_in = workspace.path().join("stand-in");
    let pnpm = stand_in.join("pnpm");
    std::fs::write(
        &pnpm,
        format!(
            "#!/bin/sh\nprintf 'start\\t%s\\t\\tpnpm %s\\n' \"$(pwd -P)\" \"$*\" >> \"{}\"\n",
            stand_in.join("log").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&pnpm, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = vec![stand_in];
    path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(path).unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
        ],
        &[("CARGO", cargo.as_os_str()), ("PATH", path.as_os_str())],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    let base_directory = format!("{}/perf-base", plan["target_directory"].as_str().unwrap());
    let root = workspace.path().canonicalize().unwrap();
    let tree = root.join("target/perf-base-tree");
    let logged = logged(&workspace);
    let started = |folder: &std::path::Path| -> Vec<(&str, &str)> {
        logged
            .iter()
            .filter(|logged| logged.event == "start" && logged.folder == folder)
            .map(|logged| (logged.target_directory.as_str(), logged.args.as_str()))
            .collect()
    };
    let base_bench = "bench --locked --package goodfetch-frontier --bench instructions --no-run";
    let head_bench = format!("{base_bench} --message-format=json-render-diagnostics");
    assert_eq!(
        started(&tree),
        vec![
            (base_directory.as_str(), "fetch --locked"),
            ("", "pnpm install --frozen-lockfile"),
            (
                base_directory.as_str(),
                "run --locked --package xtask -- console build"
            ),
            (base_directory.as_str(), base_bench),
        ]
    );
    assert_eq!(
        started(&root)
            .into_iter()
            .map(|(_, args)| args)
            .collect::<Vec<_>>(),
        vec![head_bench.as_str()]
    );
}

/// When the head build fails, `perf build` aborts immediately without
/// fetching or building the base.
#[cfg(unix)]
#[test]
fn when_head_fails_base_is_not_built() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_benches(&workspace, &["instructions"]);
    let base = workspace.commit_all();
    let cargo = building_cargo(&workspace, 1);

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("8")),
        ],
    );

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome
            .stderr
            .contains("building the head's goodfetch-frontier/instructions failed"),
        "expected head build failure:\n{}",
        outcome.stderr
    );
    let tree = workspace
        .path()
        .canonicalize()
        .unwrap()
        .join("target/perf-base-tree");
    assert!(
        logged(&workspace).iter().all(|entry| entry.folder != tree),
        "base must not start after head fails"
    );
}

#[test]
fn base_measures_a_bench_target_the_head_renamed_in_a_selected_crate() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    workspace.commit_all();
    workspace.remove("crates/foxhound/goodfetch-frontier/benches/instructions.rs");
    crate_with_bench(&workspace, "counts");
    workspace.commit_all();

    let outcome = workspace.xtask(&[
        "perf",
        "build",
        "--base",
        "HEAD^1",
        "--bench-targets",
        "goodfetch-frontier/counts",
    ]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    assert_eq!(
        plan["base_targets"],
        serde_json::json!(["goodfetch-frontier/instructions"])
    );
    assert_eq!(
        plan["head_targets"],
        serde_json::json!(["goodfetch-frontier/counts"])
    );
}

/// Another worktree of the repository whose folder `xtask perf` cannot see
/// (in its container, only the measured worktree is mounted) keeps its
/// record: perf moves or removes only its own trees and prunes nothing else.
#[test]
fn a_worktree_out_of_sight_keeps_its_record() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    workspace.commit_all();
    let other = tempfile::tempdir().unwrap();
    let other_tree = other.path().join("other");
    let hidden = other.path().join("hidden");
    workspace.git(&[
        "worktree",
        "add",
        "--quiet",
        "--detach",
        other_tree.to_str().unwrap(),
    ]);
    std::fs::rename(&other_tree, &hidden).unwrap();

    let outcome = workspace.xtask(&["perf", "build", "--base", "HEAD"]);

    std::fs::rename(&hidden, &other_tree).unwrap();
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let worktrees = workspace.git(&["worktree", "list", "--porcelain"]);
    let other_tree = other_tree.canonicalize().unwrap();
    assert!(
        worktrees.lines().any(
            |line| line.strip_prefix("worktree ").map(std::path::Path::new) == Some(&other_tree)
        ),
        "{worktrees}"
    );
}

/// A base tree whose folder was deleted without Git (as clearing `target/`
/// does) leaves a record behind; the next build checks the base out there
/// again.
#[test]
fn a_base_tree_deleted_without_git_is_checked_out_again() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();
    let first = workspace.xtask(&["perf", "build", "--base", &base]);
    assert_eq!(first.code, 0, "{}", first.stderr);
    workspace.remove_folder("target/perf-base-tree");

    let outcome = workspace.xtask(&["perf", "build", "--base", &base]);

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let tree = workspace.path().join("target/perf-base-tree");
    assert!(
        tree.join("crates/foxhound/goodfetch-frontier/benches/instructions.rs")
            .is_file()
    );
    let head = workspace.git(&["-C", tree.to_str().unwrap(), "rev-parse", "HEAD"]);
    assert_eq!(head.trim(), base);
}

/// The base's tree stays between builds, at a path outside the folder each
/// build clears, and moves to the next base: Git rewrites only the files the
/// bases differ in, so Cargo, which judges a build by its files' times,
/// rebuilds only what the base changed (the test-gate audit's F2).
#[test]
fn the_bases_tree_is_kept_and_moved_to_the_next_base() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let first = workspace.commit_all();
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"//! The Frontier, as the next base has it.\n",
    );
    let second = workspace.commit_all();
    let tree = workspace.path().join("target/perf-base-tree");
    let bench = tree.join("crates/foxhound/goodfetch-frontier/benches/instructions.rs");
    let built = workspace.xtask(&["perf", "build", "--base", &first]);
    assert_eq!(built.code, 0, "{}", built.stderr);
    let kept = std::fs::metadata(&bench).unwrap().modified().unwrap();
    // A build that checked the base out again would give the file a later time.
    std::thread::sleep(std::time::Duration::from_millis(50));

    let moved = workspace.xtask(&["perf", "build", "--base", &second]);

    assert_eq!(moved.code, 0, "{}", moved.stderr);
    assert_eq!(std::fs::metadata(&bench).unwrap().modified().unwrap(), kept);
    assert_eq!(
        std::fs::read_to_string(tree.join("crates/foxhound/goodfetch-frontier/src/lib.rs"))
            .unwrap(),
        "//! The Frontier, as the next base has it.\n"
    );
    let head = workspace.git(&["-C", tree.to_str().unwrap(), "rev-parse", "HEAD"]);
    assert_eq!(head.trim(), second);
}

/// A file a build of the kept tree left in it, such as installed packages,
/// is gone once the tree moves to the next base, so
/// the base is built from its own files alone.
#[test]
fn moving_the_bases_tree_removes_what_an_earlier_build_left_in_it() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();
    let built = workspace.xtask(&["perf", "build", "--base", &base]);
    assert_eq!(built.code, 0, "{}", built.stderr);
    let left = workspace
        .path()
        .join("target/perf-base-tree/left-by-a-build.txt");
    std::fs::write(&left, b"").unwrap();

    let again = workspace.xtask(&["perf", "build", "--base", &base]);

    assert_eq!(again.code, 0, "{}", again.stderr);
    assert!(!left.exists());
}

#[cfg(unix)]
fn walkback_cargo(workspace: &Workspace) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::common::helpers::{bench_summary, metric};

    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let summary = |val: u64| {
        bench_summary(
            "crates/foxhound/goodfetch-frontier",
            "instructions::frontier::push",
            None,
            &[metric("Ir", None, Some(val))],
        )
    };
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    for val in [1000, 1030, 1061] {
        std::fs::write(
            folder.join(format!("cost-{val}.jsonl")),
            format!("{}\n", summary(val)),
        )
        .unwrap();
    }
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = fetch ]; then exit 0; fi
if [ "$1" != bench ]; then exec "{real}" "$@"; fi
case "$*" in
  *--no-run*) exit 0 ;;
esac
cost=$(sed -n 's/.*COST=\([0-9]*\).*/\1/p' crates/foxhound/goodfetch-frontier/src/lib.rs)
cat "{folder}/cost-$cost.jsonl"
"#,
        folder = folder.display()
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    cargo
}

#[cfg(unix)]
fn reference_cache_cargo(workspace: &Workspace) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::common::helpers::{bench_summary, metric};

    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    let ref_log = folder.join("ref-bench.log");
    let summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        "instructions::frontier::push",
        None,
        &[metric("Ir", None, Some(1000))],
    );
    let drift_summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        "instructions::frontier::push",
        None,
        &[metric("Ir", None, Some(1010))],
    );
    std::fs::write(folder.join("summary.jsonl"), format!("{summary}\n")).unwrap();
    std::fs::write(
        folder.join("summary-drift.jsonl"),
        format!("{drift_summary}\n"),
    )
    .unwrap();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = fetch ]; then exit 0; fi
if [ "$1" != bench ]; then exec "{real}" "$@"; fi
case "$CARGO_TARGET_DIR" in
  */perf-reference) echo "$*" >> "{ref_log}" ;;
esac
case "$*" in
  *--no-run*) exit 0 ;;
esac
if [ "${{TEST_REF_DRIFT:-0}}" = "1" ] && [ "${{CARGO_TARGET_DIR%/perf-reference}}" != "$CARGO_TARGET_DIR" ]; then
  cat "{folder}/summary-drift.jsonl"
else
  cat "{folder}/summary.jsonl"
fi
"#,
        folder = folder.display(),
        ref_log = ref_log.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    (cargo, ref_log)
}

/// Synthetic Git repository proof for Spec #4141 / #4161:
/// Two sequential `+3%` regressions separated by a `quick` merge (no `perf`
/// record) would each stay under `+5%` against their immediate parent, but
/// `perf.base` walks back to the last green full/T3 commit (`c0`) so `xtask
/// perf build --records` + `xtask perf run` compares `c2` (`1061`, `+6.1%`)
/// directly against `c0` (`1000`) and reports the cumulative regression!
#[cfg(unix)]
#[test]
fn perf_base_walkback_catches_two_sequential_three_percent_regressions_across_quick_merge() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"// COST=1000\n",
    );
    let c0 = workspace.commit_all();
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"// COST=1030\n",
    );
    let c1 = workspace.commit_all();
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"// COST=1061\n",
    );
    let _c2 = workspace.commit_all();

    let records = workspace.path().join("gate-records");
    std::fs::create_dir_all(&records).unwrap();
    // An unsigned `.tsv` record must be ignored per ADR 0135's HMAC-SHA256
    // signed-record invariant: `perf.base` must NOT walk back to `c0`.
    std::fs::write(
        records.join(format!("{c0}.tsv")),
        format!("base\t{c0}\nhost\ttest\nperf\tpass\t{c0}\ttree\t1\tmerge\n"),
    )
    .unwrap();

    let cargo = walkback_cargo(&workspace);
    let unsigned_built = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c1,
            "--bench-targets",
            "goodfetch-frontier/instructions",
            "--records",
            records.to_str().unwrap(),
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(unsigned_built.code, 0, "{}", unsigned_built.stderr);
    let unsigned_plan: Value =
        serde_json::from_str(&workspace.read_text("target/perf/plan.json")).unwrap();
    assert_eq!(
        unsigned_plan["base"], c1,
        "unsigned gate record must be ignored and never walk back perf.base"
    );

    // Now write properly HMAC-SHA256 signed records using the host's gate key.
    crate::gate::write_signed_record(
        &workspace,
        &records,
        &c0,
        &[
            &format!("base\t{c0}"),
            "host\ttest",
            &format!("perf\tpass\t{c0}\ttree\t1\tmerge"),
        ],
    );
    crate::gate::write_signed_record(
        &workspace,
        &records,
        &c1,
        &[
            &format!("base\t{c0}"),
            "host\ttest",
            &format!("lint\tpass\t{c1}\ttree\t2\tmerge"),
        ],
    );

    let built = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c1,
            "--bench-targets",
            "goodfetch-frontier/instructions",
            "--records",
            records.to_str().unwrap(),
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(built.code, 0, "{}", built.stderr);

    let plan: Value = serde_json::from_str(&workspace.read_text("target/perf/plan.json")).unwrap();
    assert_eq!(plan["base"], c0, "perf.base walkback must resolve c1 -> c0");

    let run = workspace.xtask_with_env(&["perf", "run"], &[("CARGO", cargo.as_os_str())]);
    assert_eq!(run.code, 0, "{}", run.stderr);
    assert!(
        run.stdout.contains("+6.10%") || run.stdout.contains("+6.1%"),
        "expected cumulative +6.1% regression over walked-back c0:\n{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("over"),
        "expected threshold trip over walked-back c0:\n{}",
        run.stdout
    );
}

/// Host-fingerprinted local drift-reference cache proof (amended ADR 0071, #4161):
/// 1. First build+run measures the pinned reference and writes the host-local JSON cache.
/// 2. Second build+run with the exact same `(cpu_model, kernel, rustc_version, ci_image_digest)`
///    reuses the cached reference with ZERO reference `cargo bench` invocations.
/// 3. Third build+run with a changed fingerprint field automatically invalidates and re-measures.
#[cfg(unix)]
#[test]
fn drift_reference_cache_reuses_on_identical_fingerprint_and_invalidates_on_change() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!("revision = \"{c0}\"\n").as_bytes(),
    );
    let _c1 = workspace.commit_all();

    let (cargo, ref_log) = reference_cache_cargo(&workspace);
    let cache_file = workspace.path().join("local-cache/ref.json");
    let fp1 = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let fp2 = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.1","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;

    let run_cycle = |fp: &str| {
        let built = workspace.xtask_with_env(
            &[
                "perf",
                "build",
                "--base",
                &c0,
                "--bench-targets",
                "goodfetch-frontier/instructions",
                "--reference-cache",
                cache_file.to_str().unwrap(),
                "--host-fingerprint",
                fp,
            ],
            &[("CARGO", cargo.as_os_str())],
        );
        assert_eq!(built.code, 0, "{}", built.stderr);
        let ran = workspace.xtask_with_env(
            &[
                "perf",
                "run",
                "--reference-cache",
                cache_file.to_str().unwrap(),
                "--host-fingerprint",
                fp,
            ],
            &[("CARGO", cargo.as_os_str())],
        );
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        built
    };

    let _ = run_cycle(fp1);
    assert!(cache_file.is_file(), "cache JSON must be created locally");
    let cold_calls = std::fs::read_to_string(&ref_log).unwrap().lines().count();
    assert!(
        cold_calls >= 2,
        "cold run must build and run reference: {cold_calls}"
    );

    let warm_build = run_cycle(fp1);
    assert!(
        warm_build.stderr.contains("reusing host-local cache"),
        "{}",
        warm_build.stderr
    );
    let warm_calls = std::fs::read_to_string(&ref_log).unwrap().lines().count();
    assert_eq!(
        warm_calls, cold_calls,
        "identical fingerprint must reuse cache"
    );

    let changed_build = run_cycle(fp2);
    assert!(
        changed_build.stderr.contains("host fingerprint mismatch"),
        "{}",
        changed_build.stderr
    );
    let invalidated_calls = std::fs::read_to_string(&ref_log).unwrap().lines().count();
    assert!(
        invalidated_calls > warm_calls,
        "changed fingerprint must invalidate cache"
    );
}

/// Verifies that the host-local drift-reference cache:
/// 1. Records targets absent at `ref_commit` so a post-reference bench target
///    on HEAD hits the cache on subsequent runs instead of perpetually missing.
/// 2. Returns an explicit cache-invalidation error during `xtask perf run` if
///    the cache disappears after a cached `xtask perf build` skipped checkout.
#[cfg(unix)]
#[test]
fn drift_reference_cache_tracks_absent_targets_and_errors_on_mid_run_eviction() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!("revision = \"{c0}\"\n").as_bytes(),
    );
    workspace.write(
        "crates/foxhound/goodfetch-frontier/benches/post_ref_only.rs",
        b"fn main() {}\n",
    );
    let _c1 = workspace.commit_all();

    let (cargo, ref_log) = reference_cache_cargo(&workspace);
    let cache_file = workspace.path().join("local-cache/ref.json");
    let fp = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let targets = "goodfetch-frontier/instructions goodfetch-frontier/post_ref_only";

    // Cold run: `post_ref_only` does not exist at `c0` and is recorded as absent.
    let cold_build = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c0,
            "--bench-targets",
            targets,
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(cold_build.code, 0, "{}", cold_build.stderr);
    let cold_run = workspace.xtask_with_env(
        &[
            "perf",
            "run",
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(cold_run.code, 0, "{}", cold_run.stderr);
    let cold_calls = std::fs::read_to_string(&ref_log).unwrap().lines().count();

    // Warm run with the same post-reference target must hit cache with zero reference calls.
    let warm_build = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c0,
            "--bench-targets",
            targets,
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(warm_build.code, 0, "{}", warm_build.stderr);
    assert!(
        warm_build.stderr.contains("reusing host-local cache"),
        "{}",
        warm_build.stderr
    );
    assert_eq!(
        std::fs::read_to_string(&ref_log).unwrap().lines().count(),
        cold_calls,
        "post-reference absent target must not trigger a cache miss"
    );

    // If the cache disappears between a cached `perf build` and `perf run`,
    // `perf run` must fail with an explicit invalidation error.
    std::fs::remove_file(&cache_file).unwrap();
    let evicted_run = workspace.xtask_with_env(
        &[
            "perf",
            "run",
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_ne!(evicted_run.code, 0, "mid-run cache eviction must fail");
    assert!(
        evicted_run.stderr.contains("cache invalidated"),
        "expected explicit cache-invalidation error:\n{}",
        evicted_run.stderr
    );
}

/// When the base build fails after head succeeds, `perf build` aborts
/// immediately without checking out or building the pinned reference.
#[cfg(unix)]
#[test]
fn when_base_fails_reference_is_not_built() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!("revision = \"{c0}\"\n").as_bytes(),
    );
    let _c1 = workspace.commit_all();

    let folder = workspace.path().join("stand-in-failfast");
    std::fs::create_dir_all(&folder).unwrap();
    let ref_marker = folder.join("reference-started");
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base)
    echo "base failed immediately" >&2
    exit 1
    ;;
  */perf-reference)
    touch "{ref_marker}"
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
        ref_marker = ref_marker.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c0,
            "--bench-targets",
            "goodfetch-frontier/instructions",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("8")),
        ],
    );

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        outcome
            .stderr
            .contains("building the base's goodfetch-frontier/instructions failed"),
        "{}",
        outcome.stderr
    );
    assert!(
        !ref_marker.exists(),
        "reference build must not start after base build fails"
    );
}

/// When the workspace contains `crates/foxhound/goodfetch-crawl/Cargo.toml`,
/// `xtask perf build` passes `--package goodfetch-crawl` to `cargo bench` so
/// `[head]` shares `--profile bench` feature unification with `xtask counts --deep`.
#[cfg(unix)]
#[test]
fn perf_build_passes_bench_feature_unifier_package_when_present() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/foxhound/goodfetch-frontier\", \"crates/foxhound/goodfetch-crawl\"]\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-crawl/Cargo.toml",
        b"[package]\nname = \"goodfetch-crawl\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write("crates/foxhound/goodfetch-crawl/src/lib.rs", b"");
    workspace.write(
        "Cargo.lock",
        b"version = 4\n\n[[package]]\nname = \"goodfetch-crawl\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"goodfetch-frontier\"\nversion = \"0.0.0\"\n",
    );
    let base = workspace.commit_all();
    let cargo = building_cargo(&workspace, 0);

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
        ],
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let logged = logged(&workspace);
    let bench_calls: Vec<&str> = logged
        .iter()
        .filter(|entry| entry.event == "start" && entry.args.starts_with("bench "))
        .map(|entry| entry.args.as_str())
        .collect();
    let base_expected = "bench --locked --package goodfetch-frontier --package goodfetch-crawl --bench instructions --no-run";
    let head_expected = format!("{base_expected} --message-format=json-render-diagnostics");
    assert_eq!(bench_calls.len(), 2, "{logged:#?}");
    assert!(
        bench_calls.contains(&base_expected) && bench_calls.contains(&head_expected.as_str()),
        "expected base and head bench calls in {bench_calls:#?}"
    );
}

/// `xtask perf build` passes `--message-format=json-render-diagnostics` on
/// head bench builds, parses `compiler-artifact` messages via `target.src_path`
/// (disambiguating identical bench names across crates), and records SHA-256
/// executable digests in `target/perf/plan.json`.
#[cfg(unix)]
#[test]
fn perf_build_records_head_executable_hashes_in_plan_json() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/goodfetch-engine\", \"crates/foxhound/goodfetch-frontier\"]\n",
    );
    workspace.write(
        "Cargo.lock",
        b"version = 4\n\n[[package]]\nname = \"goodfetch-engine\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"goodfetch-frontier\"\nversion = \"0.0.0\"\n",
    );
    for (dir, pkg) in [
        ("crates/goodfetch-engine", "goodfetch-engine"),
        ("crates/foxhound/goodfetch-frontier", "goodfetch-frontier"),
    ] {
        workspace.write(
            &format!("{dir}/Cargo.toml"),
            format!(
                "[package]\nname = \"{pkg}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[[bench]]\nname = \"instructions\"\nharness = false\n"
            )
            .as_bytes(),
        );
        workspace.write(&format!("{dir}/src/lib.rs"), b"");
        workspace.write(&format!("{dir}/benches/instructions.rs"), b"fn main() {}\n");
    }
    workspace.write("ci/perf-reference.toml", b"");
    let base = workspace.commit_all();

    let folder = workspace.path().join("stand-in-json");
    std::fs::create_dir_all(&folder).unwrap();
    let engine_exe = folder.join("engine-instructions");
    let frontier_exe = folder.join("frontier-instructions");
    std::fs::write(&engine_exe, b"engine-bench-binary").unwrap();
    std::fs::write(&frontier_exe, b"frontier-bench-binary").unwrap();

    let root = workspace.path().canonicalize().unwrap();
    let engine_src = root.join("crates/goodfetch-engine/benches/instructions.rs");
    let frontier_src = root.join("crates/foxhound/goodfetch-frontier/benches/instructions.rs");
    let engine_msg = serde_json::json!({
        "reason": "compiler-artifact",
        "target": { "name": "instructions", "kind": ["bench"], "src_path": engine_src },
        "executable": engine_exe,
    });
    let frontier_msg = serde_json::json!({
        "reason": "compiler-artifact",
        "target": { "name": "instructions", "kind": ["bench"], "src_path": frontier_src },
        "executable": frontier_exe,
    });
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$*" in
  *--message-format=json-render-diagnostics*)
    printf '%s\n' '{engine_msg}'
    printf '%s\n' '{frontier_msg}'
    ;;
esac
"#
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-engine/instructions goodfetch-frontier/instructions",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("8")),
        ],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    let hashes = plan["head_executable_hashes"]
        .as_object()
        .expect("plan.json must contain head_executable_hashes");
    assert_eq!(hashes.len(), 2, "plan={plan:#}");
    let engine_hash = hashes["goodfetch-engine/instructions"].as_str().unwrap();
    let frontier_hash = hashes["goodfetch-frontier/instructions"].as_str().unwrap();
    assert_eq!(engine_hash.len(), 64, "engine_hash={engine_hash}");
    assert_eq!(frontier_hash.len(), 64, "frontier_hash={frontier_hash}");
    assert_ne!(
        engine_hash, frontier_hash,
        "distinct bench binaries with identical bench name must produce distinct hashes"
    );
}

/// On `>= 24` granted cores (`GOODFETCH_PERF_JOBS=24`), `[head]` and `[base]`
/// build concurrently with static `CARGO_BUILD_JOBS = cores / active_trees`.
#[cfg(unix)]
#[test]
fn parallel_tree_builds_overlap_on_24_plus_cores() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();

    let folder = workspace.path().join("stand-in-par");
    let barrier = folder.join("barrier");
    std::fs::create_dir_all(&barrier).unwrap();
    let jobs_log = folder.join("jobs.log");
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base) side=base ;;
  *) side=head ;;
esac
echo "$side=$CARGO_BUILD_JOBS" >> "{jobs_log}"
touch "{barrier}/$side"
waited=0
until [ -e "{barrier}/head" ] && [ -e "{barrier}/base" ]; do
  if [ "$waited" -ge 150 ]; then
    echo "head and base did not build concurrently on >=24 cores" >&2
    exit 1
  fi
  sleep 0.02
  waited=$((waited + 1))
done
echo "parallel built $side" >&2
"#,
        barrier = barrier.display(),
        jobs_log = jobs_log.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
            "--mem-available-gib",
            "128",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("24")),
        ],
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let jobs_recorded: std::collections::BTreeSet<String> = std::fs::read_to_string(&jobs_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        jobs_recorded,
        std::collections::BTreeSet::from(["base=12".to_owned(), "head=12".to_owned()]),
        "expected static CARGO_BUILD_JOBS=12 across 2 active trees on 24 cores"
    );
    assert!(outcome.stderr.contains("[head] parallel built head"));
    assert!(outcome.stderr.contains("[base] parallel built base"));
}

/// On `>= 24` cores, a failing parallel tree build fail-fast kills its sibling
/// process group immediately instead of waiting for it to finish.
#[cfg(unix)]
#[test]
fn parallel_tree_builds_fail_fast_kills_siblings() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();
    let folder = workspace.path().join("stand-in-ff");
    std::fs::create_dir_all(&folder).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let ff_script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base) sleep 30; exit 0 ;;
  *) echo "head boom" >&2; exit 1 ;;
esac
"#,
    );
    let ff_cargo = folder.join("cargo-ff");
    std::fs::write(&ff_cargo, ff_script).unwrap();
    std::fs::set_permissions(&ff_cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let started = std::time::Instant::now();
    let failed = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
            "--mem-available-gib",
            "128",
        ],
        &[
            ("CARGO", ff_cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("24")),
        ],
    );
    let elapsed = started.elapsed();
    assert_eq!(failed.code, 2, "{}", failed.stderr);
    assert!(
        !failed.stderr.contains("limiting concurrent build trees"),
        "expected parallel wave under --mem-available-gib 128, got:\n{}",
        failed.stderr
    );
    assert!(
        failed.stderr.contains("building the head's"),
        "expected root head failure error, got:\n{}",
        failed.stderr
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "fail-fast sibling kill took too long ({elapsed:?}); base sleeper was not terminated"
    );
}

/// On `>= 24` granted cores (`GOODFETCH_PERF_JOBS=24`), low available RAM
/// (`--mem-available-gib 80`, below `40 GiB` headroom + `2 * 30 GiB`) falls
/// back deterministically to serial 1/2 waves with full `CARGO_BUILD_JOBS=24`.
#[cfg(unix)]
#[test]
fn parallel_tree_builds_fall_back_to_serial_under_low_memory() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();

    let folder = workspace.path().join("stand-in-low-mem");
    std::fs::create_dir_all(&folder).unwrap();
    let active_lock = folder.join("active-lock");
    let events_log = folder.join("events.log");
    let jobs_log = folder.join("jobs.log");
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base) side=base ;;
  *) side=head ;;
esac
if ! mkdir "{active_lock}" 2>/dev/null; then
  echo "$side overlapped with another build tree under low memory" >&2
  exit 1
fi
echo "$side:start" >> "{events_log}"
echo "$side=$CARGO_BUILD_JOBS" >> "{jobs_log}"
sleep 0.05
echo "$side:end" >> "{events_log}"
rmdir "{active_lock}"
"#,
        active_lock = active_lock.display(),
        events_log = events_log.display(),
        jobs_log = jobs_log.display(),
    );
    let cargo = folder.join("cargo-low-mem");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &base,
            "--bench-targets",
            "goodfetch-frontier/instructions",
            "--mem-available-gib",
            "80",
        ],
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("24")),
        ],
    );
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert!(
        outcome
            .stderr
            .contains("limiting concurrent build trees to 1/2 (mem_available_gib=Some(80))"),
        "expected deterministic serial fallback diagnostic, got:\n{}",
        outcome.stderr
    );
    let events: Vec<String> = std::fs::read_to_string(&events_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        events,
        vec![
            "head:start".to_owned(),
            "head:end".to_owned(),
            "base:start".to_owned(),
            "base:end".to_owned(),
        ],
        "head and base must run in strictly non-overlapping serial waves"
    );
    let jobs_recorded: std::collections::BTreeSet<String> = std::fs::read_to_string(&jobs_log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        jobs_recorded,
        std::collections::BTreeSet::from(["base=24".to_owned(), "head=24".to_owned()]),
        "each serial 1-tree wave on 24 granted cores should receive CARGO_BUILD_JOBS=24"
    );
}

/// Dirty working trees NEVER write `TreePosition::Head` commit cache entries,
/// and cached `drift.reference` hits still run the full `drift.reference`
/// check including `drift-reference-acceptance-unneeded`.
#[cfg(unix)]
#[test]
fn dirty_tree_never_writes_head_cache_and_cached_ref_checks_acceptance() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!(
            "revision = \"{c0}\"\n\n[[accepted]]\nfigure = \"goodfetch-frontier/instructions::frontier::push instructions\"\nup_to = 2000\ndecision = \"ADR 0071 test\"\ncause = \"stale acceptance\"\n"
        )
        .as_bytes(),
    );
    let _c1 = workspace.commit_all();

    let (cargo, ref_log) = reference_cache_cargo(&workspace);
    let cache_file = workspace.path().join("local-cache/ref.json");
    let fp = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let build_args = [
        "perf",
        "build",
        "--base",
        &c0,
        "--bench-targets",
        "goodfetch-frontier/instructions",
        "--reference-cache",
        cache_file.to_str().unwrap(),
        "--host-fingerprint",
        fp,
    ];
    let run_args = [
        "perf",
        "run",
        "--reference-cache",
        cache_file.to_str().unwrap(),
        "--host-fingerprint",
        fp,
    ];

    let cold_build = workspace.xtask_with_env(&build_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(cold_build.code, 0, "{}", cold_build.stderr);
    let cold_run = workspace.xtask_with_env(&run_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(cold_run.code, 0, "{}", cold_run.stderr);
    assert_eq!(cold_run.findings(), vec![], "{}", cold_run.stdout);
    assert!(
        cold_run
            .notes()
            .iter()
            .any(|f| f.kind == "drift-reference-acceptance-unneeded"),
        "cold run must note unneeded acceptance: {:?}",
        cold_run.notes()
    );

    let cache_json: Value = serde_json::from_slice(&std::fs::read(&cache_file).unwrap()).unwrap();
    let head_commit_entries = cache_json["commit_targets"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["tree_position"] == "head")
        .count();
    assert_eq!(
        head_commit_entries, 0,
        "dirty working tree must never write commit cache entries for head: {cache_json}"
    );
    let cold_ref_calls = std::fs::read_to_string(&ref_log).unwrap().lines().count();

    let warm_build = workspace.xtask_with_env(&build_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(warm_build.code, 0, "{}", warm_build.stderr);
    assert!(warm_build.stderr.contains("reusing host-local cache"));
    let warm_run = workspace.xtask_with_env(&run_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(warm_run.code, 0, "{}", warm_run.stderr);
    assert_eq!(warm_run.findings(), vec![], "{}", warm_run.stdout);
    assert_eq!(
        std::fs::read_to_string(&ref_log).unwrap().lines().count(),
        cold_ref_calls,
        "cached reference hit must invoke zero reference cargo bench calls"
    );
    assert!(
        warm_run
            .notes()
            .iter()
            .any(|f| f.kind == "drift-reference-acceptance-unneeded"),
        "cached reference hit must still note drift-reference-acceptance-unneeded: {:?}",
        warm_run.notes()
    );
}

/// `GOODFETCH_PERF_CACHE_SHADOW=1` re-measures on a reference cache hit and
/// fails loudly when any figure drifts past `0.5%`.
#[cfg(unix)]
#[test]
fn shadow_mode_fails_loudly_on_reference_cache_drift() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!("revision = \"{c0}\"\n").as_bytes(),
    );
    let _c1 = workspace.commit_all();

    let (cargo, _) = reference_cache_cargo(&workspace);
    let cache_file = workspace.path().join("local-cache/ref.json");
    let fp = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let build_args = [
        "perf",
        "build",
        "--base",
        &c0,
        "--bench-targets",
        "goodfetch-frontier/instructions",
        "--reference-cache",
        cache_file.to_str().unwrap(),
        "--host-fingerprint",
        fp,
    ];
    let run_args = [
        "perf",
        "run",
        "--reference-cache",
        cache_file.to_str().unwrap(),
        "--host-fingerprint",
        fp,
    ];

    let cold_build = workspace.xtask_with_env(&build_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(cold_build.code, 0, "{}", cold_build.stderr);
    let cold_run = workspace.xtask_with_env(&run_args, &[("CARGO", cargo.as_os_str())]);
    assert_eq!(cold_run.code, 0, "{}", cold_run.stderr);

    let shadow_build = workspace.xtask_with_env(
        &build_args,
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_CACHE_SHADOW", std::ffi::OsStr::new("1")),
        ],
    );
    assert_eq!(shadow_build.code, 0, "{}", shadow_build.stderr);
    let shadow_run = workspace.xtask_with_env(
        &run_args,
        &[
            ("CARGO", cargo.as_os_str()),
            ("GOODFETCH_PERF_CACHE_SHADOW", std::ffi::OsStr::new("1")),
            ("TEST_REF_DRIFT", std::ffi::OsStr::new("1")),
        ],
    );
    assert_ne!(shadow_run.code, 0, "shadow mode must fail on >0.5% drift");
    assert!(
        shadow_run.stderr.contains("perf cache shadow mismatch"),
        "expected shadow mismatch error:\n{}",
        shadow_run.stderr
    );
}

/// Post-R8 `H3-D`: `xtask perf build` records `head_commit` in `plan.json` and
/// `xtask perf run` fails closed if the working tree's `HEAD` changed since
/// `perf build`.
#[cfg(unix)]
#[test]
fn perf_run_fails_closed_when_head_changes_after_perf_build() {
    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let c0 = workspace.commit_all();
    let (cargo, _) = reference_cache_cargo(&workspace);

    let build = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c0,
            "--bench-targets",
            "goodfetch-frontier/instructions",
        ],
        &[("CARGO", cargo.as_os_str())],
    );
    assert_eq!(build.code, 0, "{}", build.stderr);

    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    assert_eq!(
        plan["head_commit"].as_str(),
        Some(c0.as_str()),
        "plan.json must record head_commit: {plan:#}"
    );

    // Advance HEAD after `perf build` without rebuilding.
    workspace.write(
        "crates/foxhound/goodfetch-frontier/src/lib.rs",
        b"// moved\n",
    );
    let c1 = workspace.commit_all();
    assert_ne!(c0, c1);

    let run = workspace.xtask_with_env(&["perf", "run"], &[("CARGO", cargo.as_os_str())]);
    assert_ne!(run.code, 0, "perf run must fail closed when HEAD changed");
    assert!(
        run.stderr.contains(&c0) && run.stderr.contains(&c1),
        "error must name both built and current HEAD commits:\n{}",
        run.stderr
    );
}

#[cfg(unix)]
fn startup_isolated_workspace(workspace: &Workspace) {
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nresolver = \"3\"\nmembers = [\"crates/goodfetch-collie\", \"crates/foxhound/goodfetch-foxhound\", \"crates/foxhound/goodfetch-crawl\"]\n",
    );
    workspace.write(
        "Cargo.lock",
        b"version = 4\n\n[[package]]\nname = \"goodfetch-collie\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"goodfetch-crawl\"\nversion = \"0.0.0\"\n\n[[package]]\nname = \"goodfetch-foxhound\"\nversion = \"0.0.0\"\n",
    );
    workspace.write(
        "crates/goodfetch-collie/Cargo.toml",
        b"[package]\nname = \"goodfetch-collie\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[features]\nexecutable = []\n\n[[bin]]\nname = \"goodfetch-collie\"\npath = \"src/main.rs\"\nrequired-features = [\"executable\"]\n\n[[bench]]\nname = \"startup\"\nharness = false\n",
    );
    workspace.write("crates/goodfetch-collie/src/lib.rs", b"");
    workspace.write("crates/goodfetch-collie/src/main.rs", b"fn main() {}\n");
    workspace.write(
        "crates/goodfetch-collie/benches/startup.rs",
        b"fn main() {}\n",
    );

    workspace.write(
        "crates/foxhound/goodfetch-foxhound/Cargo.toml",
        b"[package]\nname = \"goodfetch-foxhound\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[features]\nexecutable = []\n\n[[bin]]\nname = \"goodfetch-foxhound\"\npath = \"src/main.rs\"\nrequired-features = [\"executable\"]\n\n[[bench]]\nname = \"startup\"\nharness = false\n\n[[bench]]\nname = \"heap\"\nharness = false\n",
    );
    workspace.write("crates/foxhound/goodfetch-foxhound/src/lib.rs", b"");
    workspace.write(
        "crates/foxhound/goodfetch-foxhound/src/main.rs",
        b"fn main() {}\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-foxhound/benches/startup.rs",
        b"fn main() {}\n",
    );
    workspace.write(
        "crates/foxhound/goodfetch-foxhound/benches/heap.rs",
        b"fn main() {}\n",
    );

    workspace.write(
        "crates/foxhound/goodfetch-crawl/Cargo.toml",
        b"[package]\nname = \"goodfetch-crawl\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write("crates/foxhound/goodfetch-crawl/src/lib.rs", b"");
}

#[cfg(unix)]
fn startup_isolated_cargo(workspace: &Workspace) -> (std::path::PathBuf, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    use crate::common::helpers::{bench_summary, metric};

    let folder = workspace.path().join("stand-in-startup-iso");
    std::fs::create_dir_all(&folder).unwrap();
    let log = folder.join("calls.tsv");
    let collie_base = bench_summary(
        "crates/goodfetch-collie",
        "startup::startup::version",
        None,
        &[metric("Ir", None, Some(5_000_000))],
    );
    let collie_new = bench_summary(
        "crates/goodfetch-collie",
        "startup::startup::new_probe",
        None,
        &[metric("Ir", None, Some(5_000_000))],
    );
    let foxhound_ver = bench_summary(
        "crates/foxhound/goodfetch-foxhound",
        "startup::startup::version",
        None,
        &[metric("Ir", None, Some(8_000_000))],
    );
    let foxhound_heap = bench_summary(
        "crates/foxhound/goodfetch-foxhound",
        "heap::crawl::in_memory",
        None,
        &[metric("TotalBytes", None, Some(100_000))],
    );
    std::fs::write(folder.join("collie-base.jsonl"), format!("{collie_base}\n")).unwrap();
    std::fs::write(
        folder.join("collie-head.jsonl"),
        format!("{collie_base}\n{collie_new}\n"),
    )
    .unwrap();
    std::fs::write(folder.join("collie-new.jsonl"), format!("{collie_new}\n")).unwrap();
    std::fs::write(
        folder.join("foxhound-startup.jsonl"),
        format!("{foxhound_ver}\n"),
    )
    .unwrap();
    std::fs::write(
        folder.join("foxhound-heap.jsonl"),
        format!("{foxhound_heap}\n"),
    )
    .unwrap();

    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch) exit 0 ;;
  build | bench) ;;
  *) exec "{real}" "$@" ;;
esac
printf '%s\t%s\t%s\t%s\t%s\n' "$1" "$CARGO_TARGET_DIR" "${{GOODFETCH_PERF_STARTUP_COLLIE_BIN:-}}" "${{GOODFETCH_PERF_STARTUP_FOXHOUND_BIN:-}}" "$*" >> "{log}"
if [ "$1" = build ]; then
  exit 0
fi
case "$*" in
  *--no-run*) exit 0 ;;
  *startup::startup::new_probe*)
    cat "{folder}/collie-new.jsonl"
    exit 0
    ;;
esac
case "$*" in
  *"--package goodfetch-collie"*)
    case "$CARGO_TARGET_DIR" in
      */perf-base | */perf-reference) cat "{folder}/collie-base.jsonl" ;;
      *) cat "{folder}/collie-head.jsonl" ;;
    esac
    ;;
  *"--bench startup"*)
    cat "{folder}/foxhound-startup.jsonl"
    ;;
  *)
    cat "{folder}/foxhound-heap.jsonl"
    ;;
esac
"#,
        folder = folder.display(),
        log = log.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    (cargo, log)
}

#[cfg(unix)]
#[derive(Debug)]
struct StartupCargoCall {
    cmd: String,
    target_dir: String,
    collie_env: String,
    foxhound_env: String,
    args: String,
}

#[cfg(unix)]
fn parse_startup_cargo_calls(log_path: &std::path::Path) -> Vec<StartupCargoCall> {
    std::fs::read_to_string(log_path)
        .unwrap()
        .lines()
        .map(|line| {
            let [cmd, target_dir, collie_env, foxhound_env, args] =
                line.split('\t').collect::<Vec<_>>().try_into().unwrap();
            StartupCargoCall {
                cmd: cmd.to_owned(),
                target_dir: target_dir.to_owned(),
                collie_env: collie_env.to_owned(),
                foxhound_env: foxhound_env.to_owned(),
                args: args.to_owned(),
            }
        })
        .collect()
}

#[cfg(unix)]
fn assert_isolated_startup_builds(rows: &[StartupCargoCall], side_targets: &[String]) {
    let build_rows: Vec<&StartupCargoCall> = rows.iter().filter(|r| r.cmd == "build").collect();
    assert_eq!(
        build_rows.len(),
        6,
        "expected 2 isolated startup builds per side (head, base, reference): {build_rows:#?}"
    );
    for side in side_targets {
        let iso_target = format!("{side}/perf-startup-isolated");
        for pkg in ["goodfetch-collie", "goodfetch-foxhound"] {
            let expected_args = format!(
                "build --locked --profile bench --package {pkg} --bin {pkg} --features executable"
            );
            assert!(
                build_rows.iter().any(|row| {
                    row.target_dir == iso_target
                        && row.collie_env.is_empty()
                        && row.foxhound_env.is_empty()
                        && row.args == expected_args
                }),
                "missing isolated build for {pkg} in {iso_target}: {build_rows:#?}"
            );
        }
    }
    assert!(
        build_rows
            .iter()
            .all(|row| !row.args.contains("goodfetch-crawl")),
        "isolated startup builds must never include goodfetch-crawl: {build_rows:#?}"
    );
}

#[cfg(unix)]
fn assert_isolated_startup_runs(
    rows: &[StartupCargoCall],
    side_targets: &[String],
    head_target_dir: &str,
) {
    let run_rows: Vec<&StartupCargoCall> = rows
        .iter()
        .filter(|r| r.cmd == "bench" && !r.args.contains("--no-run"))
        .collect();
    for side in side_targets {
        let collie_bin = format!(
            "{side}/perf-startup-isolated/release/goodfetch-collie{}",
            std::env::consts::EXE_SUFFIX
        );
        let foxhound_bin = format!(
            "{side}/perf-startup-isolated/release/goodfetch-foxhound{}",
            std::env::consts::EXE_SUFFIX
        );
        assert!(
            run_rows.iter().any(|row| {
                row.target_dir == *side
                    && row.args.contains("--package goodfetch-collie")
                    && !row.args.contains("new_probe")
                    && row.collie_env == collie_bin
                    && row.foxhound_env.is_empty()
            }),
            "collie startup run on {side} must pass {collie_bin}: {run_rows:#?}"
        );
        assert!(
            run_rows.iter().any(|row| {
                row.target_dir == *side
                    && row.args.contains("--package goodfetch-foxhound")
                    && row.args.contains("--bench startup")
                    && row.collie_env.is_empty()
                    && row.foxhound_env == foxhound_bin
            }),
            "foxhound startup run on {side} must pass {foxhound_bin}: {run_rows:#?}"
        );
        assert!(
            run_rows.iter().any(|row| {
                row.target_dir == *side
                    && row.args.contains("--bench heap")
                    && row.collie_env.is_empty()
                    && row.foxhound_env.is_empty()
            }),
            "non-startup heap run on {side} must clear stale startup envs: {run_rows:#?}"
        );
    }

    let head_collie_bin = format!(
        "{head_target_dir}/perf-startup-isolated/release/goodfetch-collie{}",
        std::env::consts::EXE_SUFFIX
    );
    let admission_rows: Vec<&StartupCargoCall> = run_rows
        .iter()
        .copied()
        .filter(|row| row.args.contains("startup::startup::new_probe"))
        .collect();
    assert_eq!(
        admission_rows.len(),
        20,
        "expected 20 admission runs for new startup benchmark: {admission_rows:#?}"
    );
    assert!(
        admission_rows.iter().all(|row| {
            row.target_dir == head_target_dir
                && row.collie_env == head_collie_bin
                && row.foxhound_env.is_empty()
        }),
        "every admission run for goodfetch-collie/startup must pass {head_collie_bin}: {admission_rows:#?}"
    );
}

/// `#4437`: `xtask perf build` compiles `goodfetch-collie` and
/// `goodfetch-foxhound` via separate `cargo build --locked --profile bench
/// --package <pkg> --bin <pkg> --features executable` calls into
/// `<side_target>/perf-startup-isolated` (without `goodfetch-crawl` feature
/// unification) for head, base, and reference; `xtask perf run` and `admit`
/// pass those absolute paths via `GOODFETCH_PERF_STARTUP_*_BIN` while clearing
/// stale outer env values on every Cargo invocation.
#[cfg(unix)]
#[test]
fn perf_build_and_run_isolate_startup_binaries_per_side_and_in_admission() {
    let workspace = Workspace::from_fixture("empty");
    startup_isolated_workspace(&workspace);
    let c0 = workspace.commit_all();
    workspace.write(
        "ci/perf-reference.toml",
        format!("revision = \"{c0}\"\n").as_bytes(),
    );
    let _c1 = workspace.commit_all();

    let (cargo, log_path) = startup_isolated_cargo(&workspace);
    let cache_file = workspace.path().join("local-cache/ref.json");
    let fp = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
    let stale_env = [
        ("CARGO", cargo.as_os_str()),
        ("GOODFETCH_PERF_JOBS", std::ffi::OsStr::new("4")),
        (
            "GOODFETCH_PERF_STARTUP_COLLIE_BIN",
            std::ffi::OsStr::new("/stale/collie"),
        ),
        (
            "GOODFETCH_PERF_STARTUP_FOXHOUND_BIN",
            std::ffi::OsStr::new("/stale/foxhound"),
        ),
    ];

    let built = workspace.xtask_with_env(
        &[
            "perf",
            "build",
            "--base",
            &c0,
            "--bench-targets",
            "goodfetch-collie/startup goodfetch-foxhound/startup goodfetch-foxhound/heap",
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &stale_env,
    );
    assert_eq!(built.code, 0, "{}", built.stderr);

    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    let target_dir = plan["target_directory"].as_str().unwrap().to_owned();

    let ran = workspace.xtask_with_env(
        &[
            "perf",
            "run",
            "--reference-cache",
            cache_file.to_str().unwrap(),
            "--host-fingerprint",
            fp,
        ],
        &stale_env,
    );
    assert_eq!(
        ran.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        ran.stdout, ran.stderr
    );

    let rows = parse_startup_cargo_calls(&log_path);
    let side_targets = [
        target_dir.clone(),
        format!("{target_dir}/perf-base"),
        format!("{target_dir}/perf-reference"),
    ];
    assert_isolated_startup_builds(&rows, &side_targets);
    assert_isolated_startup_runs(&rows, &side_targets, &target_dir);
}
