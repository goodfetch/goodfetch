use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use crate::git;
use crate::metadata;
use crate::perf::reference_cache::{self, CacheEntry, CacheHits, HostFingerprint, TreePosition};
use crate::perf::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::{
    Plan, PoolJob, PoolPolicy, PoolSide, PreparedRun, Reference, SKIP_AUX_ENV,
    STARTUP_COLLIE_BIN_ENV, STARTUP_FOXHOUND_BIN_ENV, STARTUP_ISOLATED_TARGET, StartupBinarySpec,
    TargetParallelism, admission_command, admission_filter, cargo_bench, cargo_bench_batches,
    cargo_command, cargo_startup_binary_builds, has_valid_worktree,
    hash_head_executables_from_messages, is_clean_tree_at, is_heavy_memory_target, make_bench_job,
    max_parallel_perf_trees, measure_at_once_with_workers, measure_head_base_aux_reports,
    move_tree, needs_size_limit_prepare, parse_bool_env_value, persist_cache_entries,
    plan_head_jobs, prepare_size_limit_trees_with, reference_cache_missing_aux, reference_tree,
    remove_reference_tree, resolve_mem_available_gib_with, run_pool, select_base_targets,
    serial_tree_cargo_build_jobs, should_serialize_heavy_perf_jobs, size_limit_prep_targets,
    target_parallelism, target_priority, target_tokens, verify_shadow_diff,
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

fn write_fake_size_limit(root: &Path, script_body: &str) {
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).expect("invariant: create fake node_modules/.bin");
    let script = bin.join("size-limit");
    std::fs::write(&script, script_body).expect("invariant: write fake size-limit");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("invariant: chmod fake size-limit");
}

#[test]
fn size_limit_uses_node_path_without_creating_symlinks_from_relative_root() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path().join("head");
    let base = temp.path().join("base");
    let out = temp.path().join("out");
    std::fs::create_dir_all(&root).expect("invariant: create head dir");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    std::fs::create_dir_all(&out).expect("invariant: create out dir");
    std::fs::write(root.join(".size-limit.json"), b"[]").expect("invariant: write head config");
    std::fs::write(base.join(".size-limit.json"), b"[]").expect("invariant: write base config");

    let expected_modules = std::fs::canonicalize(&root)
        .expect("invariant: canonicalize head")
        .join("node_modules");
    write_fake_size_limit(
        &root,
        &format!(
            "#!/bin/sh\nset -e\ncase \":$NODE_PATH:\" in\n  *:{}:*) ;;\n  *) echo \"NODE_PATH missing head node_modules: $NODE_PATH\" >&2; exit 1 ;;\nesac\nprintf '[{{\"name\":\"collie\",\"passed\":true,\"size\":100,\"sizeLimit\":500}}]\\n'\n",
            expected_modules.display()
        ),
    );

    let rel_root = relative_from_cwd(&root);
    let rel_base = relative_from_cwd(&base);
    let (size_base, size_head, _, _) = measure_head_base_aux_reports(
        &rel_root,
        &rel_base,
        &out,
        crate::perf::bundle::measure_with_node_path,
    )
    .expect("NODE_PATH bundle measurement should succeed with relative paths");

    assert_eq!(size_base, Some(out.join("size-base.json")));
    assert_eq!(size_head, Some(out.join("size-head.json")));
    assert!(
        std::fs::symlink_metadata(base.join("node_modules")).is_err(),
        "zero node_modules symlinks may be created in base worktree"
    );
    assert!(
        !std::fs::symlink_metadata(root.join("node_modules"))
            .expect("head node_modules exists")
            .file_type()
            .is_symlink(),
        "head node_modules must remain a real directory, not a symlink"
    );
}

#[test]
fn size_limit_fails_closed_on_nonzero_ceiling_breach_without_symlinks() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path().join("head");
    let base = temp.path().join("base");
    let out = temp.path().join("out");
    std::fs::create_dir_all(&root).expect("invariant: create head dir");
    std::fs::create_dir_all(&base).expect("invariant: create base dir");
    std::fs::create_dir_all(&out).expect("invariant: create out dir");
    std::fs::write(root.join(".size-limit.json"), b"[]").expect("invariant: write head config");
    std::fs::write(base.join(".size-limit.json"), b"[]").expect("invariant: write base config");

    write_fake_size_limit(
        &root,
        "#!/bin/sh\nprintf '[{\"name\":\"collie-client\",\"passed\":false,\"size\":90000,\"sizeLimit\":83968}]\\n'\nexit 1\n",
    );

    let (size_base, size_head, _, _) = measure_head_base_aux_reports(
        &root,
        &base,
        &out,
        crate::perf::bundle::measure_with_node_path,
    )
    .expect("ceiling breach collects JSON so compare() enforces head ceilings after cleanup");
    let head_report = size_head.expect("head size-limit report written");
    assert!(size_base.is_some(), "base size-limit report written");
    let failed = crate::perf::bundle::failed_entries(&head_report).expect("read failed entries");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].name, "collie-client");
    assert_eq!(failed[0].size, 90_000);
    assert!(
        std::fs::symlink_metadata(base.join("node_modules")).is_err(),
        "zero node_modules symlinks may be created even on failure"
    );

    // Non-zero exit without any breached entry must still fail closed immediately.
    write_fake_size_limit(
        &root,
        "#!/bin/sh\nprintf '[{\"name\":\"collie-client\",\"passed\":true,\"size\":40000,\"sizeLimit\":83968}]\\n'\nexit 1\n",
    );
    let err = measure_head_base_aux_reports(
        &root,
        &base,
        &out,
        crate::perf::bundle::measure_with_node_path,
    )
    .expect_err("non-zero size-limit exit without breached entries must fail closed");
    assert!(
        err.to_string().contains("exited non-zero"),
        "unexpected error message: {err}"
    );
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
            gungraun_home: None,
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
            gungraun_home: None,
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
            gungraun_home: None,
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
        "perf-startup-isolated",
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

