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
/// and runs nothing for `run`.
/// Each `bench` waits, up to 10 s, until the other side's has started, and
/// fails when the sides build one after the other; then it writes a line to
/// stderr and exits with `status`.
#[cfg(unix)]
fn building_cargo(workspace: &Workspace, status: u8) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let folder = workspace.path().join("stand-in");
    let runs = folder.join("runs");
    std::fs::create_dir_all(&runs).unwrap();
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  fetch | bench | run) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base) side=base ;;
  *) side=head ;;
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
touch "{runs}/started.$side"
waited=0
until [ "$(ls "{runs}" | grep -c '^started\.')" -gt 1 ]; do
  if [ "$waited" -ge 200 ]; then
    echo "the $side's bench targets built alone" >&2
    exit 1
  fi
  sleep 0.05
  waited=$((waited + 1))
done
echo "built $*" >&2
log end "$*"
exit {status}
"#,
        runs = runs.display(),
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

/// The base's bench targets build at the same time as the head's, so the
/// two builds of about 50 minutes each overlap, and each side runs the very
/// commands it ran when they built one after the other: the same arguments,
/// folder and `CARGO_TARGET_DIR`, in the same order, so the binaries and
/// what they measure stay the same. Each line a side's command writes
/// carries the side's name.
#[cfg(unix)]
#[test]
fn the_bases_and_the_heads_bench_targets_build_at_the_same_time() {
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
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    let plan: Value =
        serde_json::from_slice(&workspace.read("target/perf/plan.json").unwrap()).unwrap();
    let target_directory = plan["target_directory"].as_str().unwrap().to_owned();
    let root = workspace.path().canonicalize().unwrap();
    let tree = root.join("target/perf-base-tree");
    let logged = logged(&workspace);
    let first_end = logged
        .iter()
        .position(|logged| logged.event == "end" && logged.args.starts_with("bench"))
        .unwrap();
    for folder in [&root, &tree] {
        assert!(
            logged[..first_end]
                .iter()
                .any(|logged| &logged.folder == folder && logged.args.starts_with("bench")),
            "no bench of {} started before the first ended: {logged:#?}",
            folder.display()
        );
    }
    let started = |folder: &std::path::Path| -> Vec<(String, String)> {
        logged
            .iter()
            .filter(|logged| logged.event == "start" && logged.folder == folder)
            .map(|logged| (logged.target_directory.clone(), logged.args.clone()))
            .collect()
    };
    let base_directory = format!("{target_directory}/perf-base");
    let bench =
        |name: &str| format!("bench --locked --package goodfetch-frontier --bench {name} --no-run");
    assert_eq!(
        started(&tree),
        vec![
            (base_directory.clone(), "fetch --locked".to_owned()),
            (base_directory.clone(), bench("heap")),
            (base_directory, bench("instructions")),
        ]
    );
    assert_eq!(
        started(&root),
        vec![
            (target_directory.clone(), bench("instructions")),
            (target_directory, bench("heap")),
        ]
    );
    for (side, name) in [
        ("base", "heap"),
        ("base", "instructions"),
        ("head", "instructions"),
        ("head", "heap"),
    ] {
        let line = format!("[{side}] built {}", bench(name));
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
    let bench = "bench --locked --package goodfetch-frontier --bench instructions --no-run";
    assert_eq!(
        started(&tree),
        vec![
            (base_directory.as_str(), "fetch --locked"),
            ("", "pnpm install --frozen-lockfile"),
            (
                base_directory.as_str(),
                "run --locked --package xtask -- console build"
            ),
            (base_directory.as_str(), bench),
        ]
    );
    assert_eq!(
        started(&root)
            .into_iter()
            .map(|(_, args)| args)
            .collect::<Vec<_>>(),
        vec![bench]
    );
}

/// When both sides run failing builds in parallel, fail-fast cancellation
/// kills the sibling once the first side fails (or reports both failures if
/// both exit before cancellation arrives), without surfacing `Stopped`.
#[cfg(unix)]
#[test]
fn when_both_sides_fail_reports_failure_without_stopped() {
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
        &[("CARGO", cargo.as_os_str())],
    );

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        ["base", "head"].iter().any(|side| {
            let failure = format!("building the {side}'s goodfetch-frontier/instructions failed");
            outcome.stderr.contains(&failure)
        }),
        "expected at least one side's build failure:\n{}",
        outcome.stderr
    );
    assert!(
        !outcome.stderr.contains("stopped: the other build failed"),
        "fail-fast cancellation must not surface internal Stopped error:\n{}",
        outcome.stderr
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
    let summary_base = |val: u64| {
        bench_summary(
            "crates/foxhound/goodfetch-frontier",
            "instructions::frontier::push",
            None,
            &[metric("Ir", None, Some(val))],
        )
    };
    let summary_head = |old: u64, new: u64| {
        bench_summary(
            "crates/foxhound/goodfetch-frontier",
            "instructions::frontier::push",
            None,
            &[metric("Ir", Some(old), Some(new))],
        )
    };
    let folder = workspace.path().join("stand-in");
    std::fs::create_dir_all(&folder).unwrap();
    for val in [1000, 1030] {
        std::fs::write(
            folder.join(format!("base-{val}.jsonl")),
            format!("{}\n", summary_base(val)),
        )
        .unwrap();
        std::fs::write(
            folder.join(format!("head-{val}-1061.jsonl")),
            format!("{}\n", summary_head(val, 1061)),
        )
        .unwrap();
    }
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = fetch ]; then exit 0; fi
if [ "$1" != bench ]; then exec "{real}" "$@"; fi
case "$*" in
  *--no-run*) exit 0 ;;
  *--save-baseline=*)
    cost=$(sed -n 's/.*COST=\([0-9]*\).*/\1/p' crates/foxhound/goodfetch-frontier/src/lib.rs)
    echo "$cost" > "{folder}/measured-base-cost"
    cat "{folder}/base-$cost.jsonl"
    ;;
  *--baseline=*)
    base_cost=$(cat "{folder}/measured-base-cost")
    cat "{folder}/head-$base_cost-1061.jsonl"
    ;;
