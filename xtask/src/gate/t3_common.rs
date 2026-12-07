//! Shared `T3` mode and clean-worktree / host-fingerprint helpers used by
//! both `gate::t3` and `gate::phase_checkpoint` (ADR 0135, spec `#4371`).
//!
//! Kept as a leaf submodule with zero imports from `t3` or `phase_checkpoint`
//! so `xtask::gate` remains acyclic.

use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};

use super::host;
use crate::environment::Environment;
use crate::git;

/// Execution mode for `just t3-run` (`#4213`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum T3Mode {
    /// Reserved quiet window: full unselected workspace suite plus metrology
    /// workloads (`counts --deep`, `xtask perf`, isolated `Daemon soak`).
    QuietWindow,
    /// Disjoint 16-core / 64 GiB RAM `cgroup v2` partition for functional
    /// suites and fuzzing without `nice 19` contention.
    DisjointCores,
}

impl T3Mode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::QuietWindow => "quiet-window",
            Self::DisjointCores => "disjoint-cores",
        }
    }
}

/// Returns whether `--no-resume` or a truthy `GOODFETCH_GATE_NO_RESUME`
/// environment variable disables resumption.
pub(crate) fn no_resume_enabled(flag: bool, environment: &Environment) -> bool {
    flag || environment.gate_cache.no_resume
}

/// Resolves `(HEAD, HEAD^{tree})` when the worktree outside `rnd/` is clean,
/// or `Ok(None)` when uncommitted changes exist outside `rnd/`.
pub(super) fn resolve_clean_head_and_tree(
    root: &Path,
    expected_head: Option<&str>,
) -> Result<Option<(String, String)>> {
    let dirty =
        !git::bytes(root, &["status", "--porcelain", "--", ".", ":(exclude)rnd"])?.is_empty();
    if dirty {
        return Ok(None);
    }
    let live_head = git::line(root, &["rev-parse", "--verify", "HEAD"])?;
    if let Some(expected) = expected_head {
        ensure!(
            expected == live_head,
            "refusing T3 phase checkpoint for commit {expected}: worktree HEAD is {live_head}"
        );
    }
    let tree = git::line(root, &["rev-parse", "--verify", "HEAD^{tree}"])?;
    Ok(Some((live_head, tree)))
}

/// Enforces clean worktree (ignoring `rnd/`, matching [`resolve_clean_head_and_tree`])
/// and confirms `HEAD` matches `commit` before authoritative `t3-state.json`
/// writes (`X-05`).
pub(super) fn ensure_clean_worktree_at_commit(
    root: &Path,
    commit: &str,
    action: &str,
) -> Result<()> {
    let Some((live_head, _tree)) = resolve_clean_head_and_tree(root, None)? else {
        bail!(
            "refusing {action} for commit {commit}: worktree has uncommitted changes outside `rnd/`"
        );
    };
    let resolved_commit = git::line(
        root,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )
    .with_context(|| format!("resolving commit `{commit}` for {action}"))?;
    let resolved_commit = resolved_commit.trim();
    ensure!(
        resolved_commit == live_head,
        "refusing {action} for commit {commit}: worktree HEAD is {live_head}"
    );
    Ok(())
}

/// Computes the host fingerprint from `explicit_host` or the live host
/// environment for `env_vars`.
pub(super) fn resolve_host_fingerprint(
    environment: &Environment,
    explicit_host: Option<&str>,
    env_vars: &str,
) -> Result<String> {
    if let Some(host_fp) = explicit_host {
        return Ok(host_fp.to_owned());
    }
    let root = environment.root.as_path();
    let worktree = host::worktree(root)?;
    let variables = host::step_variables(env_vars, &worktree);
    Ok(host::host_fingerprint(root, &environment.cargo, &variables))
}

#[cfg(test)]
mod tests {
    use super::resolve_clean_head_and_tree;

    #[test]
    fn resolve_clean_head_and_tree_ignores_rnd_changes_and_rejects_other_dirty_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("running git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@goodfetch.dev"]);
        run_git(&["config", "user.name", "Test User"]);
        std::fs::write(root.join("README.md"), b"hello\n").unwrap();
        std::fs::create_dir_all(root.join("rnd")).unwrap();
        std::fs::write(root.join("rnd/note.txt"), b"v1\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "initial"]);
        let head = run_git(&["rev-parse", "HEAD"]);

        // Clean repo succeeds.
        assert!(
            resolve_clean_head_and_tree(root, Some(&head))
                .unwrap()
                .is_some()
        );

        // Untracked and modified files under `rnd/` are ignored.
        std::fs::write(root.join("rnd/note.txt"), b"v2\n").unwrap();
        std::fs::write(root.join("rnd/scratch.txt"), b"untracked\n").unwrap();
        assert!(
            resolve_clean_head_and_tree(root, Some(&head))
                .unwrap()
                .is_some(),
            "dirty files under rnd/ must not disable T3 resume"
        );

        // Any dirty file outside `rnd/` still reports dirty (`None`).
        std::fs::write(root.join("outside.txt"), b"dirty\n").unwrap();
        assert!(
            resolve_clean_head_and_tree(root, Some(&head))
                .unwrap()
                .is_none(),
            "dirty files outside rnd/ must still return None"
        );
    }
}