fn build_proof1_startup_fixture(root: &Path) -> (Vec<metadata::Package>, PathBuf, String) {
    use std::fmt::Write as _;

    let collie_src = root.join("crates/goodfetch-collie/benches/startup.rs");
    let foxhound_src = root.join("crates/foxhound/goodfetch-foxhound/benches/startup.rs");
    let engine_src = root.join("crates/goodfetch-engine/benches/instructions.rs");
    for src in [&collie_src, &foxhound_src, &engine_src] {
        std::fs::create_dir_all(src.parent().expect("parent")).expect("mkdir");
        std::fs::write(src, "// bench\n").expect("write bench");
    }

    let collie_driver = root.join("target/collie-startup-driver");
    let foxhound_driver = root.join("target/foxhound-startup-driver");
    let engine_exe = root.join("target/engine-instructions");
    let collie_bin = root.join("target/goodfetch-collie");
    let hello_fixture = root.join("crates/goodfetch-collie/benches/fixtures/hello.jsonl");
    std::fs::create_dir_all(collie_driver.parent().expect("parent")).expect("mkdir");
    std::fs::create_dir_all(hello_fixture.parent().expect("parent")).expect("mkdir");
    std::fs::write(&collie_driver, b"identical-collie-driver").expect("write");
    std::fs::write(&foxhound_driver, b"identical-foxhound-driver").expect("write");
    std::fs::write(&engine_exe, b"engine-exe-v1").expect("write");
    std::fs::write(&collie_bin, b"collie-bin-v2-changed").expect("write");
    std::fs::write(&hello_fixture, b"{\"hello\":2}\n").expect("write");

    let packages: Vec<metadata::Package> = serde_json::from_value(serde_json::json!([
        {
            "name": "goodfetch-collie",
            "manifest_path": root.join("crates/goodfetch-collie/Cargo.toml"),
            "dependencies": [],
            "targets": [{ "name": "startup", "kind": ["bench"], "src_path": collie_src }]
        },
        {
            "name": "goodfetch-foxhound",
            "manifest_path": root.join("crates/foxhound/goodfetch-foxhound/Cargo.toml"),
            "dependencies": [],
            "targets": [{ "name": "startup", "kind": ["bench"], "src_path": foxhound_src }]
        },
        {
            "name": "goodfetch-engine",
            "manifest_path": root.join("crates/goodfetch-engine/Cargo.toml"),
            "dependencies": [],
            "targets": [{ "name": "instructions", "kind": ["bench"], "src_path": engine_src }]
        }
    ]))
    .expect("deserialize packages");
    let messages = [
        serde_json::json!({
            "reason": "compiler-artifact",
            "executable": collie_driver,
            "target": { "name": "startup", "kind": ["bench"], "src_path": collie_src }
        }),
        serde_json::json!({
            "reason": "compiler-artifact",
            "executable": foxhound_driver,
            "target": { "name": "startup", "kind": ["bench"], "src_path": foxhound_src }
        }),
        serde_json::json!({
            "reason": "compiler-artifact",
            "executable": engine_exe,
            "target": { "name": "instructions", "kind": ["bench"], "src_path": engine_src }
        }),
    ];
    let mut stdout = String::new();
    for entry in &messages {
        writeln!(stdout, "{entry}").expect("write compiler-artifact json line");
    }
    (packages, collie_driver, stdout)
}

fn write_proof1_legacy_cache(
    cache_path: &Path,
    driver_sha: &str,
    engine_sha: &str,
    fp: &HostFingerprint,
) {
    let legacy_json = serde_json::json!({
        "schema_version": reference_cache::SCHEMA_VERSION,
        "next_seq": 2,
        "commit_targets": [],
        "commit_sides": [],
        "head_executables": [
            {
                "target": "goodfetch-collie/startup",
                "exe_sha256": driver_sha,
                "fingerprint": fp,
                "gungraun_jsonl": "{\"id\":\"stale-startup\"}\n",
                "last_used_seq": 1
            },
            {
                "target": "goodfetch-engine/instructions",
                "exe_sha256": engine_sha,
                "fingerprint": fp,
                "gungraun_jsonl": "{\"id\":\"cached-engine\"}\n",
                "last_used_seq": 2
            }
        ]
    });
    std::fs::write(
        cache_path,
        serde_json::to_vec_pretty(&legacy_json).expect("serialize legacy cache"),
    )
    .expect("write legacy cache");
}

/// Proof #1 (`#4474` N-01): `hash_head_executables_from_messages` excludes
/// `goodfetch-collie/startup` and `goodfetch-foxhound/startup`, and
/// `plan_head_jobs` forces a cache MISS on a startup bench even when the
/// driver executable bytes are unchanged and a legacy `head_executables`
/// record exists in `perf-reference-cache.json`.
#[test]
fn proof1_startup_benches_skip_head_executable_hashing_and_plan_miss() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path();
    let (packages, collie_driver, stdout) = build_proof1_startup_fixture(root);
    let targets = vec![
        "goodfetch-collie/startup".to_owned(),
        "goodfetch-foxhound/startup".to_owned(),
        "goodfetch-engine/instructions".to_owned(),
    ];

    let hashes = hash_head_executables_from_messages(&packages, root, &targets, stdout.as_bytes())
        .expect("hashing messages");
    assert!(
        !hashes.contains_key("goodfetch-collie/startup"),
        "goodfetch-collie/startup must be excluded from head_executable_hashes"
    );
    assert!(
        !hashes.contains_key("goodfetch-foxhound/startup"),
        "goodfetch-foxhound/startup must be excluded from head_executable_hashes"
    );
    let engine_sha = hashes
        .get("goodfetch-engine/instructions")
        .expect("normal bench must still be hashed")
        .clone();

    // Even if a pre-fix plan.json and pre-fix cache file both contain a startup
    // head_executable entry matching the driver hash, plan_head_jobs MUST MISS
    // for startup and HIT for engine.
    let cache_path = root.join("target/perf-reference-cache.json");
    let fp = HostFingerprint {
        cpu_model: "test-cpu".to_owned(),
        kernel: "test-kernel".to_owned(),
        rustc_version: "rustc 1.99".to_owned(),
        ci_image_digest: "goodfetch-ci:0000000000000000".to_owned(),
        ..HostFingerprint::default()
    };
    let driver_sha = reference_cache::sha256_file(&collie_driver).expect("hash driver");
    write_proof1_legacy_cache(&cache_path, &driver_sha, &engine_sha, &fp);

    let mut plan_hashes = BTreeMap::new();
    plan_hashes.insert("goodfetch-collie/startup".to_owned(), driver_sha);
    plan_hashes.insert("goodfetch-engine/instructions".to_owned(), engine_sha);
    let plan = Plan {
        base: "0000000000000000000000000000000000000000".to_owned(),
        head_commit: None,
        head_targets: vec![
            "goodfetch-collie/startup".to_owned(),
            "goodfetch-engine/instructions".to_owned(),
        ],
        base_targets: Vec::new(),
        base_cached_targets: BTreeSet::new(),
        head_executable_hashes: plan_hashes,
        target_directory: root.join("target"),
        reference: None,
        reference_cache: Some(cache_path.clone()),
        fingerprint: Some(fp.clone()),
    };
    let mut prepared = PreparedRun {
        base_chunks: BTreeMap::new(),
        head_chunks: BTreeMap::new(),
        ref_chunks: BTreeMap::new(),
        exe_reused_head: BTreeMap::new(),
        shadow_expected: Vec::new(),
        jobs: Vec::new(),
        cached_reference_entry: None,
        head_clean_commit: None,
        cache_hits: CacheHits::default(),
    };
    plan_head_jobs(
        OsStr::new("cargo"),
        root,
        &plan,
        &cache_path,
        &fp,
        PoolPolicy::new(1, false),
        false,
        &root.join("target/gungraun"),
        &root.join("target/parts"),
        &mut prepared,
    );

    assert!(
        !prepared
            .head_chunks
            .contains_key("goodfetch-collie/startup"),
        "startup bench must NOT reuse cached head_executables chunk"
    );
    assert!(
        prepared
            .jobs
            .iter()
            .any(|job| job.side == PoolSide::Head && job.target == "goodfetch-collie/startup"),
        "startup bench must be scheduled to run on cache miss"
    );
    assert_eq!(
        prepared
            .head_chunks
            .get("goodfetch-engine/instructions")
            .map(String::as_str),
        Some("{\"id\":\"cached-engine\"}\n")
    );
    assert_eq!(
        reference_cache::purge_excluded_head_executables(&cache_path).expect("purge"),
        1
    );
}

