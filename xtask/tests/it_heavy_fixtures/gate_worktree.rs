//! The lock of a gate's worktree (`ci/gate-worktree.sh`, ADR 0135), which
//! `just merge`'s gate, the backstop, the test-health runs and the nightly
//! fuzzing take before they build there: it has one owner at a time, and a
//! lock whose owner died is taken without a manual step (#2334). Each test
//! sources the real script in a `bash` of its own. The local gate is
//! repository tooling, so the module declares no Feature.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Stdio;

use rstest::rstest;

use crate::common::helpers::repository;
use crate::common::workspace::{Started, Workspace};
use crate::merge_pr::{NO_PROCESS, gate_lock, until};

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/gate-worktree.sh")
}

/// Run `n` of the runs that take the gate's lock the moment the workspace's
/// `go` exists, which each watches without a pause, so they start within
/// microseconds of each other; `ready-<n>` appears once it watches. It
/// appends `held` to `outcomes` and lives on while it holds the lock, or
/// `ended <status>` when it ends without it, its error output in `said-<n>`.
fn taker(workspace: &Workspace, n: usize) -> Started {
    let file = |name: &str| workspace.path().join(name).display().to_string();
    let run = format!(
        "source '{script}'\n\
         trap 'echo \"ended $?\" >>\"{outcomes}\"' EXIT\n\
         : >'{ready}'\n\
         until [ -e '{go}' ]; do :; done\n\
         gate_worktree_lock\n\
         trap - EXIT\n\
         echo held >>\"{outcomes}\"\n\
         exec sleep 600\n",
        script = script().display(),
        outcomes = file("outcomes"),
        ready = file(&format!("ready-{n}")),
        go = file("go"),
    );
    Started::spawn(
        workspace
            .command("bash")
            .args(["-c", &run])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(file(&format!("said-{n}"))).unwrap()),
    )
}

/// Two gates that take the lock at the same moment never both hold it: a
/// lock folder made with `mkdir`, before its owner was recorded, showed the
/// second run no owner, which it removed as stale before both went on. One
/// holds it; the other is refused with the holder's process.
#[test]
fn two_gates_that_take_the_lock_at_once_never_both_hold_it() {
    let workspace = repository();
    let _first = taker(&workspace, 1);
    let _second = taker(&workspace, 2);
    until("both runs watching", || {
        (1..=2).all(|n| workspace.path().join(format!("ready-{n}")).exists())
    });

    std::fs::write(workspace.path().join("go"), "").unwrap();
    let outcomes = workspace.path().join("outcomes");
    until("both runs' outcomes", || {
        std::fs::read_to_string(&outcomes).is_ok_and(|text| text.lines().count() == 2)
    });

    let mut ended: Vec<String> = std::fs::read_to_string(&outcomes)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    ended.sort();
    assert_eq!(ended, ["ended 1", "held"]);
    let holder = std::fs::read_to_string(gate_lock(&workspace).join("pid")).unwrap();
    let refusal = (1..=2)
        .map(|n| std::fs::read_to_string(workspace.path().join(format!("said-{n}"))).unwrap())
        .collect::<String>();
    assert!(
        refusal.contains(&format!("another gate (process {})", holder.trim())),
        "{refusal}"
    );
}

/// A lock whose owner died is the next run's to take: one that names a
/// process that no longer runs, and one left with no owner at all, as a run
/// killed while it removed a dead owner's lock leaves it.
#[rstest]
#[case::its_owner_ended(Some(NO_PROCESS))]
#[case::it_names_no_owner(None)]
fn a_lock_whose_owner_died_is_taken_without_a_manual_step(#[case] owner: Option<&str>) {
    let workspace = repository();
    std::fs::create_dir_all(gate_lock(&workspace)).unwrap();
    if let Some(owner) = owner {
        std::fs::write(gate_lock(&workspace).join("pid"), owner).unwrap();
    }
    let run = format!(
        "source '{}'; gate_worktree_lock; echo $$",
        script().display()
    );

    let output = workspace
        .command("bash")
        .args(["-c", &run])
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(gate_lock(&workspace).join("pid")).unwrap(),
        String::from_utf8(output.stdout).unwrap()
    );
}

