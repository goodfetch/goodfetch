//! Freshness verification and sidecar stamping for the isolated
//! `[profile.bench]` counted worker binary (`target/bench-worker/release/goodfetch-bench`,
//! `#4450`).
//!
//! Counted worker binaries are never reused merely because an executable exists
//! on disk: every cached binary must match a sidecar `<bench_exe>.freshness.json`
//! stamp recording the schema version, Cargo build profile, Git `HEAD`, dirty +
//! untracked worktree digest, invoking binary SHA-256, and on-disk worker
//! binary SHA-256.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench verifies worker freshness by hashing files and running git synchronously (STYLE.md)"
)]

use std::fmt::{self, Write as _};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::schema::MicroError;

/// Schema version stamped into every counted worker sidecar freshness stamp.
pub const WORKER_FRESHNESS_SCHEMA_VERSION: &str = "goodfetch-bench.worker-freshness.v1";

/// Cargo build profile used for the isolated counted/Valgrind worker binary.
pub const COUNTED_WORKER_PROFILE: &str = "bench";

/// Policy governing automatic rebuilding of the isolated `[profile.bench]`
/// counted worker binary when it is missing or fails freshness verification.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkerRebuildPolicy {
    /// Rebuild the isolated `[profile.bench]` worker binary and refresh its
    /// sidecar freshness stamp whenever missing, corrupt, or stale.
    #[default]
    AutoRebuild,
    /// Fail closed without invoking `cargo build` whenever the worker binary
    /// or its sidecar freshness stamp is missing, corrupt, or stale.
    FailClosed,
}

/// Sidecar freshness stamp persisted alongside `<bench_exe>.freshness.json`
/// so stale counted worker binaries from earlier revisions, dirty edits, or
/// mismatched parent builds are never silently reused (`#4450`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountedWorkerFreshnessStamp {
    /// Stamp schema version (`goodfetch-bench.worker-freshness.v1`).
    pub schema_version: String,
    /// Git `HEAD` commit SHA when the counted worker was built.
    pub git_head: String,
    /// SHA-256 digest of workspace tracked diffs and non-ignored untracked files.
    pub worktree_digest: String,
    /// SHA-256 digest of the invoking `goodfetch-bench` executable.
    pub current_exe_sha256: String,
    /// SHA-256 digest of the built counted worker executable.
    pub worker_exe_sha256: String,
    /// Cargo build profile of the counted worker (`bench`).
    pub profile: String,
}

/// Expected source and executable freshness inputs for the current invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CountedWorkerFreshnessInputs {
    /// Current Git `HEAD` commit SHA of the workspace.
    pub git_head: String,
    /// Current SHA-256 digest of workspace tracked diffs and non-ignored untracked files.
    pub worktree_digest: String,
    /// SHA-256 digest of the invoking `goodfetch-bench` executable.
    pub current_exe_sha256: String,
    /// Required Cargo build profile of the counted worker (`bench`).
    pub profile: String,
}

/// Typed reason explaining why a cached counted worker binary failed freshness verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerStaleReason {
    /// Counted worker executable does not exist on disk.
    MissingBinary,
    /// Sidecar `.freshness.json` stamp file does not exist.
    MissingStamp,
    /// Sidecar `.freshness.json` stamp could not be read or parsed.
    CorruptStamp {
        /// Diagnostic read/parse failure detail.
        detail: String,
    },
    /// Stamp `schema_version` does not match [`WORKER_FRESHNESS_SCHEMA_VERSION`].
    SchemaVersionMismatch {
        /// Version found in the stamp file.
        found: String,
        /// Expected schema version.
        expected: String,
    },
    /// Stamp `profile` does not match the required worker profile.
    ProfileMismatch {
        /// Profile found in the stamp file.
        found: String,
        /// Expected profile.
        expected: String,
    },
    /// Stamp `git_head` differs from the current workspace `HEAD`.
    GitHeadMismatch {
        /// Commit SHA found in the stamp file.
        found: String,
        /// Current workspace commit SHA.
        expected: String,
    },
    /// Stamp `worktree_digest` differs from the current workspace dirty/untracked digest.
    WorktreeDigestMismatch {
        /// Worktree digest found in the stamp file.
        found: String,
        /// Current workspace worktree digest.
        expected: String,
    },
    /// Stamp `current_exe_sha256` differs from the invoking `goodfetch-bench` binary.
    CurrentExeDigestMismatch {
        /// Parent executable digest found in the stamp file.
        found: String,
        /// Current invoking executable digest.
        expected: String,
    },
    /// On-disk counted worker executable digest differs from `worker_exe_sha256` in the stamp.
    WorkerExeDigestMismatch {
        /// Actual SHA-256 digest of the on-disk worker executable.
        found: String,
        /// Digest recorded in the stamp file.
        expected: String,
    },
}