#[test]
fn max_parallel_perf_trees_respects_cores_and_mem_thresholds() {
    assert_eq!(max_parallel_perf_trees(0, 32, Some(140)), 0);
    assert_eq!(max_parallel_perf_trees(1, 32, Some(140)), 1);
    assert_eq!(max_parallel_perf_trees(3, 23, Some(140)), 1);
    assert_eq!(max_parallel_perf_trees(3, 24, None), 1);
    // 40 GiB headroom + 30 GiB/tree: < 100 -> 1, 100..=129 (incl. 114 GiB on CCX53) -> 2, >= 130 -> 3.
    assert_eq!(max_parallel_perf_trees(2, 24, Some(80)), 1);
    assert_eq!(max_parallel_perf_trees(3, 24, Some(99)), 1);
    assert_eq!(max_parallel_perf_trees(3, 24, Some(100)), 2);
    assert_eq!(max_parallel_perf_trees(3, 24, Some(114)), 2);
    assert_eq!(max_parallel_perf_trees(2, 24, Some(128)), 2);
    assert_eq!(max_parallel_perf_trees(3, 24, Some(129)), 2);
    assert_eq!(max_parallel_perf_trees(3, 24, Some(130)), 3);
    assert_eq!(max_parallel_perf_trees(2, 24, Some(140)), 2);
}

#[test]
fn resolve_mem_available_gib_prefers_override_and_falls_back_to_live_probe() {
    assert_eq!(
        resolve_mem_available_gib_with(Some(128), || {
            panic!("live host memory probe must not run when override is set")
        }),
        Some(128)
    );
    assert_eq!(
        resolve_mem_available_gib_with(Some(0), || {
            panic!("live host memory probe must not run when override is zero")
        }),
        Some(0)
    );
    assert_eq!(resolve_mem_available_gib_with(None, || Some(99)), Some(99));
    assert_eq!(resolve_mem_available_gib_with(None, || None), None);
}

#[test]
fn serial_tree_cargo_build_jobs_preserves_explicit_cargo_jobs_and_enforces_caps() {
    // Explicit GOODFETCH_PERF_JOBS always enforces granted_cores.
    assert_eq!(serial_tree_cargo_build_jobs(8, true, None), Some(8));
    assert_eq!(serial_tree_cargo_build_jobs(8, true, Some("32")), Some(8));
    assert_eq!(serial_tree_cargo_build_jobs(8, true, Some("4")), Some(8));

    // Without GOODFETCH_PERF_JOBS, preserve explicit caller CARGO_BUILD_JOBS <= granted_cores.
    assert_eq!(serial_tree_cargo_build_jobs(16, false, Some("4")), None);
    assert_eq!(serial_tree_cargo_build_jobs(16, false, Some("16")), None);
    assert_eq!(serial_tree_cargo_build_jobs(16, false, Some(" 6 ")), None);
    // Non-positive-usize Cargo syntax (e.g. `-2` or `default`) is preserved for Cargo to handle.
    assert_eq!(serial_tree_cargo_build_jobs(16, false, Some("-2")), None);
    assert_eq!(
        serial_tree_cargo_build_jobs(16, false, Some("default")),
        None
    );

    // Clamp an outer CARGO_BUILD_JOBS that exceeds the cgroup/granted core cap.
    assert_eq!(serial_tree_cargo_build_jobs(8, false, Some("32")), Some(8));

    // When CARGO_BUILD_JOBS is unset or blank, pass granted_cores.
    assert_eq!(serial_tree_cargo_build_jobs(16, false, None), Some(16));
    assert_eq!(serial_tree_cargo_build_jobs(16, false, Some("")), Some(16));
    assert_eq!(
        serial_tree_cargo_build_jobs(16, false, Some("   ")),
        Some(16)
    );
    assert_eq!(serial_tree_cargo_build_jobs(0, false, None), Some(1));
}

fn sample_host_fingerprint() -> HostFingerprint {
    HostFingerprint {
        cpu_model: "test-cpu".to_owned(),
        kernel: "test-kernel".to_owned(),
        rustc_version: "rustc 1.94.0".to_owned(),
        ci_image_digest: "none".to_owned(),
        valgrind_version: "valgrind-3.22.0".to_owned(),
        gungraun_runner_version: "0.18.1".to_owned(),
        glibc_version: "2.39".to_owned(),
        tmpdir: "/tmp".to_owned(),
        rustflags: String::new(),
        cargo_profile_bench: BTreeMap::new(),
        callgrind_names: String::new(),
    }
}

fn empty_prepared_run(head_clean_commit: Option<&str>) -> PreparedRun {
    PreparedRun {
        base_chunks: BTreeMap::new(),
        head_chunks: BTreeMap::new(),
        ref_chunks: BTreeMap::new(),
        exe_reused_head: BTreeMap::new(),
        shadow_expected: Vec::new(),
        jobs: Vec::new(),
        cached_reference_entry: None,
        head_clean_commit: head_clean_commit.map(str::to_owned),
        cache_hits: CacheHits::default(),
    }
}

#[test]
fn persist_cache_entries_backfills_exe_reused_head_into_clean_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    let cache_path = root.join("perf-cache.json");
    let fp = sample_host_fingerprint();
    let head_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let engine_sha = "e".repeat(64);
    let engine_chunk = "{\"id\":\"cached-engine\"}\n".to_owned();
    let startup_chunk = "{\"id\":\"fresh-startup\"}\n".to_owned();

    let seed = [(
        "goodfetch-engine/instructions".to_owned(),
        engine_sha.clone(),
        engine_chunk.clone(),
    )];
    reference_cache::save_head_executables(&cache_path, &fp, &seed).expect("seed head exe");

    let plan = Plan {
        base: "0000000000000000000000000000000000000000".to_owned(),
        head_commit: None,
        head_targets: vec![
            "goodfetch-collie/startup".to_owned(),
            "goodfetch-engine/instructions".to_owned(),
        ],
        base_targets: Vec::new(),
        base_cached_targets: BTreeSet::new(),
        head_executable_hashes: BTreeMap::from([(
            "goodfetch-engine/instructions".to_owned(),
            engine_sha,
        )]),
        target_directory: root.join("target"),
        reference: None,
        reference_cache: Some(cache_path.clone()),
        fingerprint: Some(fp.clone()),
    };
    let mut prepared = empty_prepared_run(Some(head_sha));
    plan_head_jobs(
        OsStr::new("cargo"),
        root,
        &plan,
        &cache_path,
        &fp,
        PoolPolicy::new(1, false),
        false,
        &root.join("target/gungraun"),
        &root.join("target/parts"),
        &mut prepared,
    );
    assert_eq!(
        prepared
            .exe_reused_head
            .get("goodfetch-engine/instructions"),
        Some(&engine_chunk)
    );
    assert!(
        !prepared
            .exe_reused_head
            .contains_key("goodfetch-collie/startup")
    );

    let newly = BTreeMap::from([("goodfetch-collie/startup".to_owned(), startup_chunk.clone())]);
    persist_cache_entries(
        &cache_path,
        &fp,
        &plan,
        &prepared,
        false,
        false,
        BTreeMap::new(),
        newly,
        BTreeMap::new(),
        None,
        None,
    )
    .expect("persist cache entries");

    let lookup_head = |target: &str| {
        reference_cache::lookup_commit_target(
            &cache_path,
            head_sha,
            target,
            TreePosition::Head,
            &fp,
        )
    };
    assert_eq!(lookup_head("goodfetch-collie/startup"), Some(startup_chunk));
    assert_eq!(
        lookup_head("goodfetch-engine/instructions"),
        Some(engine_chunk)
    );
    assert_eq!(
        reference_cache::lookup_head_executable(
            &cache_path,
            "goodfetch-collie/startup",
            &"f".repeat(64),
            &fp
        ),
        None
    );
}

