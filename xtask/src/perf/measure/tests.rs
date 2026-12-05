use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::git;
use crate::perf::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::{
    PoolJob, PoolSide, admission_filter, cargo_bench, cargo_bench_batches, has_valid_worktree,
    is_clean_tree_at, measure_at_once_with_workers, move_tree, reference_tree,
    remove_reference_tree, run_pool, size_limit, target_priority, target_tokens,
    verify_shadow_diff,
};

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
        cargo_bench_batches(
            OsStr::new("cargo"),
            workspace_root,
            &target_dir,
            &owned,
            false,
        )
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
        "goodfetch-frontier/instructions".to_owned(),
    ];
    let by_target = measure_at_once_with_workers("reference", &targets, &report, 2, |target, _| {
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
        by_target
            .get("goodfetch-frontier/instructions")
            .map(String::as_str),
        Some("{\"target\":\"goodfetch-frontier/instructions\"}\n")
    );
    let combined = std::fs::read_to_string(&report).expect("invariant: read report");
    assert_eq!(
        combined,
        "{\"target\":\"goodfetch-engine/instructions\"}\n{\"target\":\"goodfetch-frontier/instructions\"}\n"
    );
}

/// Wait-any scheduling never stalls queued fast targets behind an older slow
/// target: with 2 tokens and 3 jobs (`slow`, `fast1`, `fast2`), `fast2` starts
/// as soon as `fast1` exits while `slow` is still running.
#[test]
fn wait_any_pool_does_not_stall_behind_slow_oldest_job() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let slow_started = temp.path().join("slow.started");
    let fast2_done = temp.path().join("fast2.done");

    let make_job = |index: usize, target: &str, script: &str| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script, "sh"])
            .arg(&slow_started)
            .arg(&fast2_done);
        PoolJob {
            side: PoolSide::Base,
            target: target.to_owned(),
            priority: 2,
            tokens: 1,
            part: temp.path().join(format!("{index}.jsonl")),
            what: format!("test job {target}"),
            command: cmd,
        }
    };

    let jobs = vec![
        // Slow job waits until fast2 has completed (would deadlock under FIFO wait_oldest!).
        make_job(
            0,
            "goodfetch-a/instructions",
            r#"touch "$1"
waited=0
while [ ! -e "$2" ]; do
  if [ "$waited" -ge 150 ]; then
    echo "fast2 was stalled behind slow job" >&2
    exit 1
  fi
  sleep 0.02
  waited=$((waited + 1))
done
printf '{"job":"slow"}\n'"#,
        ),
        // Fast1 exits immediately once slow has started.
        make_job(
            1,
            "goodfetch-b/instructions",
            r#"waited=0
while [ ! -e "$1" ]; do
  sleep 0.01
  waited=$((waited + 1))
done
printf '{"job":"fast1"}\n'"#,
        ),
        // Fast2 must be launched when fast1 finishes, unblocking slow.
        make_job(
            2,
            "goodfetch-c/instructions",
            r#"touch "$2"
printf '{"job":"fast2"}\n'"#,
        ),
    ];

    let mut tail_events = Vec::new();
    let completed = run_pool(jobs, 2, true, Some(&mut |active| tail_events.push(active)))
        .expect("wait-any pool must launch fast2 while slow is still running");

    assert_eq!(completed.len(), 3);
    assert_eq!(
        tail_events,
        vec![2],
        "tail callback must fire once when pending drains and <=2 active remain"
    );
}