impl fmt::Display for WorkerStaleReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingBinary => f.write_str("counted worker binary does not exist"),
            Self::MissingStamp => f.write_str("sidecar freshness stamp is missing"),
            Self::CorruptStamp { detail } => {
                write!(
                    f,
                    "sidecar freshness stamp is unreadable or corrupt: {detail}"
                )
            }
            Self::SchemaVersionMismatch { found, expected } => write!(
                f,
                "freshness stamp schema_version `{found}` does not match expected `{expected}`"
            ),
            Self::ProfileMismatch { found, expected } => write!(
                f,
                "freshness stamp profile `{found}` does not match expected `{expected}`"
            ),
            Self::GitHeadMismatch { found, expected } => write!(
                f,
                "freshness stamp git_head `{found}` does not match current HEAD `{expected}`"
            ),
            Self::WorktreeDigestMismatch { found, expected } => write!(
                f,
                "freshness stamp worktree_digest `{found}` does not match current worktree `{expected}`"
            ),
            Self::CurrentExeDigestMismatch { found, expected } => write!(
                f,
                "freshness stamp current_exe_sha256 `{found}` does not match invoking binary `{expected}`"
            ),
            Self::WorkerExeDigestMismatch { found, expected } => write!(
                f,
                "on-disk worker binary digest `{found}` does not match stamped digest `{expected}`"
            ),
        }
    }
}

/// Outcome of verifying a cached counted worker binary against its sidecar stamp.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkerFreshnessStatus {
    /// Cached worker binary and sidecar stamp match all current revision and binary digests.
    Fresh(CountedWorkerFreshnessStamp),
    /// Cached worker binary cannot be reused without rebuilding.
    Stale(WorkerStaleReason),
}

/// Returns the sidecar freshness stamp path (`<bench_exe>.freshness.json`),
/// preserving any existing platform executable extension (such as `.exe`).
#[must_use]
pub fn worker_freshness_stamp_path(bench_exe: &Path) -> PathBuf {
    let mut os = bench_exe.as_os_str().to_os_string();
    os.push(".freshness.json");
    PathBuf::from(os)
}

/// Streams `path` through SHA-256 and returns a lowercase `sha256:<64-hex>` digest.
///
/// # Errors
///
/// Returns [`MicroError::Io`] if `path` cannot be opened or read.
pub fn sha256_file_prefixed(path: &Path) -> Result<String, MicroError> {
    let mut hasher = Sha256::new();
    hash_file_contents(&mut hasher, path)?;
    Ok(format_sha256_prefixed(hasher))
}

fn hash_file_contents(hasher: &mut Sha256, path: &Path) -> Result<u64, MicroError> {
    let mut file = std::fs::File::open(path).map_err(|source| MicroError::Io {
        context: format!("opening `{}` for SHA-256 hashing", path.display()),
        source,
    })?;
    let mut buf = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file.read(&mut buf).map_err(|source| MicroError::Io {
            context: format!("reading `{}` for SHA-256 hashing", path.display()),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total.saturating_add(read as u64);
    }
    Ok(total)
}

fn format_sha256_prefixed(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut hex = String::with_capacity("sha256:".len() + 64);
    hex.push_str("sha256:");
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn hash_len_prefixed(hasher: &mut Sha256, tag: &[u8], data: &[u8]) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag);
    hasher.update((data.len() as u64).to_le_bytes());
    hasher.update(data);
}

fn run_git_capture(workspace_root: &Path, args: &[&str]) -> Result<Vec<u8>, MicroError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|source| MicroError::Io {
            context: format!(
                "running `git {}` in `{}` for counted worker freshness",
                args.join(" "),
                workspace_root.display()
            ),
            source,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MicroError::WorkerFailed {
            brick: "counted-worker".to_owned(),
            detail: format!(
                "cannot verify counted worker freshness: `git {}` in `{}` exited with {} ({})",
                args.join(" "),
                workspace_root.display(),
                output.status,
                stderr.trim()
            ),
        });
    }
    Ok(output.stdout)
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible Result signature required on non-Unix targets where git paths must decode as UTF-8"
)]
fn path_from_git_bytes(raw: &[u8]) -> Result<PathBuf, MicroError> {
    use std::os::unix::ffi::OsStrExt as _;
    Ok(PathBuf::from(std::ffi::OsStr::from_bytes(raw)))
}