#[derive(Debug, Eq, PartialEq)]
enum EnvEntry {
    Unchanged,
    Removed,
    Set(String),
}

fn command_env_entry(cmd: &Command, key: &str) -> EnvEntry {
    match cmd.get_envs().find(|(k, _)| *k == OsStr::new(key)) {
        None => EnvEntry::Unchanged,
        Some((_, None)) => EnvEntry::Removed,
        Some((_, Some(val))) => EnvEntry::Set(val.to_string_lossy().into_owned()),
    }
}

fn assert_isolated_startup_env(
    cmd: &Command,
    set_key: &str,
    removed_key: &str,
    expected_suffix: &str,
) {
    let EnvEntry::Set(val) = command_env_entry(cmd, set_key) else {
        panic!("expected {set_key} to be set on command");
    };
    let path = PathBuf::from(&val);
    assert!(
        path.is_absolute(),
        "isolated binary path must be absolute, got {val}"
    );
    assert!(
        path.ends_with(expected_suffix),
        "unexpected isolated path `{val}` (expected suffix `{expected_suffix}`)"
    );
    assert_eq!(
        command_env_entry(cmd, removed_key),
        EnvEntry::Removed,
        "other startup env {removed_key} must stay removed"
    );
}

#[test]
fn cargo_command_clears_stale_startup_binary_env_vars() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let cmd = cargo_command(
        OsStr::new("cargo"),
        temp.path(),
        &temp.path().join("target"),
    );
    assert_eq!(
        command_env_entry(&cmd, STARTUP_COLLIE_BIN_ENV),
        EnvEntry::Removed,
        "cargo_command must remove stale {STARTUP_COLLIE_BIN_ENV}"
    );
    assert_eq!(
        command_env_entry(&cmd, STARTUP_FOXHOUND_BIN_ENV),
        EnvEntry::Removed,
        "cargo_command must remove stale {STARTUP_FOXHOUND_BIN_ENV}"
    );
}

#[test]
fn cargo_command_sets_git_optional_locks_zero() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let cmd = cargo_command(
        OsStr::new("cargo"),
        temp.path(),
        &temp.path().join("target"),
    );
    assert_eq!(
        command_env_entry(&cmd, "GIT_OPTIONAL_LOCKS"),
        EnvEntry::Set("0".to_owned()),
        "cargo_command must set GIT_OPTIONAL_LOCKS=0 so unpatched base/reference build.rs cannot mutate .git/worktrees/*/index"
    );
}

fn assert_copy_to_isolated_preserves_bytes(spec: StartupBinarySpec, temp_side: &Path) {
    let shared_bin = spec.shared_binary_path(temp_side);
    std::fs::create_dir_all(shared_bin.parent().expect("invariant: release parent"))
        .expect("invariant: create shared release dir");
    let prod_bytes = format!("prod-only-{}", spec.package);
    std::fs::write(&shared_bin, &prod_bytes).expect("invariant: write shared bin");
    spec.copy_to_isolated(temp_side)
        .expect("invariant: copy startup binary into perf-startup-isolated");
    std::fs::write(&shared_bin, "dev-dep-unified-overwrite")
        .expect("invariant: overwrite shared bin");
    let isolated_bin = spec.isolated_binary_path(temp_side);
    assert_eq!(
        std::fs::read_to_string(&isolated_bin).expect("invariant: read isolated bin"),
        prod_bytes,
        "isolated copy under {STARTUP_ISOLATED_TARGET} must survive later bench overwrites"
    );
}

#[test]
fn cargo_startup_binary_builds_emits_separate_isolated_builds_only_for_startup_targets() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("invariant: xtask has workspace parent");
    let side_target = workspace_root.join("target/perf-base");

    let non_startup = vec![
        "goodfetch-engine/instructions".to_owned(),
        "goodfetch-foxhound/heap".to_owned(),
        "goodfetch-foxhound/instructions".to_owned(),
    ];
    assert!(
        cargo_startup_binary_builds(
            OsStr::new("cargo"),
            workspace_root,
            &side_target,
            &non_startup,
        )
        .is_empty(),
        "non-startup targets must not trigger isolated startup binary builds"
    );

    let selected = vec![
        "goodfetch-foxhound/startup".to_owned(),
        "goodfetch-collie/startup".to_owned(),
        "goodfetch-collie/startup".to_owned(),
        "goodfetch-engine/instructions".to_owned(),
    ];
    let builds =
        cargo_startup_binary_builds(OsStr::new("cargo"), workspace_root, &side_target, &selected);
    assert_eq!(
        builds.len(),
        2,
        "must emit one separate build per startup binary"
    );

    let expected = [
        (
            "isolated goodfetch-collie binary",
            vec![
                "build",
                "--locked",
                "--profile",
                "bench",
                "--package",
                "goodfetch-collie",
                "--bin",
                "goodfetch-collie",
                "--features",
                "executable",
            ],
        ),
        (
            "isolated goodfetch-foxhound binary",
            vec![
                "build",
                "--locked",
                "--profile",
                "bench",
                "--package",
                "goodfetch-foxhound",
                "--bin",
                "goodfetch-foxhound",
                "--features",
                "executable",
            ],
        ),
    ];
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let temp_side = temp.path().join("perf-base");
    for ((spec, label, cmd), (exp_label, exp_args)) in builds.iter().zip(expected.iter()) {
        assert_eq!(label, exp_label);
        let args: Vec<String> = cmd
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, *exp_args);
        assert!(
            !args.iter().any(|arg| arg == BENCH_FEATURE_UNIFIER_PACKAGE),
            "isolated startup build must never include {BENCH_FEATURE_UNIFIER_PACKAGE}: {args:?}"
        );
        assert_eq!(
            command_env_entry(cmd, "CARGO_TARGET_DIR"),
            EnvEntry::Set(side_target.to_string_lossy().into_owned()),
            "startup build must reuse the shared side target directory before copying"
        );
        assert_eq!(
            command_env_entry(cmd, STARTUP_COLLIE_BIN_ENV),
            EnvEntry::Removed
        );
        assert_eq!(
            command_env_entry(cmd, STARTUP_FOXHOUND_BIN_ENV),
            EnvEntry::Removed
        );
        assert_copy_to_isolated_preserves_bytes(*spec, &temp_side);
    }
}

