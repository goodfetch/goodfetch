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

use crate::affected::repository;
use crate::merge_pr::{NO_PROCESS, gate_lock, until};
use crate::workspace::{Started, Workspace};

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
fn preserved_target_dirs_registry_includes_cross_targets_and_excludes_miri_and_loom() {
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
        "x86_64-unknown-linux-musl",
        "windows-check",
        "aarch64-apple-darwin",
        "docs-samples",
    ] {
        assert!(
            entries.contains(&expected),
            "registry missing {expected}: {entries:?}"
        );
    }
    for excluded in ["miri", "loom", "junit", "tlc", "docs-samples-counts"] {
        assert!(
            !entries.contains(&excluded),
            "registry must exclude {excluded}: {entries:?}"
        );
    }
}

#[test]
fn gate_worktree_checkout_preserves_cross_targets_and_deletes_ephemeral_outputs() {
    let workspace = repository();
    workspace.write(".gitignore", b"/target/\n");
    assert!(
        workspace
            .command("git")
            .args(["add", ".gitignore"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        workspace
            .command("git")
            .args(["commit", "-m", "ignore target"])
            .status()
            .unwrap()
            .success()
    );
    let head = String::from_utf8(
        workspace
            .command("git")
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let head = head.trim();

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
        "target/x86_64-unknown-linux-musl/sentinel",
        "target/windows-check/sentinel",
        "target/aarch64-apple-darwin/sentinel",
        "target/docs-samples/manifest.json",
    ];
    let ephemeral = [
        "target/junit/report.xml",
        "target/miri/sentinel",
        "target/loom/sentinel",
        "target/tlc/state.txt",
        "target/skipped.txt",
        "target/docs-samples-counts/trycmd-collie.json",
    ];
    for rel in preserved.iter().chain(&ephemeral) {
        let path = wt.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"marker").unwrap();
    }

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
    for rel in ephemeral {
        assert!(
            !wt.join(rel).exists(),
            "expected ephemeral {rel} to be deleted on checkout"
        );
    }
}