/// Consecutive `gate_worktree_checkout` calls preserve root and competitor
/// Python virtual environments (`.venv/`) and Node package directories
/// (`node_modules/`), while still clearing Vite pre-bundled `deps/` caches and
/// removing unrelated untracked files (ADR 0135's note of 2026-12-01, P5).
#[test]
fn checkout_preserves_competitor_environments_while_cleaning_unrelated_untracked_files() {
    let workspace = repository();
    workspace.write(".gitignore", b"target/\n.venv/\nnode_modules/\n");
    workspace.write("tracked.txt", b"first\n");
    workspace.git(&["add", ".gitignore", "tracked.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "First commit"]);
    let first = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    workspace.write("tracked.txt", b"second\n");
    workspace.git(&["add", "tracked.txt"]);
    workspace.git(&["commit", "--quiet", "-m", "Second commit"]);
    let second = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let checkout = |commit: &str| {
        let run = format!(
            "source '{}'; gate_worktree_checkout '{commit}'",
            script().display()
        );
        let output = workspace
            .command("bash")
            .args(["-c", &run])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    };

    checkout(&first);
    let worktree = workspace.path().join(".claude/worktrees/merge-gate");
    let write_in_worktree = |rel: &str| {
        let path = worktree.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"marker\n").unwrap();
    };
    let preserved = [
        ".venv/root-marker",
        "node_modules/root-marker",
        "goodfetch-bench/competitors/crawlee-py/.venv/py-marker",
        "goodfetch-bench/competitors/scrapy/.venv/scrapy-marker",
        "goodfetch-bench/competitors/crawlee-js/node_modules/js-marker",
    ];
    for rel in preserved {
        write_in_worktree(rel);
    }
    let removed = [
        "goodfetch-bench/competitors/crawlee-js/node_modules/.vite/deps/_metadata.json",
        "unrelated-untracked.txt",
        "goodfetch-bench/competitors/scrapy/unrelated.tmp",
    ];
    for rel in removed {
        write_in_worktree(rel);
    }

    checkout(&second);

    for rel in preserved {
        assert!(
            worktree.join(rel).exists(),
            "expected preserved environment file to survive checkout cleanup: {rel}"
        );
    }
    for rel in removed {
        assert!(
            !worktree.join(rel).exists(),
            "expected untracked or Vite metadata file to be removed by checkout cleanup: {rel}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(worktree.join("tracked.txt")).unwrap(),
        "second\n"
    );
}

#[test]
fn preserved_target_dirs_registry_includes_cross_and_formal_targets_and_excludes_counts() {
    let registry_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../ci/preserved-target-dirs.txt");
    let content = std::fs::read_to_string(&registry_path)
        .unwrap_or_else(|e| panic!("missing {}: {e}", registry_path.display()));
    let entries: Vec<&str> = content
        .lines()
        .map(|line| line.split('#').next().unwrap_or("").trim())
        .filter(|line| !line.is_empty())
        .collect();
    for expected in [
        "CACHEDIR.TAG",
        "debug",
        "release",
        "ci-test",
        "msrv",
        "perf-reference-cache.json",
        "perf-reference-cache.json.lock",
        "competitors",
        "musl-check",
        "windows-check",
        "aarch64-apple-darwin",
        "miri",
        "loom",
        "docs-samples",
    ] {
        assert!(
            entries.contains(&expected),
            "registry missing {expected}: {entries:?}"
        );
    }
    for excluded in [
        "counts",
        "junit",
        "tlc",
        "docs-samples-counts",
        "x86_64-unknown-linux-musl",
    ] {
        assert!(
            !entries.contains(&excluded),
            "registry must exclude {excluded}: {entries:?}"
        );
    }
}

fn file_inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).unwrap().ino()
}