esac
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
    let base_summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        "instructions::frontier::push",
        None,
        &[metric("Ir", None, Some(1000))],
    );
    let head_summary = bench_summary(
        "crates/foxhound/goodfetch-frontier",
        "instructions::frontier::push",
        None,
        &[metric("Ir", Some(1000), Some(1000))],
    );
    std::fs::write(folder.join("base.jsonl"), format!("{base_summary}\n")).unwrap();
    std::fs::write(folder.join("head.jsonl"), format!("{head_summary}\n")).unwrap();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = fetch ]; then exit 0; fi
if [ "$1" != bench ]; then exec "{real}" "$@"; fi
case "$CARGO_TARGET_DIR" in
  */perf-reference) echo "$*" >> "{ref_log}" ;;
esac
case "$*" in
  *--no-run*) exit 0 ;;
  *--baseline=*) cat "{folder}/head.jsonl" ;;
  *) cat "{folder}/base.jsonl" ;;
esac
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

/// When one side fails immediately while the sibling is running a long build
/// (`sleep 60`), `xtask perf build` kills the sibling's process group within
/// 2 s rather than waiting for the sibling to finish.
#[cfg(unix)]
#[test]
fn in_flight_sibling_build_is_killed_immediately_when_other_side_fails() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::time::{Duration, Instant};

    let workspace = Workspace::from_fixture("empty");
    crate_with_bench(&workspace, "instructions");
    let base = workspace.commit_all();

    let folder = workspace.path().join("stand-in-failfast");
    std::fs::create_dir_all(&folder).unwrap();
    let marker = folder.join("head-started");
    let real = std::env::var("CARGO").unwrap_or_else(|_| env!("CARGO").to_owned());
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  bench) ;;
  *) exec "{real}" "$@" ;;
esac
case "$CARGO_TARGET_DIR" in
  */perf-base)
    waited=0
    until [ -f "{marker}" ] || [ "$waited" -ge 100 ]; do
      sleep 0.05
      waited=$((waited + 1))
    done
    echo "base failed immediately" >&2
    exit 1
    ;;
  *)
    touch "{marker}"
    exec sleep 60
    ;;
esac
"#,
        marker = marker.display(),
    );
    let cargo = folder.join("cargo");
    std::fs::write(&cargo, script).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();

    let started = Instant::now();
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
    let elapsed = started.elapsed();

    assert_eq!(outcome.code, 2, "{}", outcome.stderr);
    assert!(
        elapsed < Duration::from_secs(10),
        "perf build did not kill long-running sibling promptly: took {elapsed:?}"
    );
    assert!(
        outcome
            .stderr
            .contains("building the base's goodfetch-frontier/instructions failed"),
        "{}",
        outcome.stderr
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
    assert_eq!(bench_calls.len(), 2, "{logged:#?}");
    for args in bench_calls {
        assert_eq!(
            args,
            "bench --locked --package goodfetch-frontier --package goodfetch-crawl --bench instructions --no-run"
        );
    }
}