#[cfg(not(unix))]
fn path_from_git_bytes(raw: &[u8]) -> Result<PathBuf, MicroError> {
    let text = std::str::from_utf8(raw).map_err(|err| MicroError::WorkerFailed {
        brick: "counted-worker".to_owned(),
        detail: format!("non-UTF-8 untracked path from git: {err}"),
    })?;
    Ok(PathBuf::from(text))
}

/// Captures fail-closed source and binary freshness inputs (`git_head`,
/// `worktree_digest`, `current_exe_sha256`, `profile`) for `workspace_root`
/// and `current_exe`.
///
/// # Errors
///
/// Returns [`MicroError::WorkerFailed`] or [`MicroError::Io`] if Git revision
/// or worktree state cannot be verified or `current_exe` cannot be hashed.
pub fn capture_counted_worker_freshness_inputs(
    workspace_root: &Path,
    current_exe: &Path,
    profile: &str,
) -> Result<CountedWorkerFreshnessInputs, MicroError> {
    let head_bytes = run_git_capture(workspace_root, &["rev-parse", "HEAD"])?;
    let git_head = String::from_utf8_lossy(&head_bytes).trim().to_owned();
    if git_head.is_empty() {
        return Err(MicroError::WorkerFailed {
            brick: "counted-worker".to_owned(),
            detail: format!(
                "cannot verify counted worker freshness: empty `git rev-parse HEAD` in `{}`",
                workspace_root.display()
            ),
        });
    }

    let status_bytes = run_git_capture(
        workspace_root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    let diff_bytes = run_git_capture(
        workspace_root,
        &["diff", "--no-ext-diff", "--binary", "HEAD"],
    )?;
    let untracked_raw = run_git_capture(
        workspace_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;

    let mut hasher = Sha256::new();
    hasher.update(b"goodfetch-bench.worktree-digest.v1\0");
    hash_len_prefixed(&mut hasher, b"status", &status_bytes);
    hash_len_prefixed(&mut hasher, b"diff_head", &diff_bytes);

    let mut untracked: Vec<&[u8]> = untracked_raw
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .collect();
    untracked.sort_unstable();

    for raw_path in untracked {
        hash_len_prefixed(&mut hasher, b"untracked_path", raw_path);
        let rel = path_from_git_bytes(raw_path)?;
        let full = workspace_root.join(&rel);
        let meta = std::fs::symlink_metadata(&full).map_err(|source| MicroError::Io {
            context: format!(
                "inspecting untracked workspace file `{}` for worker freshness",
                full.display()
            ),
            source,
        })?;
        if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&full).map_err(|source| MicroError::Io {
                context: format!(
                    "reading untracked symlink `{}` for worker freshness",
                    full.display()
                ),
                source,
            })?;
            hash_len_prefixed(&mut hasher, b"symlink", target.to_string_lossy().as_bytes());
        } else if meta.is_file() {
            hasher.update(b"file\0");
            let bytes_hashed = hash_file_contents(&mut hasher, &full)?;
            hasher.update(bytes_hashed.to_le_bytes());
        } else {
            hash_len_prefixed(&mut hasher, b"other", raw_path);
        }
    }

    let worktree_digest = format_sha256_prefixed(hasher);
    let current_exe_sha256 = sha256_file_prefixed(current_exe)?;

    Ok(CountedWorkerFreshnessInputs {
        git_head,
        worktree_digest,
        current_exe_sha256,
        profile: profile.to_owned(),
    })
}

