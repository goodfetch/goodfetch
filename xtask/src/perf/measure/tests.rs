use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::perf::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::{cargo_bench, cargo_bench_batches, measure_at_once_with_workers, size_limit};

fn relative_from_cwd(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().expect("invariant: process has a current directory");
    let mut relative = PathBuf::new();
    for component in cwd.components() {
        if matches!(component, Component::Normal(_)) {
            relative.push("..");
        }
    }
    let stripped = target
        .strip_prefix("/")
        .expect("invariant: unix temp path is absolute");
    relative.push(stripped);
    relative
}

fn write_fake_size_limit(root: &Path) {
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).expect("invariant: create fake node_modules/.bin");
    let script = bin.join("size-limit");
    std::fs::write(
        &script,
        "#!/bin/sh\nset -e\ntest -f node_modules/.bin/size-limit\nprintf '[{\"name\":\"collie\",\"size\":100}]\\n'\n",
    )
    .expect("invariant: write fake size-limit");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("invariant: chmod fake size-limit");
}

#[test]
fn size_limit_links_node_modules_from_relative_root() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    write_fake_size_limit(temp.path());
    let base = temp.path().join("base");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    let rel_root = relative_from_cwd(temp.path());
    let rel_base = rel_root.join("base");
    let report = temp.path().join("size-base.json");

    let written = size_limit(&rel_root, &rel_base, &report)
        .expect("size_limit should succeed with a relative workspace root");
    assert_eq!(written, report);
    let target = std::fs::read_link(base.join("node_modules"))
        .expect("base/node_modules should be a symlink");
    assert!(
        target.is_absolute(),
        "symlink target should be absolute, got {}",
        target.display()
    );
}

#[test]
fn size_limit_replaces_stale_self_loop_symlink() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    write_fake_size_limit(temp.path());
    let base = temp.path().join("base");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    std::os::unix::fs::symlink("./node_modules", base.join("node_modules"))
        .expect("invariant: seed stale self-loop symlink");
    let rel_root = relative_from_cwd(temp.path());
    let rel_base = rel_root.join("base");
    let report = temp.path().join("size-base.json");

    let written = size_limit(&rel_root, &rel_base, &report)
        .expect("size_limit should replace a stale self-loop symlink");
    assert_eq!(written, report);
    let body = std::fs::read_to_string(&report).expect("invariant: read report");
    assert!(body.contains("\"collie\""), "unexpected report: {body}");
}

fn expected_batch_args(packages: &[&str], benches: &[&str]) -> Vec<String> {
    let mut args = vec!["bench".to_owned(), "--locked".to_owned()];
    for pkg in packages {
        args.push("--package".to_owned());
        args.push((*pkg).to_owned());
    }
    args.push("--package".to_owned());
    args.push(BENCH_FEATURE_UNIFIER_PACKAGE.to_owned());
    for bench in benches {
        args.push("--bench".to_owned());
        args.push((*bench).to_owned());
    }
    args.push("--no-run".to_owned());
    args
}

/// `cargo_bench_batches` groups symmetric library targets into one batch,
/// avoids Cartesian-product over-compilation on asymmetric bench sets, and
/// always isolates `goodfetch-foxhound` and `goodfetch-collie` into separate
/// feature-isolated partitions from library bench crates.
#[test]
fn cargo_bench_batches_unifies_targets_and_isolates_collie_from_foxhound() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("invariant: xtask has workspace parent");
    let target_dir = workspace_root.join("target");
    let batch_args = |targets: &[&str]| -> Vec<Vec<String>> {
        let owned: Vec<String> = targets.iter().map(|t| (*t).to_owned()).collect();
        cargo_bench_batches(OsStr::new("cargo"), workspace_root, &target_dir, &owned)
            .into_iter()
            .map(|(_, cmd)| {
                cmd.get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect()
            })
            .collect()
    };

    // Symmetric library bench sets stay in 1 unified batch.
    assert_eq!(
        batch_args(&[
            "goodfetch-engine/instructions",
            "goodfetch-engine/heap",
            "goodfetch-frontier/instructions",
            "goodfetch-frontier/heap",
        ]),
        vec![expected_batch_args(
            &["goodfetch-engine", "goodfetch-frontier"],
            &["heap", "instructions"],
        )]
    );

    // Asymmetric library bench sets split by exact bench set so unselected
    // Cartesian-product benches (e.g. `goodfetch-frontier/heap`) are never built.
    assert_eq!(
        batch_args(&[
            "goodfetch-engine/instructions",
            "goodfetch-engine/heap",
            "goodfetch-frontier/instructions",
        ]),
        vec![
            expected_batch_args(&["goodfetch-engine"], &["heap", "instructions"]),
            expected_batch_args(&["goodfetch-frontier"], &["instructions"]),
        ]
    );

    // `goodfetch-foxhound` and `goodfetch-collie` are always isolated into
    // their own partitions away from library crates (3 partitions total when
    // all three are present).
    assert_eq!(
        batch_args(&[
            "goodfetch-collie/startup",
            "goodfetch-engine/instructions",
            "goodfetch-foxhound/heap",
            "goodfetch-foxhound/startup",
        ]),
        vec![
            expected_batch_args(&["goodfetch-engine"], &["instructions"]),
            expected_batch_args(&["goodfetch-foxhound"], &["heap", "startup"]),
            expected_batch_args(&["goodfetch-collie"], &["startup"]),
        ]
    );

    // Even when only one of `goodfetch-foxhound` or `goodfetch-collie` is
    // selected alongside library crates, it is still isolated into its own batch.
    assert_eq!(
        batch_args(&[
            "goodfetch-engine/instructions",
            "goodfetch-foxhound/instructions",
        ]),
        vec![
            expected_batch_args(&["goodfetch-engine"], &["instructions"]),
            expected_batch_args(&["goodfetch-foxhound"], &["instructions"]),
        ]
    );
    assert_eq!(
        batch_args(&[
            "goodfetch-engine/instructions",
            "goodfetch-collie/instructions",
        ]),
        vec![
            expected_batch_args(&["goodfetch-engine"], &["instructions"]),
            expected_batch_args(&["goodfetch-collie"], &["instructions"]),
        ]
    );
}

