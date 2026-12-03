//! Signed, same-commit-only `PhaseCheckpoint` store for stochastic and
//! metrology `T3` phases (`counts-deep`, `perf`, `daemon-soak`, `fuzz-32`,
//! `swarm-dst-proptest`, `constrained-shuffled`; ADR 0135, spec `#4371` /
//! `#4377`).
//!
//! Unlike deterministic functional sub-blocks (which cache across commits in
//! `subblocks.tsv`), stochastic and metrology phases MUST NEVER be reused
//! across commits. Each checkpoint ledger is stored strictly per
//! `(HEAD, host_tag)` at `<records>/t3-checkpoints/<head>--<host_tag>.tsv`,
//! signed line-by-line with HMAC-SHA256 under the host gate key, bound to
//! `(head, tree, full host_fingerprint, mode, phase, at, artifact_digest)`,
//! expired after `MAX_AGE` (24 hours), and optionally persists/restores the
//! phase's JUnit XML snapshot under `target/t3-junit/<phase>/` for `junit-scan`
//! and `triage-from-junit`.
//!
//! Size: single cohesive concern — typed stochastic/metrology `T3` phase
//! checkpoints, HMAC-SHA256 signing and verification, JUnit artifact
//! preservation/restoration, and `xtask gate phase-checkpoint {check,record}`
//! CLI handling.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous and reads host env/fs directly; blocking-fs and env bans target async/product crates (STYLE.md)"
)]

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail, ensure};

use super::host;
use super::plan::{is_valid_commit_sha, past_max_age};
use super::runs::{Key, host_tag, signed_line};
use super::store_fs::{
    collect_regular_files_checked, copy_dir_files_under, current_unix_secs, ensure_real_dir,
    ensure_real_dir_under,
};
use super::subblock_cache::{ArtifactDigest, compute_artifact_digest};
use super::t3::T3Mode;
use crate::environment::Environment;
use crate::{git, output};

/// Directory under `<records>` holding signed same-commit `T3` checkpoints.
pub(crate) const CHECKPOINTS_DIR: &str = "t3-checkpoints";

/// HMAC-SHA256 signing domain prefix for `PhaseCheckpoint` ledger lines.
const SIGNING_DOMAIN_PREFIX: &str = "t3-phase-checkpoint-v1";

/// Record kind tag for `PhaseCheckpoint` TSV lines.
const ENTRY_KIND: &str = "checkpoint";

/// Sentinel for a checkpoint whose phase produced no JUnit XML files.
const NO_ARTIFACT_DIGEST: &str = "-";

const TMP_PREFIX: &str = ".tmp-";

/// Stochastic or metrology `T3` phase eligible ONLY for same-commit
/// `PhaseCheckpoint` resumption (NEVER cross-commit L1 caching; `#4377`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub(crate) enum CheckpointPhase {
    CountsDeep,
    Perf,
    DaemonSoak,
    Fuzz32,
    SwarmDstProptest,
    ConstrainedShuffled,
}

impl CheckpointPhase {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::CountsDeep => "counts-deep",
            Self::Perf => "perf",
            Self::DaemonSoak => "daemon-soak",
            Self::Fuzz32 => "fuzz-32",
            Self::SwarmDstProptest => "swarm-dst-proptest",
            Self::ConstrainedShuffled => "constrained-shuffled",
        }
    }

    pub(crate) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "counts-deep" => Ok(Self::CountsDeep),
            "perf" => Ok(Self::Perf),
            "daemon-soak" => Ok(Self::DaemonSoak),
            "fuzz-32" => Ok(Self::Fuzz32),
            "swarm-dst-proptest" => Ok(Self::SwarmDstProptest),
            "constrained-shuffled" => Ok(Self::ConstrainedShuffled),
            other => bail!(
                "unknown or non-checkpointable T3 phase {other:?}: expected one of counts-deep, perf, daemon-soak, fuzz-32, swarm-dst-proptest, constrained-shuffled"
            ),
        }
    }
}

impl fmt::Display for CheckpointPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One HMAC-SHA256-signed same-commit `T3` phase checkpoint entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PhaseCheckpointEntry {
    pub(crate) head: String,
    pub(crate) tree: String,
    pub(crate) host: String,
    pub(crate) mode: T3Mode,
    pub(crate) phase: CheckpointPhase,
    pub(crate) at: u64,
    pub(crate) artifact_digest: Option<ArtifactDigest>,
}