#[test]
fn make_bench_job_passes_absolute_isolated_startup_binary_paths() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path();
    let rel_target = relative_from_cwd(&root.join("target/perf-reference"));
    let gungraun_root = root.join("target/perf/gungraun");
    let parts_dir = root.join("target/perf/parts");

    let collie_job = make_bench_job(
        PoolSide::Reference,
        0,
        "goodfetch-collie/startup",
        PoolPolicy::new(4, false),
        &gungraun_root,
        &parts_dir,
        OsStr::new("cargo"),
        root,
        &rel_target,
    );
    assert_isolated_startup_env(
        &collie_job.command,
        STARTUP_COLLIE_BIN_ENV,
        STARTUP_FOXHOUND_BIN_ENV,
        &format!(
            "target/perf-reference/{STARTUP_ISOLATED_TARGET}/release/goodfetch-collie{}",
            std::env::consts::EXE_SUFFIX
        ),
    );

    let foxhound_job = make_bench_job(
        PoolSide::Base,
        1,
        "goodfetch-foxhound/startup",
        PoolPolicy::new(4, false),
        &gungraun_root,
        &parts_dir,
        OsStr::new("cargo"),
        root,
        &root.join("target/perf-base"),
    );
    assert_isolated_startup_env(
        &foxhound_job.command,
        STARTUP_FOXHOUND_BIN_ENV,
        STARTUP_COLLIE_BIN_ENV,
        &format!(
            "target/perf-base/{STARTUP_ISOLATED_TARGET}/release/goodfetch-foxhound{}",
            std::env::consts::EXE_SUFFIX
        ),
    );

    let non_startup_job = make_bench_job(
        PoolSide::Head,
        2,
        "goodfetch-foxhound/heap",
        PoolPolicy::new(4, false),
        &gungraun_root,
        &parts_dir,
        OsStr::new("cargo"),
        root,
        &root.join("target"),
    );
    assert_eq!(
        command_env_entry(&non_startup_job.command, STARTUP_COLLIE_BIN_ENV),
        EnvEntry::Removed
    );
    assert_eq!(
        command_env_entry(&non_startup_job.command, STARTUP_FOXHOUND_BIN_ENV),
        EnvEntry::Removed
    );
}

#[test]
fn admission_command_passes_absolute_isolated_startup_binary_paths() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path();
    let gungraun_root = root.join("target/perf/gungraun");

    let admit_collie = admission_command(
        OsStr::new("cargo"),
        root,
        &root.join("target"),
        "goodfetch-collie/startup",
        "startup::startup::version",
        &gungraun_root.join("run-01-0"),
    );
    assert_isolated_startup_env(
        &admit_collie,
        STARTUP_COLLIE_BIN_ENV,
        STARTUP_FOXHOUND_BIN_ENV,
        &format!(
            "target/{STARTUP_ISOLATED_TARGET}/release/goodfetch-collie{}",
            std::env::consts::EXE_SUFFIX
        ),
    );

    let admit_other = admission_command(
        OsStr::new("cargo"),
        root,
        &root.join("target"),
        "goodfetch-engine/instructions",
        "instructions::engine::dispatch",
        &gungraun_root.join("run-01-1"),
    );
    assert_eq!(
        command_env_entry(&admit_other, STARTUP_COLLIE_BIN_ENV),
        EnvEntry::Removed
    );
    assert_eq!(
        command_env_entry(&admit_other, STARTUP_FOXHOUND_BIN_ENV),
        EnvEntry::Removed
    );
}

#[test]
fn skip_aux_env_parser_accepts_bool_values_and_rejects_invalid_strings() {
    for falsy in [
        None,
        Some(""),
        Some("0"),
        Some("false"),
        Some("no"),
        Some(" 0 "),
    ] {
        assert!(
            !parse_bool_env_value(SKIP_AUX_ENV, falsy).expect("falsy value must parse"),
            "expected false for {falsy:?}"
        );
    }
    for truthy in [Some("1"), Some("true"), Some("yes"), Some(" 1 ")] {
        assert!(
            parse_bool_env_value(SKIP_AUX_ENV, truthy).expect("truthy value must parse"),
            "expected true for {truthy:?}"
        );
    }
    let err = parse_bool_env_value(SKIP_AUX_ENV, Some("maybe"))
        .expect_err("invalid boolean must fail closed");
    assert!(
        err.to_string().contains(SKIP_AUX_ENV),
        "error should name {SKIP_AUX_ENV}: {err}"
    );
}

fn write_size_limit_prepare_manifest(dir: &Path) {
    std::fs::create_dir_all(dir).expect("invariant: create tree dir");
    std::fs::write(dir.join(".size-limit.json"), b"[]").expect("invariant: write .size-limit.json");
    std::fs::write(
        dir.join("package.json"),
        br#"{"name":"goodfetch","scripts":{"size-limit:prepare":"pnpm run build:ts"}}"#,
    )
    .expect("invariant: write package.json");
}

#[test]
fn size_limit_prep_targets_selects_prepared_trees_and_skips_cached_reference() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path().join("root");
    let base = root.join("target/perf-base-tree");
    let ref_dir = reference_tree(&root);
    let target_dir = root.join("target");

    write_size_limit_prepare_manifest(&root);
    write_size_limit_prepare_manifest(&base);
    write_size_limit_prepare_manifest(&ref_dir);

    let uncached_ref = Reference {
        commit: "abc123".to_owned(),
        targets: Vec::new(),
        absent_targets: BTreeSet::new(),
        cached: false,
    };
    let targets = size_limit_prep_targets(&root, &base, Some(&uncached_ref), &target_dir)
        .expect("select prep targets");
    let sides: Vec<&str> = targets.iter().map(|t| t.side).collect();
    assert_eq!(sides, vec!["head", "base", "reference"]);

    let cached_ref = Reference {
        cached: true,
        ..uncached_ref
    };
    let targets = size_limit_prep_targets(&root, &base, Some(&cached_ref), &target_dir)
        .expect("select prep targets with cached reference");
    let sides: Vec<&str> = targets.iter().map(|t| t.side).collect();
    assert_eq!(sides, vec!["head", "base"]);

    // Older tree without `size-limit:prepare` in package.json is skipped cleanly.
    std::fs::write(
        base.join("package.json"),
        br#"{"name":"goodfetch","scripts":{}}"#,
    )
    .expect("invariant: write old package.json");
    assert!(
        !needs_size_limit_prepare(&base).expect("check old package.json"),
        "tree without size-limit:prepare script must be skipped"
    );
    let targets = size_limit_prep_targets(&root, &base, Some(&cached_ref), &target_dir)
        .expect("select prep targets without base prepare script");
    let sides: Vec<&str> = targets.iter().map(|t| t.side).collect();
    assert_eq!(sides, vec!["head"]);
}