/// `measure_at_once` runs targets in parallel, preserves target order in the
/// combined report, and returns per-target raw chunks for additive caching.
#[test]
fn measure_at_once_runs_in_parallel_and_returns_per_target_chunks() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let barrier = temp.path().join("barrier");
    std::fs::create_dir_all(&barrier).expect("invariant: create barrier dir");
    let report = temp.path().join("reference.jsonl");
    std::fs::File::create(&report).expect("invariant: create report");
    let targets = vec![
        "goodfetch-engine/instructions".to_owned(),
        "goodfetch-frontier/heap".to_owned(),
    ];
    let by_target = measure_at_once_with_workers("reference", &targets, &report, 2, |target| {
        let safe = target.replace('/', "_");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"touch "$1/$2"
waited=0
while [ "$(ls "$1" | wc -l)" -lt 2 ]; do
  if [ "$waited" -ge 100 ]; then
    echo "targets did not run in parallel" >&2
    exit 1
  fi
  sleep 0.02
  waited=$((waited + 1))
done
printf '{"target":"%s"}\n' "$3""#,
            "sh",
        ])
        .arg(&barrier)
        .arg(&safe)
        .arg(target);
        cmd
    })
    .expect("parallel measure_at_once must succeed");

    assert_eq!(
        by_target
            .get("goodfetch-engine/instructions")
            .map(String::as_str),
        Some("{\"target\":\"goodfetch-engine/instructions\"}\n")
    );
    assert_eq!(
        by_target.get("goodfetch-frontier/heap").map(String::as_str),
        Some("{\"target\":\"goodfetch-frontier/heap\"}\n")
    );
    let combined = std::fs::read_to_string(&report).expect("invariant: read report");
    assert_eq!(
        combined,
        "{\"target\":\"goodfetch-engine/instructions\"}\n{\"target\":\"goodfetch-frontier/heap\"}\n"
    );
}

/// `ci/preserved-target-dirs.txt` preserves the perf reference target folder,
/// host-local reference cache JSON, and local checkpoint JSONL across worktree
/// checkouts (ADR 0071).
#[test]
fn preserved_target_dirs_includes_perf_reference_and_checkpoints() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("invariant: xtask has workspace parent");
    let raw = std::fs::read_to_string(workspace_root.join("ci/preserved-target-dirs.txt"))
        .expect("invariant: read ci/preserved-target-dirs.txt");
    let entries: Vec<&str> = raw
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .collect();
    for required in [
        "perf-base",
        "perf-base-tree",
        "perf-reference",
        "perf-reference-cache.json",
        "perf-checkpoints.jsonl",
        "stress-base",
    ] {
        assert!(
            entries.contains(&required),
            "ci/preserved-target-dirs.txt must include {required}: {entries:?}"
        );
    }
}

/// `cargo_bench` selects `BENCH_FEATURE_UNIFIER_PACKAGE` alongside the target
/// crate when the workspace contains it, so `[head]` reuses `counts --deep`'s
/// warm `--profile bench` artifacts, and omits it in minimal workspaces that
/// do not contain the unifier crate.
#[test]
fn cargo_bench_includes_feature_unifier_when_present_in_workspace() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("invariant: xtask has workspace parent");
    let cmd = cargo_bench(
        OsStr::new("cargo"),
        workspace_root,
        &workspace_root.join("target"),
        "goodfetch-engine/instructions",
    );
    let args: Vec<&OsStr> = cmd.get_args().collect();
    let packages: Vec<String> = args
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("--package"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        packages,
        vec![
            "goodfetch-engine".to_owned(),
            BENCH_FEATURE_UNIFIER_PACKAGE.to_owned()
        ],
        "cargo_bench must include {BENCH_FEATURE_UNIFIER_PACKAGE} in workspace: {args:?}"
    );

    let minimal = tempfile::tempdir().expect("invariant: tempdir");
    let minimal_cmd = cargo_bench(
        OsStr::new("cargo"),
        minimal.path(),
        &minimal.path().join("target"),
        "goodfetch-frontier/instructions",
    );
    let minimal_args: Vec<&OsStr> = minimal_cmd.get_args().collect();
    let minimal_packages: Vec<String> = minimal_args
        .windows(2)
        .filter(|pair| pair[0] == OsStr::new("--package"))
        .map(|pair| pair[1].to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        minimal_packages,
        vec!["goodfetch-frontier".to_owned()],
        "minimal workspace without {BENCH_FEATURE_UNIFIER_MANIFEST} must omit unifier: {minimal_args:?}"
    );
}