/// Reason a [`PhaseCheckpointStore::check`] call did not produce a reusable hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointMissReason {
    Bypassed(&'static str),
    DirtyWorktree,
    NotFound,
    Expired,
    HostMismatch,
    TreeMismatch,
    ArtifactMissing,
    ArtifactCorrupt(String),
}

impl CheckpointMissReason {
    pub(crate) fn as_message(&self) -> String {
        match self {
            Self::Bypassed(reason) => (*reason).to_owned(),
            Self::DirtyWorktree => "working tree has uncommitted changes".to_owned(),
            Self::NotFound => {
                "no same-commit checkpoint recorded for (head, host, mode, phase)".to_owned()
            }
            Self::Expired => "checkpoint exceeded MAX_AGE (24h)".to_owned(),
            Self::HostMismatch => {
                "checkpoint host fingerprint does not match current host".to_owned()
            }
            Self::TreeMismatch => {
                "checkpoint tree OID does not match current HEAD^{tree}".to_owned()
            }
            Self::ArtifactMissing => "checkpoint JUnit artifact folder is missing".to_owned(),
            Self::ArtifactCorrupt(detail) => format!("checkpoint JUnit artifact corrupt: {detail}"),
        }
    }
}

/// Outcome of [`PhaseCheckpointStore::check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CheckpointLookup {
    Hit {
        entry: PhaseCheckpointEntry,
        restored_junit_files: usize,
    },
    Miss(CheckpointMissReason),
}

/// Inputs to [`PhaseCheckpointStore::record`].
pub(crate) struct RecordCheckpointInput<'a> {
    pub(crate) head: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) host: &'a str,
    pub(crate) mode: T3Mode,
    pub(crate) phase: CheckpointPhase,
    pub(crate) at: u64,
    pub(crate) no_resume: bool,
    /// Optional `target/t3-junit/<phase>/` folder containing `.xml` files to
    /// snapshot alongside this checkpoint.
    pub(crate) junit_dir: Option<&'a Path>,
}

/// Query parameters for [`PhaseCheckpointStore::check`].
pub(crate) struct CheckCheckpointQuery<'a> {
    pub(crate) head: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) host: &'a str,
    pub(crate) mode: T3Mode,
    pub(crate) phase: CheckpointPhase,
    pub(crate) now: u64,
    pub(crate) no_resume: bool,
    /// Optional destination folder (e.g. `target/t3-junit/<phase>/`) into which
    /// verified JUnit XML files are restored on hit.
    pub(crate) restore_junit_dir: Option<&'a Path>,
}

/// Returns whether `--no-resume` or a truthy `GOODFETCH_GATE_NO_RESUME`
/// environment variable disables resumption.
pub(crate) fn no_resume_enabled(flag: bool, environment: &Environment) -> bool {
    flag || environment.gate_cache.no_resume
}

/// Same-commit signed checkpoint store rooted at `<records>/t3-checkpoints/`.
#[derive(Clone, Debug)]
pub(crate) struct PhaseCheckpointStore {
    records: PathBuf,
}

impl PhaseCheckpointStore {
    pub(crate) fn new(records: PathBuf) -> Self {
        Self { records }
    }

    /// Root directory `<records>/t3-checkpoints`.
    pub(crate) fn store_root(&self) -> PathBuf {
        self.records.join(CHECKPOINTS_DIR)
    }

    /// Per-`(head, host_tag)` signed checkpoint ledger file.
    pub(crate) fn ledger_path(&self, head: &str, host: &str) -> PathBuf {
        self.store_root()
            .join(format!("{head}--{}.tsv", host_tag(host)))
    }

    /// Saved JUnit artifact directory for `(head, host_tag, mode, phase)`.
    pub(crate) fn artifact_dir(
        &self,
        head: &str,
        host: &str,
        mode: T3Mode,
        phase: CheckpointPhase,
    ) -> PathBuf {
        self.store_root()
            .join(format!("{head}--{}", host_tag(host)))
            .join(mode.as_str())
            .join(phase.as_str())
    }

