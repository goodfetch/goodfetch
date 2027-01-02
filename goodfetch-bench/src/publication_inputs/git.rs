//! Local Git inspection for benchmark measurement and publication (ADRs 0025, 0032).

use std::path::Path;
use std::process::Command as ProcessCommand;

use super::types::{PublishError, PublishVersion};

/// Injectable Git inspection seam so publication rules are tested hermetically
/// without network calls or global repository assumptions.
pub trait GitInspector {
    /// Resolves the commit SHA for a released version (for example tag `v<version>`).
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if the version commit cannot be resolved.
    fn version_commit(
        &self,
        repo_root: &Path,
        version: &PublishVersion,
    ) -> Result<String, PublishError>;

    /// Lists workspace-relative paths changed between `from_commit` and `to_commit`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if diff inspection fails.
    fn diff_files(
        &self,
        repo_root: &Path,
        from_commit: &str,
        to_commit: &str,
    ) -> Result<Vec<String>, PublishError>;

    /// Returns `true` when `commit` is reachable on `main`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] if branch ancestry cannot be inspected.
    fn is_on_main(&self, repo_root: &Path, commit: &str) -> Result<bool, PublishError>;

    /// Reads a UTF-8 file at `commit:rel_path`, returning `Ok(None)` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn file_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_path: &str,
    ) -> Result<Option<String>, PublishError>;

    /// Lists workspace-relative file paths under `rel_dir` at `commit`.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn list_dir_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_dir: &str,
    ) -> Result<Vec<String>, PublishError>;

    /// Lists workspace-relative paths with uncommitted or untracked changes.
    ///
    /// An empty vector indicates a clean working tree.
    ///
    /// # Errors
    ///
    /// Returns [`PublishError::GitError`] on git execution errors.
    fn dirty_files(&self, repo_root: &Path) -> Result<Vec<String>, PublishError>;
}

/// Production [`GitInspector`] backed by local `git` commands (zero network calls).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemGitInspector;

impl SystemGitInspector {
    /// Inspect runtime source trees without loading each tracked file into
    /// the benchmark process. Include staged work and new importable files.
    pub(crate) fn unchanged_inputs(
        root: &Path,
        commit: &str,
        paths: &[&str],
    ) -> Result<bool, PublishError> {
        for args in [
            &["diff", "--name-only", "-z", commit, "--"][..],
            &["ls-files", "-z", "--others", "--exclude-standard", "--"],
        ] {
            let out = Self::run_git(root, &[args, paths].concat())?;
            if !out.status.success() {
                return Err(PublishError::GitError {
                    detail: format!(
                        "checking the measured source files: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                });
            }
            if !out.stdout.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the synchronous benchmark CLI inspects local Git commits outside measured intervals"
    )]
    fn run_git(repo_root: &Path, args: &[&str]) -> Result<std::process::Output, PublishError> {
        ProcessCommand::new("git")
            .current_dir(repo_root)
            .args(args)
            .output()
            .map_err(|err| PublishError::GitError {
                detail: format!("failed to invoke git {args:?}: {err}"),
            })
    }
}

impl GitInspector for SystemGitInspector {
    fn version_commit(
        &self,
        repo_root: &Path,
        version: &PublishVersion,
    ) -> Result<String, PublishError> {
        let tag = format!("v{version}^{{commit}}");
        let out = Self::run_git(repo_root, &["rev-parse", "--verify", &tag])?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
        }
        Err(PublishError::GitError {
            detail: format!(
                "could not resolve tag `v{version}`: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        })
    }

    fn diff_files(
        &self,
        repo_root: &Path,
        from_commit: &str,
        to_commit: &str,
    ) -> Result<Vec<String>, PublishError> {
        let range = format!("{from_commit}..{to_commit}");
        let out = Self::run_git(repo_root, &["diff", "--name-only", &range])?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git diff `{range}` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn is_on_main(&self, repo_root: &Path, commit: &str) -> Result<bool, PublishError> {
        let mut saw_ref = false;
        for branch in ["origin/main", "main"] {
            let verify = Self::run_git(repo_root, &["rev-parse", "--verify", "--quiet", branch])?;
            if !verify.status.success() {
                continue;
            }
            saw_ref = true;
            let out = Self::run_git(repo_root, &["merge-base", "--is-ancestor", commit, branch])?;
            if out.status.success() {
                return Ok(true);
            }
            if out.status.code() != Some(1) {
                return Err(PublishError::GitError {
                    detail: format!(
                        "git merge-base --is-ancestor `{commit}` `{branch}` failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ),
                });
            }
        }
        if !saw_ref {
            return Err(PublishError::GitError {
                detail: "neither `origin/main` nor `main` ref exists in repository".to_owned(),
            });
        }
        Ok(false)
    }

    fn file_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_path: &str,
    ) -> Result<Option<String>, PublishError> {
        let spec = format!("{commit}:{rel_path}");
        let out = Self::run_git(repo_root, &["show", &spec])?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        let commit_ref = format!("{commit}^{{commit}}");
        let check_commit = Self::run_git(repo_root, &["cat-file", "-e", &commit_ref])?;
        if check_commit.status.success() {
            return Ok(None);
        }
        Err(PublishError::GitError {
            detail: format!(
                "git show `{spec}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        })
    }

    fn list_dir_at_commit(
        &self,
        repo_root: &Path,
        commit: &str,
        rel_dir: &str,
    ) -> Result<Vec<String>, PublishError> {
        let out = Self::run_git(
            repo_root,
            &["ls-tree", "-r", "--name-only", commit, "--", rel_dir],
        )?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git ls-tree `{commit}` `{rel_dir}` failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        files.sort();
        Ok(files)
    }

    fn dirty_files(&self, repo_root: &Path) -> Result<Vec<String>, PublishError> {
        let out = Self::run_git(repo_root, &["status", "--porcelain"])?;
        if !out.status.success() {
            return Err(PublishError::GitError {
                detail: format!(
                    "git status --porcelain failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let path = if line.len() > 3 && line.is_char_boundary(3) {
                    line[3..].trim()
                } else {
                    line.trim()
                };
                path.to_owned()
            })
            .collect())
    }
}

/// Lexically normalizes a repository-relative Git path (collapsing `.` and
/// `..` segments), failing closed on absolute paths, backslashes, empty
/// results, or `..` traversals that escape above the repository root.
///
/// # Errors
///
/// Returns [`PublishError::InvalidRunData`] when `raw` is empty, starts with a
/// path separator, contains backslashes, or escapes above the repository root.
pub fn normalize_git_rel_path(raw: &str) -> Result<String, PublishError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PublishError::InvalidRunData {
            reason: "repository-relative git path must not be empty".to_owned(),
        });
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') {
        return Err(PublishError::InvalidRunData {
            reason: format!(
                "repository-relative git path `{raw}` must be relative and use `/` separators"
            ),
        });
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in trimmed.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(PublishError::InvalidRunData {
                        reason: format!(
                            "repository-relative git path `{raw}` escapes above repository root"
                        ),
                    });
                }
            }
            normal => parts.push(normal),
        }
    }
    if parts.is_empty() {
        return Err(PublishError::InvalidRunData {
            reason: format!("repository-relative git path `{raw}` resolves to repository root"),
        });
    }
    Ok(parts.join("/"))
}