fn init_git_size_limit_repo(root: &Path) -> String {
    std::fs::create_dir_all(root).expect("invariant: create repo dir");
    git::text(root, &["init", "-q"]).expect("invariant: git init");
    git::text(root, &["config", "user.email", "test@example.com"]).expect("invariant: git email");
    git::text(root, &["config", "user.name", "Test User"]).expect("invariant: git name");
    std::fs::write(
        root.join(".gitignore"),
        "node_modules/\n/target\ntarget/\n/website/.docusaurus/\ndist/\n",
    )
    .expect("invariant: write .gitignore");
    write_size_limit_prepare_manifest(root);
    git::text(root, &["add", "."]).expect("invariant: git add");
    git::text(root, &["commit", "-q", "-m", "init"]).expect("invariant: git commit");
    git::commit(root, "HEAD").expect("invariant: HEAD sha")
}

fn write_fake_pnpm_script(dir: &Path, log_file: &Path, fail_offline_dir: &Path) -> PathBuf {
    let fake_pnpm = dir.join("fake-pnpm");
    let script = format!(
        r#"#!/bin/sh
set -eu
cwd=$(pwd)
echo "$cwd|$*|xtask=${{GOODFETCH_XTASK_BIN:-}}|target=${{CARGO_TARGET_DIR:-}}" >> "{log}"
if [ "$1" = "install" ]; then
  if [ "$cwd" = "{fail_dir}" ] && [ "${{3:-}}" = "--offline" ]; then
    echo "simulated missing tarball in offline store" >&2
    exit 1
  fi
  mkdir -p "$cwd/node_modules"
  exit 0
fi
if [ "$1" = "run" ] && [ "$2" = "size-limit:prepare" ]; then
  mkdir -p "$cwd/sdks/typescript/collie-client/dist" "$cwd/target/docs-site/budget" "$cwd/website/.docusaurus"
  printf 'export {{}};\n' > "$cwd/sdks/typescript/collie-client/dist/index.js"
  printf '{{}}\n' > "$cwd/target/docs-site/budget/search-index-root.json"
  printf '{{}}\n' > "$cwd/website/.docusaurus/client-manifest.json"
  exit 0
fi
exit 2
"#,
        log = log_file.display(),
        fail_dir = std::fs::canonicalize(fail_offline_dir)
            .expect("invariant: canonicalize fail_offline_dir")
            .display()
    );
    std::fs::write(&fake_pnpm, script).expect("invariant: write fake pnpm");
    std::fs::set_permissions(&fake_pnpm, std::fs::Permissions::from_mode(0o755))
        .expect("invariant: chmod fake pnpm");
    fake_pnpm
}

#[test]
fn prepare_size_limit_trees_runs_offline_install_with_fallback_and_keeps_worktrees_clean() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path().join("repo");
    let commit = init_git_size_limit_repo(&root);

    let base = root.join("target/perf-base-tree");
    let ref_dir = reference_tree(&root);
    move_tree(&root, &base, &commit).expect("invariant: checkout base worktree");
    move_tree(&root, &ref_dir, &commit).expect("invariant: checkout reference worktree");
    // Pre-populate HEAD node_modules so HEAD skips `pnpm install`.
    std::fs::create_dir_all(root.join("node_modules")).expect("invariant: head node_modules");

    let log_file = temp.path().join("pnpm.log");
    let fake_pnpm = write_fake_pnpm_script(temp.path(), &log_file, &ref_dir);
    let uncached_ref = Reference {
        commit: commit.clone(),
        targets: Vec::new(),
        absent_targets: BTreeSet::new(),
        cached: false,
    };
    let head_xtask = PathBuf::from("/fake/head/xtask");
    let target_dir = root.join("target");
    prepare_size_limit_trees_with(
        fake_pnpm.as_os_str(),
        &root,
        &base,
        Some(&uncached_ref),
        &target_dir,
        Some(&head_xtask),
    )
    .expect("prepare_size_limit_trees_with must succeed");

    let log = std::fs::read_to_string(&log_file).expect("read pnpm invocation log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 6, "unexpected pnpm call sequence:\n{log}");

    let root_c = std::fs::canonicalize(&root).expect("canon root");
    let base_c = std::fs::canonicalize(&base).expect("canon base");
    let ref_c = std::fs::canonicalize(&ref_dir).expect("canon ref");
    let base_target = std::path::absolute(target_dir.join("perf-base")).expect("abs base target");
    let ref_target =
        std::path::absolute(target_dir.join("perf-reference")).expect("abs ref target");

    assert!(
        lines[0].starts_with(&format!(
            "{}|run size-limit:prepare|xtask=/fake/head/xtask|",
            root_c.display()
        )),
        "unexpected head call: {}",
        lines[0]
    );
    assert!(
        lines[1].starts_with(&format!(
            "{}|install --frozen-lockfile --offline|",
            base_c.display()
        )),
        "unexpected base install call: {}",
        lines[1]
    );
    assert_eq!(
        lines[2],
        format!(
            "{}|run size-limit:prepare|xtask=|target={}",
            base_c.display(),
            base_target.display()
        )
    );
    assert!(
        lines[3].starts_with(&format!(
            "{}|install --frozen-lockfile --offline|",
            ref_c.display()
        )),
        "unexpected ref offline install call: {}",
        lines[3]
    );
    assert!(
        lines[4].starts_with(&format!(
            "{}|install --frozen-lockfile --prefer-offline|",
            ref_c.display()
        )),
        "unexpected ref fallback install call: {}",
        lines[4]
    );
    assert_eq!(
        lines[5],
        format!(
            "{}|run size-limit:prepare|xtask=|target={}",
            ref_c.display(),
            ref_target.display()
        )
    );

    assert!(is_clean_tree_at(&root, &commit), "HEAD must stay clean");
    assert!(is_clean_tree_at(&base, &commit), "base must stay clean");
    assert!(
        is_clean_tree_at(&ref_dir, &commit),
        "reference must stay clean"
    );
    remove_reference_tree(&root).expect("cleanup reference worktree");
}