    /// Reads and strictly verifies every HMAC-signed line in the ledger for
    /// `(head, host)`. Returns an empty vector when absent; fails closed with
    /// `Err` on any unsigned, tampered, foreign-signed, or malformed line.
    pub(crate) fn read_ledger(
        &self,
        key: &Key,
        head: &str,
        host: &str,
    ) -> Result<Vec<PhaseCheckpointEntry>> {
        validate_commit_and_host(head, host)?;
        let path = self.ledger_path(head, host);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        parse_ledger(&text, key, head, host).with_context(|| format!("reading {}", path.display()))
    }

    /// Checks whether a verified, unexpired, same-commit, same-host, same-mode
    /// checkpoint holds for `query.phase`. When verified and `restore_junit_dir`
    /// is provided, restores saved JUnit XMLs into `restore_junit_dir`.
    pub(crate) fn check(
        &self,
        key: &Key,
        query: &CheckCheckpointQuery<'_>,
    ) -> Result<CheckpointLookup> {
        if query.no_resume {
            return Ok(CheckpointLookup::Miss(CheckpointMissReason::Bypassed(
                "--no-resume / GOODFETCH_GATE_NO_RESUME bypasses T3 phase checkpoint",
            )));
        }
        validate_commit_and_host(query.head, query.host)?;
        ensure!(
            is_valid_commit_sha(query.tree),
            "invalid tree SHA {:?} for phase checkpoint check",
            query.tree
        );

        let entries = self.read_ledger(key, query.head, query.host)?;
        let mut saw_expired = false;
        let mut saw_host_mismatch = false;
        let mut saw_tree_mismatch = false;

        for entry in entries.into_iter().rev() {
            if entry.mode != query.mode || entry.phase != query.phase {
                continue;
            }
            if entry.head != query.head {
                continue;
            }
            if entry.host != query.host {
                saw_host_mismatch = true;
                continue;
            }
            if entry.tree != query.tree {
                saw_tree_mismatch = true;
                continue;
            }
            if past_max_age(query.now, entry.at) {
                saw_expired = true;
                continue;
            }

            let restored_junit_files = if let Some(expected_digest) = &entry.artifact_digest {
                let dir = self.artifact_dir(&entry.head, &entry.host, entry.mode, entry.phase);
                match std::fs::symlink_metadata(&dir) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(CheckpointLookup::Miss(
                            CheckpointMissReason::ArtifactMissing,
                        ));
                    }
                    Err(error) => {
                        return Ok(CheckpointLookup::Miss(
                            CheckpointMissReason::ArtifactCorrupt(format!(
                                "reading metadata of {}: {error}",
                                dir.display()
                            )),
                        ));
                    }
                    Ok(_) => {}
                }
                let canonical_dir = match ensure_real_dir_under(&self.store_root(), &dir) {
                    Ok(path) => path,
                    Err(error) => {
                        return Ok(CheckpointLookup::Miss(
                            CheckpointMissReason::ArtifactCorrupt(format!("{error:#}")),
                        ));
                    }
                };
                match compute_artifact_digest(&canonical_dir) {
                    Ok(actual) if actual == *expected_digest => {}
                    Ok(actual) => {
                        return Ok(CheckpointLookup::Miss(
                            CheckpointMissReason::ArtifactCorrupt(format!(
                                "artifact_digest mismatch in {}: expected {expected_digest}, got {actual}",
                                dir.display()
                            )),
                        ));
                    }
                    Err(error) => {
                        return Ok(CheckpointLookup::Miss(
                            CheckpointMissReason::ArtifactCorrupt(format!("{error:#}")),
                        ));
                    }
                }
                if let Some(dest) = query.restore_junit_dir {
                    copy_dir_files_under(&self.store_root(), &dir, dest)?
                } else {
                    0
                }
            } else {
                0
            };