/// Verifies that `bench_exe` and its sidecar `<bench_exe>.freshness.json` stamp
/// exist, parse cleanly, match `expected`, and match the actual SHA-256 digest
/// of `bench_exe` on disk.
///
/// # Errors
///
/// Returns [`MicroError::Io`] only if hashing an existing `bench_exe` fails unexpectedly.
pub fn verify_counted_worker_freshness(
    bench_exe: &Path,
    expected: &CountedWorkerFreshnessInputs,
) -> Result<WorkerFreshnessStatus, MicroError> {
    if !bench_exe.is_file() {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::MissingBinary,
        ));
    }
    let stamp_path = worker_freshness_stamp_path(bench_exe);
    let raw = match std::fs::read_to_string(&stamp_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(WorkerFreshnessStatus::Stale(
                WorkerStaleReason::MissingStamp,
            ));
        }
        Err(err) => {
            return Ok(WorkerFreshnessStatus::Stale(
                WorkerStaleReason::CorruptStamp {
                    detail: err.to_string(),
                },
            ));
        }
    };
    let stamp: CountedWorkerFreshnessStamp = match serde_json::from_str(&raw) {
        Ok(stamp) => stamp,
        Err(err) => {
            return Ok(WorkerFreshnessStatus::Stale(
                WorkerStaleReason::CorruptStamp {
                    detail: err.to_string(),
                },
            ));
        }
    };

    if stamp.schema_version != WORKER_FRESHNESS_SCHEMA_VERSION {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::SchemaVersionMismatch {
                found: stamp.schema_version,
                expected: WORKER_FRESHNESS_SCHEMA_VERSION.to_owned(),
            },
        ));
    }
    if stamp.profile != expected.profile {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::ProfileMismatch {
                found: stamp.profile,
                expected: expected.profile.clone(),
            },
        ));
    }
    if stamp.git_head != expected.git_head {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::GitHeadMismatch {
                found: stamp.git_head,
                expected: expected.git_head.clone(),
            },
        ));
    }
    if stamp.worktree_digest != expected.worktree_digest {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::WorktreeDigestMismatch {
                found: stamp.worktree_digest,
                expected: expected.worktree_digest.clone(),
            },
        ));
    }
    if stamp.current_exe_sha256 != expected.current_exe_sha256 {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::CurrentExeDigestMismatch {
                found: stamp.current_exe_sha256,
                expected: expected.current_exe_sha256.clone(),
            },
        ));
    }

    let actual_worker_sha = sha256_file_prefixed(bench_exe)?;
    if actual_worker_sha != stamp.worker_exe_sha256 {
        return Ok(WorkerFreshnessStatus::Stale(
            WorkerStaleReason::WorkerExeDigestMismatch {
                found: actual_worker_sha,
                expected: stamp.worker_exe_sha256,
            },
        ));
    }

    Ok(WorkerFreshnessStatus::Fresh(stamp))
}

/// Computes `worker_exe_sha256` for `bench_exe` and atomically writes the
/// sidecar `<bench_exe>.freshness.json` stamp.
///
/// # Errors
///
/// Returns [`MicroError::Io`] or [`MicroError::Json`] if hashing, serialization,
/// or atomic persistence fails.
pub fn write_counted_worker_freshness_stamp(
    bench_exe: &Path,
    inputs: &CountedWorkerFreshnessInputs,
) -> Result<CountedWorkerFreshnessStamp, MicroError> {
    let worker_exe_sha256 = sha256_file_prefixed(bench_exe)?;
    let stamp = CountedWorkerFreshnessStamp {
        schema_version: WORKER_FRESHNESS_SCHEMA_VERSION.to_owned(),
        git_head: inputs.git_head.clone(),
        worktree_digest: inputs.worktree_digest.clone(),
        current_exe_sha256: inputs.current_exe_sha256.clone(),
        worker_exe_sha256,
        profile: inputs.profile.clone(),
    };
    let stamp_path = worker_freshness_stamp_path(bench_exe);
    let parent = stamp_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|source| MicroError::Io {
        context: format!(
            "creating directory `{}` for worker freshness stamp",
            parent.display()
        ),
        source,
    })?;
    let encoded = serde_json::to_string_pretty(&stamp).map_err(|source| MicroError::Json {
        context: "serializing CountedWorkerFreshnessStamp JSON".to_owned(),
        source,
    })?;
    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| MicroError::Io {
        context: format!(
            "creating temporary freshness stamp in `{}`",
            parent.display()
        ),
        source,
    })?;
    tmp.write_all(encoded.as_bytes())
        .map_err(|source| MicroError::Io {
            context: format!(
                "writing temporary freshness stamp for `{}`",
                bench_exe.display()
            ),
            source,
        })?;
    tmp.as_file().sync_all().map_err(|source| MicroError::Io {
        context: format!(
            "syncing temporary freshness stamp for `{}`",
            bench_exe.display()
        ),
        source,
    })?;
    tmp.persist(&stamp_path).map_err(|err| MicroError::Io {
        context: format!(
            "persisting worker freshness stamp to `{}`",
            stamp_path.display()
        ),
        source: err.error,
    })?;
    Ok(stamp)
}