#[test]
fn reference_cache_missing_aux_detects_skip_aux_poisoned_entries() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let root = temp.path();

    let empty_aux_entry = CacheEntry {
        commit: "abc123".to_owned(),
        tree_position: TreePosition::Reference,
        fingerprint: HostFingerprint::default(),
        gungraun_by_target: BTreeMap::new(),
        absent_targets: BTreeSet::new(),
        size_json: None,
        protocol_json: None,
    };
    assert!(
        !reference_cache_missing_aux(root, &empty_aux_entry, false),
        "tree without size-limit or protocol snapshots must not require cached aux"
    );

    std::fs::write(root.join(".size-limit.json"), b"[]")
        .expect("invariant: write .size-limit.json");
    assert!(
        !reference_cache_missing_aux(root, &empty_aux_entry, true),
        "GOODFETCH_PERF_SKIP_AUX=1 must accept cached reference entries without aux reports"
    );
    assert!(
        reference_cache_missing_aux(root, &empty_aux_entry, false),
        "aux-enabled runs must reject cached reference entries missing size_json"
    );

    let populated_size_entry = CacheEntry {
        size_json: Some("[]".to_owned()),
        ..empty_aux_entry
    };
    assert!(
        !reference_cache_missing_aux(root, &populated_size_entry, false),
        "populated size_json satisfies aux check when protocol snapshots are absent"
    );
}