            return Ok(CheckpointLookup::Hit {
                entry,
                restored_junit_files,
            });
        }

        if saw_expired {
            Ok(CheckpointLookup::Miss(CheckpointMissReason::Expired))
        } else if saw_tree_mismatch {
            Ok(CheckpointLookup::Miss(CheckpointMissReason::TreeMismatch))
        } else if saw_host_mismatch {
            Ok(CheckpointLookup::Miss(CheckpointMissReason::HostMismatch))
        } else {
            Ok(CheckpointLookup::Miss(CheckpointMissReason::NotFound))
        }
    }

    /// Persists an HMAC-SHA256-signed same-commit checkpoint for a passing
    /// stochastic/metrology `T3` phase, together with any verified JUnit XML
    /// files in `input.junit_dir`.
    pub(crate) fn record(
        &self,
        key: &Key,
        input: &RecordCheckpointInput<'_>,
    ) -> Result<Option<PhaseCheckpointEntry>> {
        if input.no_resume {
            return Ok(None);
        }
        validate_commit_and_host(input.head, input.host)?;
        ensure!(
            is_valid_commit_sha(input.tree),
            "invalid tree SHA {:?} for phase checkpoint record",
            input.tree
        );

        // Fail closed before writing anything if the existing ledger is tampered.
        let _ = self.read_ledger(key, input.head, input.host)?;

        let artifact_digest = if let Some(junit_dir) = input.junit_dir
            && junit_dir.is_dir()
        {
            self.persist_junit_snapshot(input.head, input.host, input.mode, input.phase, junit_dir)?
        } else {
            None
        };

        let entry = PhaseCheckpointEntry {
            head: input.head.to_owned(),
            tree: input.tree.to_owned(),
            host: input.host.to_owned(),
            mode: input.mode,
            phase: input.phase,
            at: input.at,
            artifact_digest,
        };
        std::fs::create_dir_all(self.store_root())
            .with_context(|| format!("creating {}", self.store_root().display()))?;
        let line = render_entry_line(&entry, key);
        output::append(&self.ledger_path(input.head, input.host), &line)?;
        Ok(Some(entry))
    }

    fn persist_junit_snapshot(
        &self,
        head: &str,
        host: &str,
        mode: T3Mode,
        phase: CheckpointPhase,
        src_dir: &Path,
    ) -> Result<Option<ArtifactDigest>> {
        let canonical_src = ensure_real_dir(src_dir)?;
        let mut files = Vec::new();
        collect_regular_files_checked(&canonical_src, &canonical_src, &mut files)?;
        files.retain(|(rel, _)| {
            Path::new(rel)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
        });
        if files.is_empty() {
            return Ok(None);
        }
        files.sort_by(|(a, _), (b, _)| a.cmp(b));

        let dest = self.artifact_dir(head, host, mode, phase);
        let parent = dest
            .parent()
            .context("checkpoint artifact_dir must have parent")?;
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
        let staging = parent.join(format!(
            "{TMP_PREFIX}{}-{}-{}",
            phase.as_str(),
            std::process::id(),
            current_unix_secs()
        ));
        if staging.exists() {
            let _ = std::fs::remove_dir_all(&staging);
        }
        std::fs::create_dir_all(&staging)
            .with_context(|| format!("creating staging dir {}", staging.display()))?;

        let copy_result = (|| -> Result<ArtifactDigest> {
            for (rel, full) in &files {
                let target_file = staging.join(rel);
                if let Some(target_parent) = target_file.parent() {
                    std::fs::create_dir_all(target_parent)
                        .with_context(|| format!("creating {}", target_parent.display()))?;
                }
                std::fs::copy(full, &target_file).with_context(|| {
                    format!("copying {} -> {}", full.display(), target_file.display())
                })?;
            }
            compute_artifact_digest(&staging)
        })();

        let digest = match copy_result {
            Ok(digest) => digest,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(error);
            }
        };

        if dest.exists() {
            std::fs::remove_dir_all(&dest)
                .with_context(|| format!("replacing prior checkpoint {}", dest.display()))?;
        }
        if let Err(error) = std::fs::rename(&staging, &dest) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error).with_context(|| {
                format!(
                    "installing checkpoint artifact {} -> {}",
                    staging.display(),
                    dest.display()
                )
            });
        }
        Ok(Some(digest))
    }
}

fn signing_domain(head: &str, host: &str) -> String {
    format!("{SIGNING_DOMAIN_PREFIX}:{head}--{}", host_tag(host))
}

fn validate_commit_and_host(head: &str, host: &str) -> Result<()> {
    ensure!(
        is_valid_commit_sha(head),
        "invalid commit SHA {head:?} for T3 phase checkpoint"
    );
    ensure!(
        !host.trim().is_empty()
            && !host
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "invalid host fingerprint {host:?} for T3 phase checkpoint"
    );
    Ok(())
}