/// Ensures `bench_exe` has a valid freshness stamp matching `expected`:
///
/// - When [`verify_counted_worker_freshness`] returns [`WorkerFreshnessStatus::Fresh`],
///   the cached binary is reused without invoking `rebuild`.
/// - When stale and `policy` is [`WorkerRebuildPolicy::FailClosed`], returns
///   [`MicroError::WorkerFailed`] without invoking `rebuild`.
/// - When stale and `policy` is [`WorkerRebuildPolicy::AutoRebuild`], removes
///   any stale sidecar stamp, invokes `rebuild`, verifies `bench_exe` exists,
///   and atomically writes a fresh stamp.
///
/// # Errors
///
/// Returns [`MicroError::WorkerFailed`], [`MicroError::Io`], or [`MicroError::Json`]
/// if freshness verification, rebuilding, or stamp persistence fails.
pub fn ensure_fresh_counted_worker_with<F>(
    bench_exe: &Path,
    expected: &CountedWorkerFreshnessInputs,
    policy: WorkerRebuildPolicy,
    brick: &str,
    mut rebuild: F,
) -> Result<CountedWorkerFreshnessStamp, MicroError>
where
    F: FnMut() -> Result<(), MicroError>,
{
    match verify_counted_worker_freshness(bench_exe, expected)? {
        WorkerFreshnessStatus::Fresh(stamp) => Ok(stamp),
        WorkerFreshnessStatus::Stale(reason) => {
            if policy == WorkerRebuildPolicy::FailClosed {
                return Err(MicroError::WorkerFailed {
                    brick: brick.to_owned(),
                    detail: format!(
                        "counted worker `{}` failed freshness verification ({reason}) and automatic rebuild is disabled (`--no-worker-rebuild`)",
                        bench_exe.display()
                    ),
                });
            }

            let stamp_path = worker_freshness_stamp_path(bench_exe);
            if let Err(err) = std::fs::remove_file(&stamp_path)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(MicroError::Io {
                    context: format!(
                        "removing stale worker freshness stamp `{}`",
                        stamp_path.display()
                    ),
                    source: err,
                });
            }

            rebuild()?;

            if !bench_exe.is_file() {
                return Err(MicroError::WorkerFailed {
                    brick: brick.to_owned(),
                    detail: format!(
                        "counted worker rebuild completed without producing executable `{}`",
                        bench_exe.display()
                    ),
                });
            }

            write_counted_worker_freshness_stamp(bench_exe, expected)
        }
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    fn sample_inputs(current_exe: &Path) -> CountedWorkerFreshnessInputs {
        CountedWorkerFreshnessInputs {
            git_head: "76be460fac0dc49bd9374fef4453fe2b790a4319".to_owned(),
            worktree_digest:
                "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
            current_exe_sha256: sha256_file_prefixed(current_exe).expect("hash current exe"),
            profile: COUNTED_WORKER_PROFILE.to_owned(),
        }
    }

    #[test]
    fn worker_freshness_stamp_path_preserves_binary_extension() {
        let unix = Path::new("/tmp/target/bench-worker/release/goodfetch-bench");
        assert_eq!(
            worker_freshness_stamp_path(unix),
            PathBuf::from("/tmp/target/bench-worker/release/goodfetch-bench.freshness.json")
        );
        let windows = Path::new("/tmp/target/bench-worker/release/goodfetch-bench.exe");
        assert_eq!(
            worker_freshness_stamp_path(windows),
            PathBuf::from("/tmp/target/bench-worker/release/goodfetch-bench.exe.freshness.json")
        );
    }

    #[test]
    fn verify_counted_worker_freshness_rejects_missing_and_corrupt_stamps() {
        let dir = TempDir::new().expect("temp dir");
        let current_exe = dir.path().join("current-goodfetch-bench");
        let bench_exe = dir.path().join("bench-worker-goodfetch-bench");
        std::fs::write(&current_exe, b"current-exe-v1").expect("write current exe");
        let expected = sample_inputs(&current_exe);

        assert_eq!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify missing bin"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::MissingBinary)
        );

        std::fs::write(&bench_exe, b"worker-exe-v1").expect("write worker exe");
        assert_eq!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify missing stamp"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::MissingStamp)
        );

        let stamp_path = worker_freshness_stamp_path(&bench_exe);
        std::fs::write(&stamp_path, b"{not-valid-json").expect("write corrupt stamp");
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify corrupt stamp"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::CorruptStamp { .. })
        ));

        let written =
            write_counted_worker_freshness_stamp(&bench_exe, &expected).expect("write valid stamp");
        assert_eq!(written.schema_version, WORKER_FRESHNESS_SCHEMA_VERSION);
        assert_eq!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify fresh"),
            WorkerFreshnessStatus::Fresh(written.clone())
        );

        let mut with_extra: serde_json::Value =
            serde_json::to_value(&written).expect("serialize stamp");
        with_extra
            .as_object_mut()
            .expect("object")
            .insert("unexpected".to_owned(), serde_json::json!(true));
        std::fs::write(
            &stamp_path,
            serde_json::to_string(&with_extra).expect("encode extra"),
        )
        .expect("write extra");
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify extra field"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::CorruptStamp { .. })
        ));
    }

    #[test]
    fn verify_counted_worker_freshness_rejects_every_mismatched_field_and_tampered_binary() {
        let dir = TempDir::new().expect("temp dir");
        let current_exe = dir.path().join("current-goodfetch-bench");
        let bench_exe = dir.path().join("bench-worker-goodfetch-bench");
        std::fs::write(&current_exe, b"current-exe-v1").expect("write current exe");
        std::fs::write(&bench_exe, b"worker-exe-v1").expect("write worker exe");
        let expected = sample_inputs(&current_exe);
        let stamp_path = worker_freshness_stamp_path(&bench_exe);
        let written =
            write_counted_worker_freshness_stamp(&bench_exe, &expected).expect("write valid stamp");

        let write_stamp = |stamp: &CountedWorkerFreshnessStamp| {
            std::fs::write(&stamp_path, serde_json::to_string(stamp).expect("encode"))
                .expect("write stamp");
        };

        let mut bad_schema = written.clone();
        bad_schema.schema_version = "goodfetch-bench.worker-freshness.v0".to_owned();
        write_stamp(&bad_schema);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify schema"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::SchemaVersionMismatch { .. })
        ));

        let mut bad_profile = written.clone();
        bad_profile.profile = "release".to_owned();
        write_stamp(&bad_profile);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify profile"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::ProfileMismatch { .. })
        ));

        let mut bad_head = written.clone();
        bad_head.git_head = "0000000000000000000000000000000000000000".to_owned();
        write_stamp(&bad_head);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify head"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::GitHeadMismatch { .. })
        ));

        let mut bad_wt = written.clone();
        bad_wt.worktree_digest =
            "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff".to_owned();
        write_stamp(&bad_wt);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify worktree"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::WorktreeDigestMismatch { .. })
        ));

        let mut bad_cur = written.clone();
        bad_cur.current_exe_sha256 =
            "sha256:eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned();
        write_stamp(&bad_cur);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify current exe"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::CurrentExeDigestMismatch { .. })
        ));

        write_stamp(&written);
        std::fs::write(&bench_exe, b"worker-exe-tampered-v2").expect("tamper worker exe");
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &expected).expect("verify tampered"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::WorkerExeDigestMismatch { .. })
        ));
    }

    #[test]
    fn ensure_fresh_counted_worker_rebuilds_re_stamps_and_reuses_fresh_binary() {
        let dir = TempDir::new().expect("temp dir");
        let current_exe = dir.path().join("current-goodfetch-bench");
        let bench_exe = dir.path().join("bench-worker-goodfetch-bench");
        std::fs::write(&current_exe, b"current-exe-v1").expect("write current exe");
        std::fs::write(&bench_exe, b"stale-worker-v0").expect("write unstamped worker");
        let expected = sample_inputs(&current_exe);

        let mut rebuilds = 0usize;
        let stamp_v1 = ensure_fresh_counted_worker_with(
            &bench_exe,
            &expected,
            WorkerRebuildPolicy::AutoRebuild,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                std::fs::write(&bench_exe, b"rebuilt-worker-v1").expect("write rebuilt worker");
                Ok(())
            },
        )
        .expect("AutoRebuild must succeed");
        assert_eq!(rebuilds, 1);
        assert_eq!(
            stamp_v1.worker_exe_sha256,
            sha256_file_prefixed(&bench_exe).expect("hash rebuilt worker")
        );

        for policy in [
            WorkerRebuildPolicy::AutoRebuild,
            WorkerRebuildPolicy::FailClosed,
        ] {
            let reused = ensure_fresh_counted_worker_with(
                &bench_exe,
                &expected,
                policy,
                "parse-extract/dom-query-tree",
                || {
                    rebuilds += 1;
                    Ok(())
                },
            )
            .expect("fresh worker must be reused");
            assert_eq!(reused, stamp_v1);
        }
        assert_eq!(rebuilds, 1);

        let stamp_path = worker_freshness_stamp_path(&bench_exe);
        std::fs::write(&stamp_path, b"corrupt-stamp").expect("corrupt stamp");
        let stamp_v2 = ensure_fresh_counted_worker_with(
            &bench_exe,
            &expected,
            WorkerRebuildPolicy::AutoRebuild,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                std::fs::write(&bench_exe, b"rebuilt-worker-v2").expect("write v2");
                Ok(())
            },
        )
        .expect("AutoRebuild must recover from corrupt stamp");
        assert_eq!(rebuilds, 2);
        assert_ne!(stamp_v2.worker_exe_sha256, stamp_v1.worker_exe_sha256);
    }

    #[test]
    fn ensure_fresh_counted_worker_fails_closed_and_clears_stale_stamp_on_failed_rebuild() {
        let dir = TempDir::new().expect("temp dir");
        let current_exe = dir.path().join("current-goodfetch-bench");
        let bench_exe = dir.path().join("bench-worker-goodfetch-bench");
        std::fs::write(&current_exe, b"current-exe-v1").expect("write current exe");
        let expected = sample_inputs(&current_exe);

        let mut rebuilds = 0usize;
        let err = ensure_fresh_counted_worker_with(
            &bench_exe,
            &expected,
            WorkerRebuildPolicy::FailClosed,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                Ok(())
            },
        )
        .expect_err("missing binary under FailClosed must fail");
        assert_eq!(rebuilds, 0);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        std::fs::write(&bench_exe, b"stale-worker-v0").expect("write unstamped worker");
        let err = ensure_fresh_counted_worker_with(
            &bench_exe,
            &expected,
            WorkerRebuildPolicy::FailClosed,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                Ok(())
            },
        )
        .expect_err("unstamped binary under FailClosed must fail");
        assert_eq!(rebuilds, 0);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        let stamp_path = worker_freshness_stamp_path(&bench_exe);
        std::fs::write(&stamp_path, b"corrupt-stamp").expect("corrupt stamp");
        let err = ensure_fresh_counted_worker_with(
            &bench_exe,
            &expected,
            WorkerRebuildPolicy::FailClosed,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                Ok(())
            },
        )
        .expect_err("corrupt stamp under FailClosed must fail");
        assert_eq!(rebuilds, 0);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        write_counted_worker_freshness_stamp(&bench_exe, &expected).expect("write valid stamp");
        let mut next_rev = expected.clone();
        next_rev.git_head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned();
        let err = ensure_fresh_counted_worker_with(
            &bench_exe,
            &next_rev,
            WorkerRebuildPolicy::AutoRebuild,
            "parse-extract/dom-query-tree",
            || {
                rebuilds += 1;
                Err(MicroError::WorkerFailed {
                    brick: "parse-extract/dom-query-tree".to_owned(),
                    detail: "simulated cargo build failure".to_owned(),
                })
            },
        )
        .expect_err("failed rebuild must propagate error");
        assert_eq!(rebuilds, 1);
        assert!(matches!(err, MicroError::WorkerFailed { .. }));
        assert!(
            !stamp_path.exists(),
            "stale stamp must be removed before attempting rebuild so failed builds leave no stale stamp"
        );
    }

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git must execute");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn capture_freshness_inputs_tracks_git_head_worktree_and_current_exe_and_fails_closed() {
        let non_git = TempDir::new().expect("non-git temp dir");
        let fake_exe = non_git.path().join("goodfetch-bench");
        std::fs::write(&fake_exe, b"exe-v1").expect("write fake exe");
        let err = capture_counted_worker_freshness_inputs(
            non_git.path(),
            &fake_exe,
            COUNTED_WORKER_PROFILE,
        )
        .expect_err("non-git workspace must fail closed");
        assert!(matches!(err, MicroError::WorkerFailed { .. }));

        let repo_dir = TempDir::new().expect("git repo temp dir");
        let repo = repo_dir.path();
        run_git(repo, &["init", "-q"]);
        run_git(repo, &["config", "user.name", "Test Signer"]);
        run_git(repo, &["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join(".gitignore"), "/target/\n").expect("write gitignore");
        std::fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("write lib.rs");
        run_git(repo, &["add", ".gitignore", "lib.rs"]);
        run_git(repo, &["commit", "-q", "-m", "init"]);
        let head1 = run_git(repo, &["rev-parse", "HEAD"]);

        let current_exe = repo.join("target/release/goodfetch-bench");
        let bench_exe = repo.join("target/bench-worker/release/goodfetch-bench");
        std::fs::create_dir_all(current_exe.parent().expect("parent")).expect("mkdir release");
        std::fs::create_dir_all(bench_exe.parent().expect("parent")).expect("mkdir bench");
        std::fs::write(&current_exe, b"release-bin-v1").expect("write current exe");
        std::fs::write(&bench_exe, b"bench-worker-v1").expect("write bench exe");

        let inputs1 =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture clean inputs");
        assert_eq!(inputs1.git_head, head1);
        assert!(inputs1.worktree_digest.starts_with("sha256:"));
        assert_eq!(inputs1.worktree_digest.len(), "sha256:".len() + 64);
        assert_eq!(inputs1.profile, COUNTED_WORKER_PROFILE);

        write_counted_worker_freshness_stamp(&bench_exe, &inputs1).expect("stamp v1");
        // Creating additional ignored artifacts under target/ must not invalidate worktree_digest.
        std::fs::write(repo.join("target/extra-ignored.tmp"), b"ignored").expect("write ignored");
        let inputs_after_ignored =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture after ignored");
        assert_eq!(inputs_after_ignored, inputs1);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &inputs_after_ignored)
                .expect("verify fresh"),
            WorkerFreshnessStatus::Fresh(_)
        ));

        // 1. Unstaged tracked edit invalidates worktree_digest.
        std::fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").expect("edit lib.rs");
        let inputs_dirty =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture dirty");
        assert_ne!(inputs_dirty.worktree_digest, inputs1.worktree_digest);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &inputs_dirty).expect("verify dirty"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::WorktreeDigestMismatch { .. })
        ));

        // Reverting restores exact worktree_digest.
        std::fs::write(repo.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").expect("revert lib.rs");
        let inputs_reverted =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture reverted");
        assert_eq!(inputs_reverted, inputs1);

        // 2. Non-ignored untracked file invalidates worktree_digest; editing it changes digest again.
        std::fs::write(repo.join("untracked.rs"), "pub const A: u32 = 1;\n")
            .expect("write untracked");
        let inputs_untracked_1 =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture untracked 1");
        assert_ne!(inputs_untracked_1.worktree_digest, inputs1.worktree_digest);
        std::fs::write(repo.join("untracked.rs"), "pub const A: u32 = 2;\n")
            .expect("edit untracked");
        let inputs_untracked_2 =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture untracked 2");
        assert_ne!(
            inputs_untracked_2.worktree_digest,
            inputs_untracked_1.worktree_digest
        );

        // 3. Committing changes git_head and invalidates previous stamp via GitHeadMismatch.
        run_git(repo, &["add", "untracked.rs"]);
        run_git(repo, &["commit", "-q", "-m", "add untracked"]);
        let head2 = run_git(repo, &["rev-parse", "HEAD"]);
        assert_ne!(head2, head1);
        let inputs_head2 =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture head2");
        assert_eq!(inputs_head2.git_head, head2);
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &inputs_head2).expect("verify head2"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::GitHeadMismatch { .. })
        ));

        // 4. Rebuilding current_exe at same commit invalidates via CurrentExeDigestMismatch.
        write_counted_worker_freshness_stamp(&bench_exe, &inputs_head2).expect("stamp head2");
        std::fs::write(&current_exe, b"release-bin-v2-rebuilt").expect("rewrite current exe");
        let inputs_new_exe =
            capture_counted_worker_freshness_inputs(repo, &current_exe, COUNTED_WORKER_PROFILE)
                .expect("capture new exe");
        assert!(matches!(
            verify_counted_worker_freshness(&bench_exe, &inputs_new_exe).expect("verify new exe"),
            WorkerFreshnessStatus::Stale(WorkerStaleReason::CurrentExeDigestMismatch { .. })
        ));
    }
}