#[test]
fn select_base_targets_splits_crates_without_losing_removed_target_detection() {
    let base_catalog: BTreeSet<String> = [
        "goodfetch-collie/startup",
        "goodfetch-foxhound/heap",
        "goodfetch-foxhound/instructions",
        "goodfetch-foxhound/removed_bench",
        "goodfetch-foxhound/startup",
        "goodfetch-frontier/heap",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let all_head: Vec<String> = [
        "goodfetch-collie/startup",
        "goodfetch-foxhound/heap",
        "goodfetch-foxhound/instructions",
        "goodfetch-foxhound/startup",
        "goodfetch-frontier/heap",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    // Without `--all-head-targets`, every base target of any selected crate is included.
    let legacy = select_base_targets(
        base_catalog.clone(),
        &["goodfetch-foxhound/startup".to_owned()],
        None,
    )
    .expect("legacy selection must succeed");
    assert_eq!(
        legacy,
        vec![
            "goodfetch-foxhound/heap",
            "goodfetch-foxhound/instructions",
            "goodfetch-foxhound/removed_bench",
            "goodfetch-foxhound/startup",
        ]
    );

    // Shard 1 owns `goodfetch-foxhound/heap` (lexicographically first in `all_head`),
    // so it also picks up `removed_bench` while excluding `instructions` and `startup`.
    let shard1 = select_base_targets(
        base_catalog.clone(),
        &["goodfetch-foxhound/heap".to_owned()],
        Some(&all_head),
    )
    .expect("shard 1 selection must succeed");
    assert_eq!(
        shard1,
        vec![
            "goodfetch-foxhound/heap",
            "goodfetch-foxhound/removed_bench",
        ]
    );

    // Shard 3 owns only `goodfetch-foxhound/startup`, so it builds only `startup` on base
    // (no duplicate `heap`/`instructions` and no duplicate `removed_bench`).
    let shard3 = select_base_targets(
        base_catalog.clone(),
        &["goodfetch-foxhound/startup".to_owned()],
        Some(&all_head),
    )
    .expect("shard 3 selection must succeed");
    assert_eq!(shard3, vec!["goodfetch-foxhound/startup"]);

    // Shard 4 owns only `goodfetch-foxhound/instructions`, so it builds only `instructions`
    // on base (no duplicate `heap`/`startup` and no duplicate `removed_bench`).
    let shard4 = select_base_targets(
        base_catalog.clone(),
        &["goodfetch-foxhound/instructions".to_owned()],
        Some(&all_head),
    )
    .expect("shard 4 selection must succeed");
    assert_eq!(shard4, vec!["goodfetch-foxhound/instructions"]);

    // Empty shard targets always produce empty base targets.
    let empty =
        select_base_targets(base_catalog.clone(), &[], Some(&all_head)).expect("empty shard");
    assert_eq!(empty, Vec::<String>::new());

    // Fail closed if a shard target is missing from `--all-head-targets`.
    let err = select_base_targets(
        base_catalog,
        &["goodfetch-foxhound/unlisted".to_owned()],
        Some(&all_head),
    )
    .expect_err("target absent from --all-head-targets must fail closed");
    assert!(
        format!("{err:#}").contains("goodfetch-foxhound/unlisted"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn low_memory_pool_policy_gates_on_available_ram_and_explicit_perf_jobs() {
    assert!(should_serialize_heavy_perf_jobs(false, Some(0)));
    assert!(should_serialize_heavy_perf_jobs(false, Some(15)));
    assert!(should_serialize_heavy_perf_jobs(false, Some(24)));
    assert!(!should_serialize_heavy_perf_jobs(false, Some(25)));
    assert!(!should_serialize_heavy_perf_jobs(false, Some(114)));
    assert!(!should_serialize_heavy_perf_jobs(false, None));
    assert!(!should_serialize_heavy_perf_jobs(true, Some(15)));
    assert!(!should_serialize_heavy_perf_jobs(true, Some(24)));

    assert_eq!(
        target_parallelism("goodfetch-frontier/heap", 16, false),
        TargetParallelism {
            pool_tokens: 8,
            gungraun_parallel: 8,
        }
    );
    assert_eq!(
        target_parallelism("goodfetch-foxhound/heap", 16, false),
        TargetParallelism {
            pool_tokens: 1,
            gungraun_parallel: 1,
        }
    );

    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let low_mem_job = make_bench_job(
        PoolSide::Head,
        0,
        "goodfetch-foxhound/heap",
        PoolPolicy::new(4, true),
        &temp.path().join("gungraun"),
        &temp.path().join("parts"),
        OsStr::new("cargo"),
        temp.path(),
        &temp.path().join("target"),
    );
    assert_eq!(low_mem_job.tokens, 4);
    assert_eq!(
        command_env_entry(&low_mem_job.command, "GUNGRAUN_PARALLEL"),
        EnvEntry::Set("1".to_owned()),
        "low-memory heavy job must set GUNGRAUN_PARALLEL=1 even when reserving all 4 pool tokens"
    );
    assert_eq!(
        low_mem_job.gungraun_home,
        Some(temp.path().join("gungraun/head-0"))
    );
}

#[rstest::rstest]
#[case::foxhound_heap("goodfetch-foxhound/heap", true, 4)]
#[case::foxhound_instructions("goodfetch-foxhound/instructions", true, 4)]
#[case::foxhound_startup("goodfetch-foxhound/startup", true, 4)]
#[case::frontier_heap("goodfetch-frontier/heap", true, 4)]
#[case::engine_heap("goodfetch-engine/heap", true, 4)]
#[case::custom_heap("goodfetch-engine/custom_heap", true, 4)]
#[case::engine_instructions("goodfetch-engine/instructions", false, 1)]
#[case::frontier_instructions("goodfetch-frontier/instructions", false, 1)]
#[case::collie_startup("goodfetch-collie/startup", false, 1)]
fn low_memory_target_parallelism_serializes_heavy_targets_and_keeps_light_targets_concurrent(
    #[case] target: &str,
    #[case] expected_heavy: bool,
    #[case] expected_pool_tokens: usize,
) {
    assert_eq!(
        is_heavy_memory_target(target),
        expected_heavy,
        "unexpected heavy classification for {target}"
    );
    assert_eq!(
        target_parallelism(target, 4, true),
        TargetParallelism {
            pool_tokens: expected_pool_tokens,
            gungraun_parallel: 1,
        },
        "unexpected low-memory parallelism for {target}"
    );
}

#[test]
fn run_pool_serializes_heavy_low_memory_jobs_and_deletes_gungraun_home_after_each_job() {
    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let active_dir = temp.path().join("active");
    let homes_root = temp.path().join("gungraun");
    std::fs::create_dir_all(&active_dir).expect("invariant: create active dir");
    std::fs::create_dir_all(&homes_root).expect("invariant: create gungraun root");

    let policy = PoolPolicy::new(4, true);
    let make_job = |index: usize, side: PoolSide, target: &str| {
        let parallelism = policy.target_parallelism(target);
        let home = homes_root.join(format!("{}-{index}", side.label()));
        let mut cmd = Command::new("sh");
        cmd.env("GUNGRAUN_HOME", &home)
            .env(
                "GUNGRAUN_PARALLEL",
                parallelism.gungraun_parallel.to_string(),
            )
            .args([
                "-c",
                r#"set -e
active_dir="$1"
id="$2"
home="$3"
target="$4"
if [ "$GUNGRAUN_PARALLEL" != "1" ]; then
  echo "expected GUNGRAUN_PARALLEL=1 got $GUNGRAUN_PARALLEL" >&2
  exit 1
fi
mkdir -p "$home/dhat"
printf 'dump-%s\n' "$id" > "$home/dhat/output.out"
touch "$active_dir/$id"
active=$(ls "$active_dir" | wc -l)
if [ "$active" -gt 1 ]; then
  echo "heavy job overlapped with sibling (active=$active)" >&2
  exit 1
fi
sleep 0.04
rm -f "$active_dir/$id"
printf '{"target":"%s","id":%s}\n' "$target" "$id""#,
                "sh",
            ])
            .arg(&active_dir)
            .arg(index.to_string())
            .arg(&home)
            .arg(target);
        PoolJob {
            side,
            target: target.to_owned(),
            priority: target_priority(target),
            tokens: parallelism.pool_tokens,
            part: temp.path().join(format!("{index}.jsonl")),
            gungraun_home: Some(home),
            what: format!("serialized heavy job {index}"),
            command: cmd,
        }
    };

    let job0_home = homes_root.join("base-0");
    let job1_home = homes_root.join("head-1");
    let job2_home = homes_root.join("head-2");
    // Job 2 (priority 2) runs after priority-1 jobs 0 and 1, verifying mid-run
    // reclamation: job0_home and job1_home must already be deleted before job 2
    // completes. Job 3 verifies missing gungraun_home directories are tolerated.
    let mut reclaim_check_job = make_job(2, PoolSide::Head, "goodfetch-foxhound/instructions");
    let mut check_reclaimed_cmd = Command::new("sh");
    check_reclaimed_cmd
        .env("GUNGRAUN_HOME", &job2_home)
        .env("GUNGRAUN_PARALLEL", "1")
        .args([
            "-c",
            r#"set -e
if [ -e "$1" ] || [ -e "$2" ]; then
  echo "earlier gungraun_home was not deleted mid-run" >&2
  exit 1
fi
mkdir -p "$3/callgrind"
printf 'dump-2\n' > "$3/callgrind/output.out"
printf '{"target":"goodfetch-foxhound/instructions","id":2}\n'"#,
            "sh",
        ])
        .arg(&job0_home)
        .arg(&job1_home)
        .arg(&job2_home);
    reclaim_check_job.command = check_reclaimed_cmd;

    let mut missing_home_cmd = Command::new("sh");
    missing_home_cmd.args(["-c", "printf '{\"target\":\"missing-home\"}\\n'"]);
    let missing_home_job = PoolJob {
        side: PoolSide::Reference,
        target: "goodfetch-engine/instructions".to_owned(),
        priority: 2,
        tokens: 1,
        part: temp.path().join("3.jsonl"),
        gungraun_home: Some(homes_root.join("never-created")),
        what: "missing gungraun_home job".to_owned(),
        command: missing_home_cmd,
    };

    let jobs = vec![
        make_job(0, PoolSide::Base, "goodfetch-foxhound/heap"),
        make_job(1, PoolSide::Head, "goodfetch-foxhound/heap"),
        reclaim_check_job,
        missing_home_job,
    ];

    let completed = run_pool(jobs, policy.budget, false, None)
        .expect("low-memory pool must serialize heavy jobs and delete gungraun_home");
    assert_eq!(completed.len(), 4);
    assert!(
        !job0_home.exists() && !job1_home.exists() && !job2_home.exists(),
        "every job's gungraun_home must be deleted immediately after reading its part"
    );
}

#[test]
fn cleanliness_checks_do_not_mutate_git_index_mtime() {
    use std::time::{Duration, UNIX_EPOCH};

    let temp = tempfile::tempdir().expect("invariant: tempdir");
    let repo = temp.path();
    git::text(repo, &["init", "--quiet"]).expect("git init");
    git::text(repo, &["config", "user.name", "Test"]).expect("set user.name");
    git::text(repo, &["config", "user.email", "test@example.com"]).expect("set user.email");
    git::text(repo, &["config", "commit.gpgsign", "false"]).expect("disable gpgsign");

    let tracked = repo.join("tracked.txt");
    std::fs::write(&tracked, "initial\n").expect("write tracked file");
    git::text(repo, &["add", "tracked.txt"]).expect("git add");
    git::text(repo, &["commit", "--quiet", "-m", "initial"]).expect("git commit");
    let head = git::commit(repo, "HEAD").expect("resolve HEAD");
    let index_path = repo.join(
        git::text(repo, &["rev-parse", "--git-path", "index"])
            .expect("resolve index path")
            .trim(),
    );

    // Skew the tracked file mtime with unchanged contents and pin `.git/index`
    // mtime so a plain `git status --porcelain` would refresh `.git/index`.
    let pinned_index_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let skewed_file_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_120);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&tracked)
        .expect("open tracked file")
        .set_modified(skewed_file_mtime)
        .expect("set tracked mtime");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&index_path)
        .expect("open git index")
        .set_modified(pinned_index_mtime)
        .expect("set git index mtime");

    assert_eq!(
        super::clean_head_commit(repo).as_deref(),
        Some(head.as_str())
    );
    assert!(is_clean_tree_at(repo, &head));
    let mtime_after = std::fs::metadata(&index_path)
        .expect("stat git index")
        .modified()
        .expect("read git index mtime");
    assert_eq!(
        mtime_after, pinned_index_mtime,
        "clean_head_commit and is_clean_tree_at must not rewrite .git/index"
    );

    // Dirtying the tracked file must still be detected accurately.
    std::fs::write(&tracked, "modified\n").expect("modify tracked file");
    assert_eq!(super::clean_head_commit(repo), None);
    assert!(!is_clean_tree_at(repo, &head));
}