/// Renders one HMAC-SHA256-signed `PhaseCheckpoint` ledger line.
pub(crate) fn render_entry_line(entry: &PhaseCheckpointEntry, key: &Key) -> String {
    let digest = entry
        .artifact_digest
        .as_ref()
        .map_or(NO_ARTIFACT_DIGEST, ArtifactDigest::as_str);
    let payload = format!(
        "{ENTRY_KIND}\t{}\t{}\t{}\t{}\t{}\t{}\t{digest}",
        entry.head,
        entry.tree,
        entry.host,
        entry.mode.as_str(),
        entry.phase.as_str(),
        entry.at,
    );
    let domain = signing_domain(&entry.head, &entry.host);
    signed_line(&domain, &payload, key)
}

/// Strictly parses and verifies every line of a `PhaseCheckpoint` ledger.
pub(crate) fn parse_ledger(
    text: &str,
    key: &Key,
    expected_head: &str,
    expected_host: &str,
) -> Result<Vec<PhaseCheckpointEntry>> {
    let domain = signing_domain(expected_head, expected_host);
    let mut entries = Vec::new();
    for (idx, raw) in text.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
        let line_no = idx + 1;
        let payload = match raw.rsplit_once('\t') {
            Some((payload, mac)) if key.signed(&domain, payload, mac) => payload,
            _ => bail!(
                "line {line_no} of T3 phase checkpoint ledger for {expected_head} is not signed by this host's gate key"
            ),
        };
        let fields: Vec<&str> = payload.split('\t').collect();
        let [
            kind,
            head,
            tree,
            host,
            mode_str,
            phase_str,
            at_str,
            digest_str,
        ] = fields.as_slice()
        else {
            bail!(
                "line {line_no} of T3 phase checkpoint ledger has {} fields (expected 8)",
                fields.len()
            );
        };
        ensure!(
            *kind == ENTRY_KIND,
            "line {line_no} of T3 phase checkpoint ledger has unexpected kind {kind:?}"
        );
        ensure!(
            *head == expected_head,
            "line {line_no} of T3 phase checkpoint ledger names commit {head} inside ledger for {expected_head}"
        );
        ensure!(
            is_valid_commit_sha(tree),
            "line {line_no} of T3 phase checkpoint ledger has invalid tree SHA {tree:?}"
        );
        validate_commit_and_host(head, host)?;
        let mode = match *mode_str {
            "quiet-window" => T3Mode::QuietWindow,
            "disjoint-cores" => T3Mode::DisjointCores,
            other => {
                bail!("line {line_no} of T3 phase checkpoint ledger has invalid mode {other:?}")
            }
        };
        let phase = CheckpointPhase::parse(phase_str)
            .with_context(|| format!("line {line_no} of T3 phase checkpoint ledger"))?;
        let at: u64 = at_str
            .parse()
            .with_context(|| format!("line {line_no} has invalid timestamp {at_str:?}"))?;
        let artifact_digest = if *digest_str == NO_ARTIFACT_DIGEST {
            None
        } else {
            Some(ArtifactDigest::parse(digest_str).with_context(|| {
                format!("line {line_no} has invalid artifact_digest {digest_str:?}")
            })?)
        };
        entries.push(PhaseCheckpointEntry {
            head: (*head).to_owned(),
            tree: (*tree).to_owned(),
            host: (*host).to_owned(),
            mode,
            phase,
            at,
            artifact_digest,
        });
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// CLI: `xtask gate phase-checkpoint {check, record}`
// ---------------------------------------------------------------------------

/// Subcommands of `xtask gate phase-checkpoint`.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Checks for a valid, unexpired, same-commit signed checkpoint for a
    /// stochastic/metrology `T3` phase and optionally restores its JUnit XMLs.
    Check(CheckArguments),
    /// Records a signed same-commit checkpoint for a passing
    /// stochastic/metrology `T3` phase and snapshots any JUnit XMLs it emitted.
    Record(RecordArguments),
}