/// `goodfetch-frontier/heap` reserves `min(8, budget)` tokens with matching
/// `GUNGRAUN_PARALLEL`, orders ahead of other `*/heap` and non-heap targets,
/// backfills small jobs within the global budget while a large job runs, and
/// never exceeds `budget`.
#[test]
fn token_pool_enforces_global_budget_with_gungraun_parallel() {
    assert_eq!(target_priority("goodfetch-frontier/heap"), 0);
    assert_eq!(target_priority("goodfetch-engine/heap"), 1);
    assert_eq!(target_priority("goodfetch-engine/instructions"), 2);

    assert_eq!(target_tokens("goodfetch-frontier/heap", 32), 8);
    assert_eq!(target_tokens("goodfetch-frontier/heap", 4), 4);
    assert_eq!(target_tokens("goodfetch-engine/heap", 32), 1);
    assert_eq!(target_tokens("goodfetch-engine/instructions", 32), 1);

    // Budget 10: two `goodfetch-frontier/heap` (8 tokens each) + two small (1 token each).
    // While heap-1 (8) runs, both small jobs (1+1=2) backfill inside budget 10,
    // while heap-2 (8) waits until heap-1 finishes so active tokens never exceed 10.
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let tokens_dir = temp.path().join("tokens");
    std::fs::create_dir_all(&tokens_dir).expect("invariant: create tokens dir");
    let budget = 10;

    let make_job = |index: usize, side: PoolSide, target: &str| {
        let tokens = target_tokens(target, budget);
        let mut cmd = Command::new("sh");
        cmd.env("GUNGRAUN_PARALLEL", tokens.to_string())
            .args([
                "-c",
                r#"set -e
dir="$1"
id="$2"
tok="$3"
budget="$4"
if [ "$GUNGRAUN_PARALLEL" != "$tok" ]; then
  echo "expected GUNGRAUN_PARALLEL=$tok got $GUNGRAUN_PARALLEL" >&2
  exit 1
fi
printf '%s\n' "$tok" > "$dir/$id"
sum=0
for f in "$dir"/*; do
  [ -f "$f" ] || continue
  v=$(cat "$f" 2>/dev/null || echo 0)
  sum=$((sum + v))
done
if [ "$sum" -gt "$budget" ]; then
  echo "token budget exceeded: $sum > $budget" >&2
  exit 1
fi
sleep 0.05
rm -f "$dir/$id"
printf '{"target":"%s","parallel":%s}\n' "$5" "$GUNGRAUN_PARALLEL""#,
                "sh",
            ])
            .arg(&tokens_dir)
            .arg(format!("{index}"))
            .arg(tokens.to_string())
            .arg(budget.to_string())
            .arg(target);
        PoolJob {
            side,
            target: target.to_owned(),
            priority: target_priority(target),
            tokens,
            part: temp.path().join(format!("{index}.jsonl")),
            what: format!("budget test {target}"),
            command: cmd,
        }
    };

    let jobs = vec![
        make_job(0, PoolSide::Head, "goodfetch-engine/instructions"),
        make_job(1, PoolSide::Base, "goodfetch-frontier/heap"),
        make_job(2, PoolSide::Head, "goodfetch-frontier/heap"),
        make_job(3, PoolSide::Base, "goodfetch-engine/instructions"),
    ];

    let completed =
        run_pool(jobs, budget, false, None).expect("token pool must never exceed global budget");
    assert_eq!(completed.len(), 4);
}

/// Tail emission gates on `pool.used_tokens <= 2` (not `running.len() <= 2`):
/// two 8-token jobs (`used_tokens = 16`) must NOT fire early at `t = 0`, and
/// instead emit once at loop drain (`active = 0`). When `emit_tail = false`,
/// zero tail events fire.
#[test]
fn tail_marker_gates_on_used_tokens_and_emits_once_at_drain() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let make_8tok_job = |index: usize, side: PoolSide| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 0.03; printf '{\"ok\":true}\\n'"]);
        PoolJob {
            side,
            target: "goodfetch-frontier/heap".to_owned(),
            priority: 0,
            tokens: 8,
            part: temp.path().join(format!("{index}.jsonl")),
            what: format!("heap job {index}"),
            command: cmd,
        }
    };

    let jobs = vec![
        make_8tok_job(0, PoolSide::Base),
        make_8tok_job(1, PoolSide::Head),
    ];
    let mut tail_events = Vec::new();
    let completed = run_pool(jobs, 16, true, Some(&mut |active| tail_events.push(active)))
        .expect("two 8-token jobs must succeed");
    assert_eq!(completed.len(), 2);
    assert_eq!(
        tail_events,
        vec![0],
        "used_tokens=16 (2x8) must not fire early; must emit once at drain with active=0"
    );

    let suppressed_jobs = vec![make_8tok_job(2, PoolSide::Admission)];
    let mut suppressed_events = Vec::new();
    let completed = run_pool(
        suppressed_jobs,
        16,
        false,
        Some(&mut |active| suppressed_events.push(active)),
    )
    .expect("suppressed pool must succeed");
    assert_eq!(completed.len(), 1);
    assert!(
        suppressed_events.is_empty(),
        "emit_tail=false must emit zero tail events: {suppressed_events:?}"
    );
}

#[test]
fn admission_filter_derives_exact_target_and_module_path_filter() {
    assert_eq!(
        admission_filter("goodfetch-frontier/instructions::frontier::push"),
        Some((
            "goodfetch-frontier/instructions".to_owned(),
            "instructions::frontier::push".to_owned()
        ))
    );
    assert_eq!(
        admission_filter("goodfetch-frontier/heap::frontier::enqueue/hundred_thousand_urls"),
        Some((
            "goodfetch-frontier/heap".to_owned(),
            "heap::frontier::enqueue::hundred_thousand_urls".to_owned()
        ))
    );
    assert_eq!(admission_filter("no-slash"), None);
}

#[test]
fn shadow_diff_passes_within_half_percent_and_fails_loudly_above() {
    let summary = |ir: u64| {
        serde_json::json!({
            "version": "7",
            "module_path": "instructions::frontier::push",
            "id": null,
            "package_dir": "crates/foxhound/goodfetch-frontier",
            "profiles": [{
                "data": { "total": { "metrics": { "Ir": { "values": { "new": ir } } } } }
            }]
        })
        .to_string()
    };

    // Exact 0.50% difference (1_000_000 vs 1_005_000) is within tolerance.
    verify_shadow_diff(
        "head",
        "goodfetch-frontier/instructions",
        &summary(1_000_000),
        &summary(1_005_000),
    )
    .expect("0.50% diff must pass shadow tolerance");

    // 0.51% difference (1_000_000 vs 1_005_100) must fail loudly.
    let err = verify_shadow_diff(
        "head",
        "goodfetch-frontier/instructions",
        &summary(1_000_000),
        &summary(1_005_100),
    )
    .expect_err("0.51% diff must fail shadow check loudly");
    let msg = err.to_string();
    assert!(
        msg.contains("perf cache shadow mismatch") && msg.contains("0.50%"),
        "unexpected shadow error: {msg}"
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

fn init_temp_repo(repo: &Path) -> String {
    std::fs::create_dir_all(repo).expect("invariant: create repo dir");
    git::text(repo, &["init", "--quiet"]).expect("invariant: git init");
    git::text(repo, &["config", "user.name", "Test"]).expect("invariant: git config name");
    git::text(repo, &["config", "user.email", "test@example.com"])
        .expect("invariant: git config email");
    git::text(repo, &["config", "commit.gpgsign", "false"]).expect("invariant: git config gpgsign");
    std::fs::write(repo.join("README.md"), "hello\n").expect("invariant: write README");
    git::text(repo, &["add", "README.md"]).expect("invariant: git add");
    git::text(repo, &["commit", "--quiet", "-m", "initial"]).expect("invariant: git commit");
    git::commit(repo, "HEAD").expect("invariant: resolve HEAD")
}

#[test]
fn move_tree_recovers_from_dangling_gitdir_pointer() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let repo = temp.path().join("repo");
    let head = init_temp_repo(&repo);

    let tree = repo.join("target/perf-base-tree");
    std::fs::create_dir_all(&tree).expect("invariant: create stale tree dir");
    std::fs::write(
        tree.join(".git"),
        "gitdir: /nonexistent/goodfetch/.git/worktrees/perf-base-tree\n",
    )
    .expect("invariant: write dangling gitfile");
    std::fs::write(tree.join("stale.txt"), "leftover\n").expect("invariant: write stale file");

    assert!(
        !has_valid_worktree(&tree),
        "dangling gitdir pointer must not be treated as a valid worktree"
    );
    move_tree(&repo, &tree, &head).expect("move_tree must self-heal a dangling gitdir pointer");
    assert!(has_valid_worktree(&tree));
    assert!(is_clean_tree_at(&tree, &head));
    assert!(!tree.join("stale.txt").exists());
    assert_eq!(
        std::fs::read_to_string(tree.join("README.md")).expect("invariant: read README"),
        "hello\n"
    );

    // Reference tree removal must also self-heal a dangling gitfile.
    let ref_tree = reference_tree(&repo);
    std::fs::create_dir_all(&ref_tree).expect("invariant: create stale ref tree");
    std::fs::write(
        ref_tree.join(".git"),
        "gitdir: /nonexistent/goodfetch/.git/worktrees/perf-reference-tree\n",
    )
    .expect("invariant: write dangling ref gitfile");
    remove_reference_tree(&repo)
        .expect("remove_reference_tree must self-heal a dangling gitdir pointer");
    assert!(!ref_tree.exists());
}

#[test]
fn move_tree_rejects_empty_git_dir_without_detaching_parent_repo() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let repo = temp.path().join("repo");
    let head = init_temp_repo(&repo);
    let parent_branch_before = git::text(&repo, &["symbolic-ref", "--short", "HEAD"])
        .expect("invariant: parent repo starts on a branch");

    let tree = repo.join("target/perf-base-tree");
    std::fs::create_dir_all(tree.join(".git")).expect("invariant: create empty .git dir");
    std::fs::write(tree.join("stale.txt"), "leftover\n").expect("invariant: write stale file");

    assert!(
        !has_valid_worktree(&tree),
        "empty .git directory must not pass has_valid_worktree via parent repo walk-up"
    );
    move_tree(&repo, &tree, &head)
        .expect("move_tree must replace stale tree containing empty .git dir");
    assert!(has_valid_worktree(&tree));
    assert!(is_clean_tree_at(&tree, &head));
    assert!(!tree.join("stale.txt").exists());

    let parent_branch_after = git::text(&repo, &["symbolic-ref", "--short", "HEAD"])
        .expect("parent repo HEAD must remain attached to its branch");
    assert_eq!(parent_branch_after.trim(), parent_branch_before.trim());
}