#[test]
fn gate_worktree_checkout_preserves_cross_targets_and_deletes_ephemeral_outputs() {
    let workspace = repository();
    workspace.write(".gitignore", b"/target/\n");
    workspace.git(&["add", ".gitignore"]);
    workspace.git(&["commit", "--quiet", "-m", "ignore target"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let first_checkout = format!(
        "source '{}'; gate_worktree_checkout '{}'; echo \"$worktree\"",
        script().display(),
        head
    );
    let out = workspace
        .command("bash")
        .args(["-c", &first_checkout])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "first checkout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let wt = PathBuf::from(String::from_utf8(out.stdout).unwrap().trim());

    let preserved = [
        "target/debug/sentinel",
        "target/competitors/spider-system/release/spider",
        "target/perf-reference-cache.json.lock",
        "target/musl-check/sentinel",
        "target/windows-check/sentinel",
        "target/aarch64-apple-darwin/sentinel",
        "target/miri/sentinel",
        "target/loom/sentinel",
        "target/docs-samples/manifest.json",
    ];
    let ephemeral = [
        "target/junit/report.xml",
        "target/counts/sentinel",
        "target/tlc/state.txt",
        "target/skipped.txt",
        "target/docs-samples-counts/trycmd-collie.json",
        "target/x86_64-unknown-linux-musl/sentinel",
        "target/unlisted-sibling/sentinel",
    ];
    for rel in preserved.iter().chain(&ephemeral) {
        let path = wt.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"marker").unwrap();
    }
    let lock_path = wt.join("target/perf-reference-cache.json.lock");
    let lock_inode_before = file_inode(&lock_path);

    let second_checkout = format!(
        "source '{}'; gate_worktree_checkout '{}'",
        script().display(),
        head
    );
    let out = workspace
        .command("bash")
        .args(["-c", &second_checkout])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "second checkout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    for rel in preserved {
        assert!(wt.join(rel).exists(), "expected {rel} to survive checkout");
    }
    assert_eq!(
        file_inode(&lock_path),
        lock_inode_before,
        "perf-reference-cache.json.lock must retain a stable inode across checkouts"
    );
    for rel in ephemeral {
        assert!(
            !wt.join(rel).exists(),
            "expected ephemeral {rel} to be deleted on checkout"
        );
    }
}

/// Runs `cargo` in `dir` targeting `dir/target` cleanly (no inherited `CARGO_TARGET_DIR`,
/// offline, `CARGO_INCREMENTAL=0` as in `ci/gate-build-env.sh`), returning combined stderr.
fn run_fixture_cargo(dir: &Path, args: &[&str]) -> std::process::Output {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    goodfetch_test_support::child_cargo::command(cargo)
        .args(args)
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .env("CARGO_NET_OFFLINE", "true")
        .env("CARGO_INCREMENTAL", "0")
        .env("RUSTC_WRAPPER", "")
        .output()
        .unwrap()
}

/// Creates a two-crate workspace (`core_lib` + `leaf_app`) with three commits:
/// `(pr_a_v1, pr_b_modifies_core, pr_a_v2_modifies_leaf_only)`.
fn init_two_crate_pr_fixture() -> (crate::common::workspace::Workspace, String, String, String) {
    let workspace = repository();
    // Match the real repo's `.gitignore` (`/target` without trailing slash) and
    // ignore generated `Cargo.lock` so `cargo test --no-run` leaves the worktree clean.
    workspace.write(".gitignore", b"/target\n/Cargo.lock\n");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"core_lib\", \"leaf_app\"]\nresolver = \"2\"\n",
    );
    workspace.write(
        "core_lib/Cargo.toml",
        b"[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    workspace.write(
        "core_lib/src/lib.rs",
        b"pub fn answer() -> u32 { 41 }\n#[test]\nfn core_ok() { assert_eq!(answer(), 41); }\n",
    );
    workspace.write(
        "leaf_app/Cargo.toml",
        b"[package]\nname = \"leaf_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ncore_lib = { path = \"../core_lib\" }\n",
    );
    workspace.write(
        "leaf_app/src/main.rs",
        b"fn main() { println!(\"{}\", core_lib::answer()); }\n#[test]\nfn leaf_v1() { assert_eq!(core_lib::answer() + 1, 42); }\n",
    );
    workspace.git(&["add", "."]);
    workspace.git(&["commit", "--quiet", "-m", "PR A v1"]);
    let pr_a_v1 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // PR B branch from PR A v1 modifying `core_lib/src/lib.rs`.
    workspace.git(&["checkout", "--quiet", "-b", "pr-b"]);
    workspace.write(
        "core_lib/src/lib.rs",
        b"pub fn answer() -> u32 { 99 }\n#[test]\nfn core_ok() { assert_eq!(answer(), 99); }\n",
    );
    workspace.git(&["add", "core_lib/src/lib.rs"]);
    workspace.git(&["commit", "--quiet", "-m", "PR B modifies core_lib"]);
    let pr_b = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // PR A v2 branch from PR A v1 modifying ONLY `leaf_app/src/main.rs` (`core_lib` untouched).
    workspace.git(&["checkout", "--quiet", "-b", "pr-a-v2", &pr_a_v1]);
    workspace.write(
        "leaf_app/src/main.rs",
        b"fn main() { println!(\"{}\", core_lib::answer() + 2); }\n#[test]\nfn leaf_v2() { assert_eq!(core_lib::answer() + 2, 43); }\n",
    );
    workspace.git(&["add", "leaf_app/src/main.rs"]);
    workspace.git(&["commit", "--quiet", "-m", "PR A v2 modifies leaf_app only"]);
    let pr_a_v2 = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    (workspace, pr_a_v1, pr_b, pr_a_v2)
}