/// CLI arguments for `xtask gate phase-checkpoint check`.
#[derive(clap::Args)]
pub(crate) struct CheckArguments {
    /// Shared gate records directory holding `t3-checkpoints/`.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`); defaults to live `git rev-parse --verify HEAD`.
    #[arg(long)]
    head: Option<String>,
    /// `T3` execution mode (`quiet-window` or `disjoint-cores`).
    #[arg(long, value_enum, default_value = "quiet-window")]
    mode: T3Mode,
    /// Stochastic or metrology `T3` phase name.
    #[arg(long, value_enum)]
    phase: CheckpointPhase,
    /// Explicit full 64-hex host fingerprint (computed from host when omitted).
    #[arg(long)]
    host: Option<String>,
    /// Step environment variables (`NAME=value` lines) used when `--host` is omitted.
    #[arg(long, default_value = "")]
    environment: String,
    /// Optional Unix timestamp in seconds (defaults to current wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Bypass checkpoint reuse (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    no_resume: bool,
    /// Optional destination folder (`target/t3-junit/<phase>/`) into which
    /// verified JUnit XML files are restored on hit.
    #[arg(long)]
    restore_junit: Option<PathBuf>,
}

/// CLI arguments for `xtask gate phase-checkpoint record`.
#[derive(clap::Args)]
pub(crate) struct RecordArguments {
    /// Shared gate records directory holding `t3-checkpoints/`.
    #[arg(long)]
    records: PathBuf,
    /// Host gate key; defaults to the host's key outside every worktree.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Commit SHA (`HEAD`); defaults to live `git rev-parse --verify HEAD`.
    #[arg(long)]
    head: Option<String>,
    /// `T3` execution mode (`quiet-window` or `disjoint-cores`).
    #[arg(long, value_enum, default_value = "quiet-window")]
    mode: T3Mode,
    /// Stochastic or metrology `T3` phase name.
    #[arg(long, value_enum)]
    phase: CheckpointPhase,
    /// Explicit full 64-hex host fingerprint (computed from host when omitted).
    #[arg(long)]
    host: Option<String>,
    /// Step environment variables (`NAME=value` lines) used when `--host` is omitted.
    #[arg(long, default_value = "")]
    environment: String,
    /// Optional Unix timestamp in seconds (defaults to current wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Bypass checkpoint recording (`--no-resume` / `GOODFETCH_GATE_NO_RESUME=1`).
    #[arg(long)]
    no_resume: bool,
    /// Optional folder (`target/t3-junit/<phase>/`) holding JUnit XML files to
    /// snapshot alongside this checkpoint.
    #[arg(long)]
    junit_dir: Option<PathBuf>,
}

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

/// Dispatches `xtask gate phase-checkpoint {check, record}`.
pub(crate) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Check(args) => run_check(&args, environment),
        Command::Record(args) => run_record(&args, environment),
    }
}

fn run_check(args: &CheckArguments, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let no_resume = no_resume_enabled(args.no_resume, environment);
    if no_resume {
        output::line(
            "hit=false\nreason=--no-resume / GOODFETCH_GATE_NO_RESUME bypasses T3 phase checkpoint",
        );
        return Ok(ExitCode::SUCCESS);
    }
    let Some((head, tree)) = resolve_clean_head_and_tree(root, args.head.as_deref())? else {
        output::line(&format!(
            "hit=false\nreason={}",
            CheckpointMissReason::DirtyWorktree.as_message()
        ));
        return Ok(ExitCode::SUCCESS);
    };
    let records = environment.path(&args.records);
    let key = super::resolve_key(environment, args.key.as_deref(), true)?;
    let host_fp = resolve_host_fingerprint(environment, args.host.as_deref(), &args.environment)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let restore_dir = args.restore_junit.as_deref().map(|p| environment.path(p));
    let store = PhaseCheckpointStore::new(records);
    match store.check(
        &key,
        &CheckCheckpointQuery {
            head: &head,
            tree: &tree,
            host: &host_fp,
            mode: args.mode,
            phase: args.phase,
            now,
            no_resume,
            restore_junit_dir: restore_dir.as_deref(),
        },
    )? {
        CheckpointLookup::Hit {
            entry,
            restored_junit_files,
        } => {
            output::line(&format!(
                "hit=true\nhead={}\ntree={}\nmode={}\nphase={}\nat={}\nrestored_junit_files={restored_junit_files}",
                entry.head,
                entry.tree,
                entry.mode.as_str(),
                entry.phase.as_str(),
                entry.at,
            ));
        }
        CheckpointLookup::Miss(reason) => {
            output::line(&format!("hit=false\nreason={}", reason.as_message()));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_record(args: &RecordArguments, environment: &Environment) -> Result<ExitCode> {
    let root = environment.root.as_path();
    let no_resume = no_resume_enabled(args.no_resume, environment);
    if no_resume {
        output::line(
            "recorded=false\nreason=--no-resume / GOODFETCH_GATE_NO_RESUME disables checkpoint recording",
        );
        return Ok(ExitCode::SUCCESS);
    }
    let Some((head, tree)) = resolve_clean_head_and_tree(root, args.head.as_deref())? else {
        output::line("recorded=false\nreason=working tree has uncommitted changes");
        return Ok(ExitCode::SUCCESS);
    };
    let records = environment.path(&args.records);
    let key = super::resolve_key(environment, args.key.as_deref(), true)?;
    let host_fp = resolve_host_fingerprint(environment, args.host.as_deref(), &args.environment)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let junit_dir = args.junit_dir.as_deref().map(|p| environment.path(p));
    let store = PhaseCheckpointStore::new(records);
    if let Some(entry) = store.record(
        &key,
        &RecordCheckpointInput {
            head: &head,
            tree: &tree,
            host: &host_fp,
            mode: args.mode,
            phase: args.phase,
            at: now,
            no_resume,
            junit_dir: junit_dir.as_deref(),
        },
    )? {
        let digest = entry
            .artifact_digest
            .as_ref()
            .map_or(NO_ARTIFACT_DIGEST, ArtifactDigest::as_str);
        output::line(&format!(
            "recorded=true\nhead={}\ntree={}\nmode={}\nphase={}\nat={}\nartifact_digest={digest}",
            entry.head,
            entry.tree,
            entry.mode.as_str(),
            entry.phase.as_str(),
            entry.at,
        ));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD_A: &str = "1111111111111111111111111111111111111111";
    const HEAD_B: &str = "2222222222222222222222222222222222222222";
    const TREE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TREE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HOST_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const HOST_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const NOW: u64 = 1_800_000_000;

    fn test_key(dir: &Path, name: &str) -> Key {
        Key::load_or_create(&dir.join(name)).unwrap()
    }

    fn query_base(phase: CheckpointPhase) -> CheckCheckpointQuery<'static> {
        CheckCheckpointQuery {
            head: HEAD_A,
            tree: TREE_A,
            host: HOST_A,
            mode: T3Mode::QuietWindow,
            phase,
            now: NOW + 60,
            no_resume: false,
            restore_junit_dir: None,
        }
    }

    #[test]
    fn phase_checkpoint_is_strictly_same_commit_same_host_same_mode_and_restores_junit() {
        let dir = tempfile::tempdir().unwrap();
        let store = PhaseCheckpointStore::new(dir.path().join("records"));
        let key = test_key(dir.path(), "gate.key");

        let junit_src = dir.path().join("src-junit");
        std::fs::create_dir_all(&junit_src).unwrap();
        std::fs::write(
            junit_src.join("nextest-t3.xml"),
            "<testsuites tests=\"1\" failures=\"0\"><testsuite name=\"soak\"><testcase name=\"soak::ok\"/></testsuite></testsuites>\n",
        )
        .unwrap();

        let recorded = store
            .record(
                &key,
                &RecordCheckpointInput {
                    head: HEAD_A,
                    tree: TREE_A,
                    host: HOST_A,
                    mode: T3Mode::QuietWindow,
                    phase: CheckpointPhase::DaemonSoak,
                    at: NOW,
                    no_resume: false,
                    junit_dir: Some(&junit_src),
                },
            )
            .unwrap()
            .expect("checkpoint recorded");
        assert!(recorded.artifact_digest.is_some());

        // Same (HEAD, tree, host, mode, phase) hits and restores JUnit XMLs.
        let restore_dir = dir.path().join("restored-junit");
        let hit = store
            .check(
                &key,
                &CheckCheckpointQuery {
                    restore_junit_dir: Some(&restore_dir),
                    ..query_base(CheckpointPhase::DaemonSoak)
                },
            )
            .unwrap();
        match hit {
            CheckpointLookup::Hit {
                entry,
                restored_junit_files,
            } => {
                assert_eq!(entry.head, HEAD_A);
                assert_eq!(entry.phase, CheckpointPhase::DaemonSoak);
                assert_eq!(restored_junit_files, 1);
                assert!(restore_dir.join("nextest-t3.xml").is_file());
            }
            other @ CheckpointLookup::Miss(_) => panic!("expected Hit, got {other:?}"),
        }

        let base = query_base(CheckpointPhase::DaemonSoak);
        let miss = |q: CheckCheckpointQuery<'_>| store.check(&key, &q).unwrap();
        assert_eq!(
            miss(CheckCheckpointQuery {
                head: HEAD_B,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::NotFound)
        );
        assert_eq!(
            miss(CheckCheckpointQuery {
                host: HOST_B,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::NotFound)
        );
        assert_eq!(
            miss(CheckCheckpointQuery {
                mode: T3Mode::DisjointCores,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::NotFound)
        );
        assert_eq!(
            miss(CheckCheckpointQuery {
                tree: TREE_B,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::TreeMismatch)
        );
        assert_eq!(
            miss(CheckCheckpointQuery {
                now: NOW + 25 * 3600,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::Expired)
        );
        assert!(matches!(
            miss(CheckCheckpointQuery {
                no_resume: true,
                ..base
            }),
            CheckpointLookup::Miss(CheckpointMissReason::Bypassed(_))
        ));
    }

    #[test]
    fn phase_checkpoint_fails_closed_on_tampered_mac_and_corrupted_junit_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let store = PhaseCheckpointStore::new(dir.path().join("records"));
        let key = test_key(dir.path(), "gate.key");
        let other_key = test_key(dir.path(), "other.key");

        let junit_src = dir.path().join("src-junit");
        std::fs::create_dir_all(&junit_src).unwrap();
        std::fs::write(
            junit_src.join("fuzz.xml"),
            "<testsuites tests=\"1\" failures=\"0\"/>\n",
        )
        .unwrap();

        store
            .record(
                &key,
                &RecordCheckpointInput {
                    head: HEAD_A,
                    tree: TREE_A,
                    host: HOST_A,
                    mode: T3Mode::QuietWindow,
                    phase: CheckpointPhase::Fuzz32,
                    at: NOW,
                    no_resume: false,
                    junit_dir: Some(&junit_src),
                },
            )
            .unwrap();

        let query = query_base(CheckpointPhase::Fuzz32);
        assert!(store.check(&other_key, &query).is_err());

        // Corrupting the saved JUnit XML causes ArtifactCorrupt miss.
        let saved_xml = store
            .artifact_dir(HEAD_A, HOST_A, T3Mode::QuietWindow, CheckpointPhase::Fuzz32)
            .join("fuzz.xml");
        std::fs::write(&saved_xml, "<tampered/>").unwrap();
        assert!(matches!(
            store.check(&key, &query).unwrap(),
            CheckpointLookup::Miss(CheckpointMissReason::ArtifactCorrupt(_))
        ));

        // Tampering with the ledger fails closed on both check and record.
        let ledger = store.ledger_path(HEAD_A, HOST_A);
        let mut raw = std::fs::read_to_string(&ledger).unwrap();
        raw.push_str("checkpoint\tforged\tbadmac\n");
        std::fs::write(&ledger, raw).unwrap();
        assert!(store.check(&key, &query).is_err());
        assert!(
            store
                .record(
                    &key,
                    &RecordCheckpointInput {
                        head: HEAD_A,
                        tree: TREE_A,
                        host: HOST_A,
                        mode: T3Mode::QuietWindow,
                        phase: CheckpointPhase::CountsDeep,
                        at: NOW + 20,
                        no_resume: false,
                        junit_dir: None,
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn phase_checkpoint_rejects_deterministic_phases() {
        for forbidden in [
            "nextest-t3",
            "ts-python",
            "journeys",
            "visual-docs",
            "docker-sinks",
            "conformance",
            "heavy-stress",
            "junit-scan",
        ] {
            assert!(
                CheckpointPhase::parse(forbidden).is_err(),
                "deterministic phase {forbidden} must not be accepted as a stochastic PhaseCheckpoint"
            );
        }
        for allowed in [
            "counts-deep",
            "perf",
            "daemon-soak",
            "fuzz-32",
            "swarm-dst-proptest",
            "constrained-shuffled",
        ] {
            assert_eq!(CheckpointPhase::parse(allowed).unwrap().as_str(), allowed);
        }
    }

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