/// Checks out `commit` into `workspace`'s merge-gate worktree under target-pool `slot`.
fn checkout_target_pool_slot(
    workspace: &crate::common::workspace::Workspace,
    pool_dir: &Path,
    commit: &str,
    slot: &str,
) -> String {
    let run = format!(
        "source '{}'; gate_worktree_checkout '{}' '{}'; printf 'outcome=%s|restored=%s\\n' \"${{gate_target_pool_outcome:-}}\" \"${{gate_target_pool_mtimes_restored:-}}\"",
        script().display(),
        commit,
        slot
    );
    let out = workspace
        .command("bash")
        .args(["-c", &run])
        .env("GOODFETCH_XTASK_BIN", env!("CARGO_BIN_EXE_xtask"))
        .env("GOODFETCH_GATE_TARGET_CACHE_DIR", pool_dir)
        .env("GOODFETCH_GATE_TARGET_SLOTS", "2")
        .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
        .env("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "checkout {slot} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// End-to-end TC1 fixture test (`#4365`): interleaved PR A -> PR B -> PR A checkouts
/// through `ci/gate-worktree.sh` + `xtask gate target-pool` keep PR A's unchanged
/// `core_lib` crate Cargo `Fresh` (zero recompilation, exact parked mtime restored)
/// while recompiling only PR A's modified `leaf_app` crate.
#[test]
fn interleaved_pr_target_pool_keeps_unchanged_crate_fresh_and_recompiles_changed_crate() {
    let (workspace, pr_a_v1, pr_b, pr_a_v2) = init_two_crate_pr_fixture();
    let pool_dir = workspace
        .path()
        .join(".claude/worktrees/merge-gate-targets");
    let wt = workspace.path().join(".claude/worktrees/merge-gate");

    // 1. Check out PR A v1 in slot `pr-1` and build tests.
    let out_a1 = checkout_target_pool_slot(&workspace, &pool_dir, &pr_a_v1, "pr-1");
    assert!(out_a1.contains("outcome=miss"), "{out_a1}");
    let build_a1 = run_fixture_cargo(&wt, &["test", "--no-run", "--workspace"]);
    assert!(
        build_a1.status.success(),
        "{}",
        String::from_utf8_lossy(&build_a1.stderr)
    );
    let core_mtime_a1 = std::fs::symlink_metadata(wt.join("core_lib/src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();

    // Ensure filesystem timestamp advances before PR B checkout overwrites `core_lib/src/lib.rs`.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    // 2. Interleave PR B in slot `pr-2` modifying `core_lib` and build PR B.
    let out_b = checkout_target_pool_slot(&workspace, &pool_dir, &pr_b, "pr-2");
    assert!(out_b.contains("outcome=miss"), "{out_b}");
    let build_b = run_fixture_cargo(&wt, &["test", "--no-run", "--workspace"]);
    assert!(
        build_b.status.success(),
        "{}",
        String::from_utf8_lossy(&build_b.stderr)
    );

    std::thread::sleep(std::time::Duration::from_millis(1100));

    // 3. Switch back to PR A v2 in slot `pr-1`: `core_lib` blob matches PR A v1, `leaf_app` changed.
    let out_a2 = checkout_target_pool_slot(&workspace, &pool_dir, &pr_a_v2, "pr-1");
    assert!(out_a2.contains("outcome=hit"), "{out_a2}");
    let core_mtime_a2 = std::fs::symlink_metadata(wt.join("core_lib/src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        core_mtime_a2, core_mtime_a1,
        "core_lib/src/lib.rs mtime must be restored to PR A v1's parked timestamp"
    );

    let build_a2 = run_fixture_cargo(&wt, &["test", "--no-run", "--workspace", "-v"]);
    assert!(
        build_a2.status.success(),
        "{}",
        String::from_utf8_lossy(&build_a2.stderr)
    );
    let build_a2_stderr = String::from_utf8_lossy(&build_a2.stderr);
    assert!(
        build_a2_stderr.contains("Fresh core_lib"),
        "expected unchanged core_lib to stay Fresh:\n{build_a2_stderr}"
    );
    assert!(
        !build_a2_stderr.contains("Compiling core_lib"),
        "core_lib must NOT be recompiled:\n{build_a2_stderr}"
    );
    assert!(
        build_a2_stderr.contains("Compiling leaf_app"),
        "modified leaf_app must be recompiled:\n{build_a2_stderr}"
    );

    // Run `leaf_app`'s updated test to confirm the new behavior compiled and passes.
    let test_a2 = run_fixture_cargo(&wt, &["test", "-p", "leaf_app"]);
    assert!(
        test_a2.status.success(),
        "{}",
        String::from_utf8_lossy(&test_a2.stderr)
    );
    assert!(
        String::from_utf8_lossy(&test_a2.stdout).contains("test leaf_v2 ... ok"),
        "{}",
        String::from_utf8_lossy(&test_a2.stdout)
    );
}

/// External `GOODFETCH_GATE_TARGET_CACHE_DIR` symlink mode (`#4365`): keeps
/// `$worktree/target -> $pool/active` intact across `git clean` and slot swaps,
/// preserves `ci/preserved-target-dirs.txt` entries per slot (including stamped
/// `miri` and `loom` target folders), and wipes ephemeral outputs (`junit`,
/// `counts`, `docs-samples-counts`, etc.) inside the activated slot.
#[test]
fn external_target_cache_dir_symlink_mode_preserves_target_symlink_and_cleans_ephemeral_dirs() {
    let workspace = repository();
    // Match the real repository's `.gitignore` line 8 (`/target` without slash so symlinks are ignored).
    workspace.write(".gitignore", b"/target\n");
    workspace.write("file.txt", b"v1\n");
    workspace.git(&["add", "."]);
    workspace.git(&["commit", "--quiet", "-m", "v1"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let external_pool = tempfile::tempdir().unwrap();
    let xtask_bin = env!("CARGO_BIN_EXE_xtask");
    let checkout_slot = |slot: &str| {
        let run = format!(
            "source '{}'; gate_worktree_checkout '{}' '{}'",
            script().display(),
            head,
            slot
        );
        let out = workspace
            .command("bash")
            .args(["-c", &run])
            .env("GOODFETCH_XTASK_BIN", xtask_bin)
            .env("GOODFETCH_GATE_TARGET_CACHE_DIR", external_pool.path())
            .env("GOODFETCH_GATE_TARGET_SYMLINK_MODE", "1")
            .env("GOODFETCH_GATE_TARGET_SLOTS", "2")
            .env("GOODFETCH_GATE_MIN_FREE_GB", "0")
            .env("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB", "0")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "checkout {slot} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    };

    let wt = workspace.path().join(".claude/worktrees/merge-gate");
    checkout_slot("pr-1");
    let target_link = wt.join("target");
    assert!(
        std::fs::symlink_metadata(&target_link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "expected $worktree/target to be a symlink in external-pool mode"
    );
    assert_eq!(
        std::fs::read_link(&target_link).unwrap(),
        external_pool.path().join("active")
    );

    // Populate preserved and ephemeral entries in pr-1's slot.
    for rel in [
        "target/debug/pr1-keep",
        "target/windows-check/win-keep",
        "target/miri/miri-keep",
        "target/loom/loom-keep",
        "target/junit/stale.xml",
        "target/counts/stale",
        "target/docs-samples-counts/stale.json",
    ] {
        let p = wt.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"data").unwrap();
    }

    // Switch to pr-2, then back to pr-1.
    checkout_slot("pr-2");
    assert!(
        std::fs::symlink_metadata(&target_link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "git clean must not delete $worktree/target symlink"
    );
    assert!(!wt.join("target/debug/pr1-keep").exists());

    checkout_slot("pr-1");
    assert!(wt.join("target/debug/pr1-keep").is_file());
    assert!(wt.join("target/windows-check/win-keep").is_file());
    assert!(wt.join("target/miri/miri-keep").is_file());
    assert!(wt.join("target/loom/loom-keep").is_file());
    for ephemeral in [
        "target/junit/stale.xml",
        "target/counts/stale",
        "target/docs-samples-counts/stale.json",
    ] {
        assert!(
            !wt.join(ephemeral).exists(),
            "expected ephemeral entry {ephemeral} to be wiped on slot activation"
        );
    }
}

/// End-to-end TC2 fixture test (`#4366`): `xtask gate target-pool on-merge` promotes a
/// merged PR's active slot to `main-seed` atomically (capturing clean mtimes), and the
/// next brand-new PR claims `main-seed` in `O(1)` time (`outcome=seed-hit`) with
/// unchanged crates staying Cargo `Fresh` and zero copy cost.
#[test]
fn on_merge_promotes_to_main_seed_and_new_pr_claims_warm_cache_with_fresh_unchanged_crate() {
    let (workspace, pr_a_v1, _pr_b, pr_a_v2) = init_two_crate_pr_fixture();
    let pool_dir = workspace
        .path()
        .join(".claude/worktrees/merge-gate-targets");
    let wt = workspace.path().join(".claude/worktrees/merge-gate");

    // 1. PR #1 checks out `pr_a_v1` and compiles both crates.
    let out_1 = checkout_target_pool_slot(&workspace, &pool_dir, &pr_a_v1, "pr-1");
    assert!(out_1.contains("outcome=miss"), "{out_1}");
    let build_1 = run_fixture_cargo(&wt, &["test", "--no-run", "--workspace"]);
    assert!(
        build_1.status.success(),
        "{}",
        String::from_utf8_lossy(&build_1.stderr)
    );
    let core_mtime_1 = std::fs::symlink_metadata(wt.join("core_lib/src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();

    // 2. PR #1 merges -> `on-merge` promotes `pr-1` atomically to `main-seed`.
    let on_merge = workspace
        .command(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "gate",
            "target-pool",
            "on-merge",
            "--worktree",
            wt.to_str().unwrap(),
            "--pool-dir",
            pool_dir.to_str().unwrap(),
            "--key",
            "pr-1",
            "--max-slots",
            "2",
        ])
        .output()
        .unwrap();
    assert!(
        on_merge.status.success(),
        "on-merge failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&on_merge.stdout),
        String::from_utf8_lossy(&on_merge.stderr)
    );
    let on_merge_stdout = String::from_utf8(on_merge.stdout).unwrap();
    assert!(
        on_merge_stdout.contains("action=promoted"),
        "{on_merge_stdout}"
    );
    assert!(pool_dir.join("slots/main-seed").is_dir());
    assert!(!wt.join("target").exists());

    std::thread::sleep(std::time::Duration::from_millis(1100));

    // 3. Brand-new PR #2 arrives on `pr_a_v2` (only `leaf_app` changed; `core_lib` matches `main`).
    let out_2 = checkout_target_pool_slot(&workspace, &pool_dir, &pr_a_v2, "pr-2");
    assert!(out_2.contains("outcome=seed-hit"), "{out_2}");
    assert!(!pool_dir.join("slots/main-seed").exists());
    let core_mtime_2 = std::fs::symlink_metadata(wt.join("core_lib/src/lib.rs"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        core_mtime_2, core_mtime_1,
        "brand-new PR claiming main-seed must restore mtime of unchanged core_lib"
    );

    let build_2 = run_fixture_cargo(&wt, &["test", "--no-run", "--workspace", "-v"]);
    assert!(
        build_2.status.success(),
        "{}",
        String::from_utf8_lossy(&build_2.stderr)
    );
    let stderr_2 = String::from_utf8_lossy(&build_2.stderr);
    assert!(
        stderr_2.contains("Fresh core_lib"),
        "expected unchanged core_lib to stay Fresh after main-seed handoff:\n{stderr_2}"
    );
    assert!(
        !stderr_2.contains("Compiling core_lib"),
        "core_lib must NOT be recompiled:\n{stderr_2}"
    );
    assert!(
        stderr_2.contains("Compiling leaf_app"),
        "modified leaf_app must recompile:\n{stderr_2}"
    );
}

#[test]
fn target_pool_prune_closed_runs_gh_in_worktree_cwd() {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = repository();
    let wt = workspace.path().to_path_buf();
    let pool_dir = tempfile::tempdir().unwrap();
    let outside_cwd = tempfile::tempdir().unwrap();
    let stand_in = tempfile::tempdir().unwrap();
    let pwd_log = stand_in.path().join("gh-pwd.txt");

    // Pre-populate a parked `pr-4321` slot so `prune-closed` queries `gh` for PR 4321.
    std::fs::create_dir_all(pool_dir.path().join("slots/pr-4321")).unwrap();
    let gh_script = format!(
        "#!/bin/sh\npwd -P >\"{}\"\necho MERGED\n",
        pwd_log.display()
    );
    let gh_path = stand_in.path().join("gh");
    std::fs::write(&gh_path, gh_script).unwrap();
    std::fs::set_permissions(&gh_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = std::env::join_paths(
        std::iter::once(stand_in.path().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();

    let out = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "gate",
            "target-pool",
            "prune-closed",
            "--worktree",
            wt.to_str().unwrap(),
            "--pool-dir",
            pool_dir.path().to_str().unwrap(),
        ])
        .current_dir(outside_cwd.path())
        .env("PATH", &path_env)
        .env("GIT_DIR", "/nonexistent/bogus-git-dir")
        .output()
        .expect("run xtask gate target-pool prune-closed");

    assert!(
        out.status.success(),
        "prune-closed failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let recorded_pwd = std::fs::read_to_string(&pwd_log).expect("gh must have been invoked");
    let expected_wt = std::fs::canonicalize(&wt).unwrap();
    let actual_wt = std::fs::canonicalize(recorded_pwd.trim()).unwrap();
    assert_eq!(
        actual_wt, expected_wt,
        "gh must run in --worktree CWD, not caller CWD"
    );
    assert!(
        !pool_dir.path().join("slots/pr-4321").exists(),
        "merged PR slot should have been pruned"
    );
}

/// A gate worktree keeps its npm packages from one gate to the next, but
/// never Vite's pre-bundled dependencies (Vitest's, or another tool's at any
/// depth of `node_modules`): their cache is keyed by the lockfile and the
/// config only, so a head importing a package the previous head did not
/// would find it missing, have Vite bundle it mid-run and reload, and every
/// browser test file would fail to import.
#[test]
fn a_gate_worktree_keeps_its_npm_packages_but_not_vites_prebundled_dependencies() {
    let workspace = repository();
    workspace.write(".git/info/exclude", b"node_modules/\n");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let checkout = || {
        let run = format!(
            "source '{}'; gate_worktree_checkout '{head}'; echo \"$worktree\"",
            script().display()
        );
        let out = workspace
            .command("bash")
            .args(["-c", &run])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "checkout failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    };
    let wt = checkout();
    let prebundled = [
        "node_modules/.vite/vitest/0a1b/deps",
        "node_modules/.cache/a-tool/10.6.3/0c2d/vitest/0e3f/deps",
        "website/node_modules/.vite/deps",
    ];
    for deps in prebundled {
        let dir = wt.join(deps);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("_metadata.json"), b"{}").unwrap();
        std::fs::write(dir.join("react.js"), b"").unwrap();
    }
    let kept = [
        "node_modules/react/index.js",
        "website/node_modules/.bin/vite",
        "node_modules/.vite/vitest/0a1b/results.json",
    ];
    for file in kept {
        let path = wt.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
    }

    checkout();

    for deps in prebundled {
        assert!(!wt.join(deps).exists(), "{deps} was kept");
    }
    for file in kept {
        assert!(wt.join(file).exists(), "{file} was removed");
    }
}

/// A gate worktree keeps perf's base build and the base's tree from one gate
/// to the next, as it keeps the head's build, so the next gate's perf
/// rebuilds only what the base changed; any other output of a step goes.
#[test]
fn a_gate_worktree_keeps_perfs_base_build_and_tree() {
    let workspace = repository();
    workspace.write(".git/info/exclude", b"/target/\n");
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    let checkout = || {
        let run = format!(
            "source '{}'; gate_worktree_checkout '{head}'; echo \"$worktree\"",
            script().display()
        );
        let out = workspace
            .command("bash")
            .args(["-c", &run])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "checkout failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    };
    let wt = checkout();
    let kept = [
        "target/release/deps/bench",
        "target/perf-base/release/deps/bench",
        "target/perf-base-tree/Cargo.toml",
    ];
    for file in kept {
        let path = wt.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"").unwrap();
    }
    let plan = wt.join("target/perf/plan.json");
    std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
    std::fs::write(&plan, b"{}").unwrap();

    checkout();

    for file in kept {
        assert!(wt.join(file).exists(), "{file} was removed");
    }
    assert!(!plan.exists(), "an earlier gate's perf plan was kept");
}
