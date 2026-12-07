//! Signed Level 1 sub-block ledger (`subblocks.tsv`), content-addressed
//! artifact store, side-fragment restoration, and bounded-disk garbage
//! collection (`xtask gate cache-gc`, ADR 0135, spec `#4371` / `#4373`).
//!
//! Stores per-sub-block evidence (`manifest.json`, `<runner>.xml`, and
//! optional side-fragments `insta-refs.txt`, `test-records/`,
//! `docs-samples-counts/`, and `rustdoc.status.json`) outside every worktree
//! under `<records>/subblocks/<host_tag>/<content_key>/` and pins every
//! artifact tree with a canonical SHA-256 `artifact_digest` signed into
//! `<records>/subblocks.tsv` under HMAC-SHA256 domain `subblock-v1`.
//!
//! Size: single cohesive concern — Level 1 sub-block ledger signing, fail-closed
//! lookup/verification, artifact materialization with side-fragments, and
//! age/size-bounded GC.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Phase B MR3/MR6 wires SubblockStore lookup/record/materialize into dag_exec and t3-run (#4371)"
    )
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::UNIX_EPOCH;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::plan::{Layer, is_valid_commit_sha, past_max_age};
use super::runs::{Key, host_tag, is_valid_host_tag, signed_line};
use super::store_fs::{
    atomic_write_file, collect_regular_files_checked, copy_dir_files, current_unix_secs,
    ensure_real_dir, ensure_real_dir_under, validate_step,
};
use super::subblock_key::{ContentKey, SubblockId};
use crate::environment::Environment;
use crate::junit::{self, Ending, manifest as junit_manifest};
use crate::output;

/// Shared signed Level 1 sub-block ledger file inside the gate records directory.
pub(crate) const LEDGER_FILE: &str = "subblocks.tsv";

/// HMAC-SHA256 signing domain for `subblocks.tsv` lines.
pub(crate) const LEDGER_DOMAIN: &str = "subblock-v1";

/// Record kind tag for Level 1 sub-block entries.
const ENTRY_KIND: &str = "subblock";

/// Directory under `<records>` storing content-addressed sub-block artifacts.
const STORE_DIR: &str = "subblocks";

/// Domain prefix for canonical `artifact_digest` hashing over a cached
/// sub-block directory.
const ARTIFACT_DIGEST_DOMAIN: &[u8] = b"goodfetch-subblock-artifacts-v1\n";

/// Side-fragment filenames and folders stored inside `<artifact_dir>`.
pub(crate) const INSTA_REFS_FILE: &str = "insta-refs.txt";
pub(crate) const TEST_RECORDS_DIR: &str = "test-records";
pub(crate) const DOCS_SAMPLES_COUNTS_DIR: &str = "docs-samples-counts";
pub(crate) const RUSTDOC_STATUS_FILE: &str = "rustdoc.status.json";

const DEFAULT_GC_MAX_AGE_HOURS: u64 = 48;
const DEFAULT_GC_MAX_GIB: u64 = 2;
const GIB: u64 = 1024 * 1024 * 1024;
const TMP_PREFIX: &str = ".tmp-";

/// Validated 64-character lowercase hexadecimal SHA-256 digest of a cached
/// sub-block's artifact directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ArtifactDigest(String);

impl ArtifactDigest {
    /// Parses and validates a 64-character lowercase hex SHA-256 digest.
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        ensure!(
            ContentKey::is_valid(raw),
            "invalid sub-block artifact digest {raw:?}: expected 64 lowercase hexadecimal characters"
        );
        Ok(Self(raw.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ArtifactDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Execution mode governing whether Level 1 cross-commit caching is bypassed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubblockRunMode {
    Standard,
    ForcedFull,
    NoResume,
}

/// Enforcement mode governing whether Level 1 cross-commit caching is bypassed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubblockEnforcement {
    Strict,
    ObserveT2,
    Waived,
}

/// Fail-closed policy governing whether cross-commit Level 1 sub-block entries
/// may be read or written (`#4373`, Blueprint §1.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SubblockCachePolicy {
    pub(crate) run_mode: SubblockRunMode,
    pub(crate) layer: Layer,
    pub(crate) enforcement: SubblockEnforcement,
}

impl SubblockCachePolicy {
    /// Standard policy with no bypass flags active.
    pub(crate) const fn standard(layer: Layer) -> Self {
        Self {
            run_mode: SubblockRunMode::Standard,
            layer,
            enforcement: SubblockEnforcement::Strict,
        }
    }

    /// Constructs a [`SubblockCachePolicy`] from CLI boolean flags.
    pub(crate) const fn from_flags(
        layer: Layer,
        (full, no_resume): (bool, bool),
        (observe_t2, waived): (bool, bool),
    ) -> Self {
        let run_mode = if full {
            SubblockRunMode::ForcedFull
        } else if no_resume {
            SubblockRunMode::NoResume
        } else {
            SubblockRunMode::Standard
        };
        let enforcement = if observe_t2 {
            SubblockEnforcement::ObserveT2
        } else if waived {
            SubblockEnforcement::Waived
        } else {
            SubblockEnforcement::Strict
        };
        Self {
            run_mode,
            layer,
            enforcement,
        }
    }

    /// Returns the reason L1 cache reuse/recording must be bypassed, or `None`
    /// when cross-commit L1 caching is permitted.
    pub(crate) const fn bypass_reason(self) -> Option<&'static str> {
        match self.run_mode {
            SubblockRunMode::ForcedFull => {
                return Some("GOODFETCH_GATE_FULL=1 bypasses Level 1 sub-block cache");
            }
            SubblockRunMode::NoResume => {
                return Some("--no-resume bypasses Level 1 sub-block cache");
            }
            SubblockRunMode::Standard => {}
        }
        if matches!(self.layer, Layer::Release) {
            return Some("Release-suite runs never read or write cross-commit Level 1 cache");
        }
        match self.enforcement {
            SubblockEnforcement::ObserveT2 => {
                Some("--observe-t2 never reads or writes cross-commit Level 1 cache")
            }
            SubblockEnforcement::Waived => {
                Some("waived mode never reads or writes cross-commit Level 1 cache")
            }
            SubblockEnforcement::Strict => None,
        }
    }

    /// Fails closed when recording a reusable cross-commit L1 entry is forbidden.
    pub(crate) fn check_recordable(self) -> Result<()> {
        if let Some(reason) = self.bypass_reason() {
            bail!("refusing to record Level 1 sub-block cache entry: {reason}");
        }
        Ok(())
    }
}

/// One HMAC-SHA256-signed entry in `<records>/subblocks.tsv`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubblockEntry {
    pub(crate) step: String,
    pub(crate) subblock_id: SubblockId,
    pub(crate) content_key: ContentKey,
    pub(crate) host: String,
    pub(crate) origin: String,
    pub(crate) tree: String,
    pub(crate) at: u64,
    pub(crate) by: Layer,
    pub(crate) artifact_digest: ArtifactDigest,
}

/// Persisted status metadata for `rustdoc:<crate>` sub-blocks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RustdocStatus {
    pub(crate) krate: String,
    pub(crate) exit_status: i32,
    #[serde(default)]
    pub(crate) docs_samples_count: Option<usize>,
}

/// Optional side-fragments persisted alongside a sub-block's evidence and
/// pinned by `artifact_digest`.
#[derive(Clone, Debug, Default)]
pub(crate) struct SideFragments {
    /// Path to per-crate filtered `insta-refs.txt`.
    pub(crate) insta_refs: Option<PathBuf>,
    /// Path to per-crate `test-records/` directory holding JSON exercise records.
    pub(crate) test_records_dir: Option<PathBuf>,
    /// Path to `docs-samples-counts/` directory holding `*.json` count reports.
    pub(crate) docs_samples_counts_dir: Option<PathBuf>,
    /// Rustdoc execution summary for `rustdoc:<crate>` sub-blocks.
    pub(crate) rustdoc_status: Option<RustdocStatus>,
}

/// Inputs to [`SubblockStore::record`].
pub(crate) struct RecordInput<'a> {
    pub(crate) step: &'a str,
    pub(crate) subblock_id: &'a SubblockId,
    pub(crate) content_key: &'a ContentKey,
    pub(crate) host: &'a str,
    pub(crate) origin: &'a str,
    pub(crate) tree: &'a str,
    pub(crate) at: u64,
    pub(crate) by: Layer,
    pub(crate) policy: SubblockCachePolicy,
    /// Optional immutable evidence directory (`manifest.json` + `<runner>.xml`).
    pub(crate) evidence_dir: Option<&'a Path>,
    /// Optional side-fragments (`insta-refs.txt`, `test-records/`,
    /// `docs-samples-counts/`, `rustdoc.status.json`).
    pub(crate) side_fragments: &'a SideFragments,
}

/// Reason a [`SubblockStore::lookup`] did not produce a reusable cache hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MissReason {
    Bypassed(&'static str),
    NotFound,
    Expired,
    OtherHost,
    ArtifactMissing,
    ArtifactCorrupt(String),
}

/// Outcome of [`SubblockStore::lookup`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LookupOutcome {
    Hit(SubblockEntry),
    Miss(MissReason),
}

/// Destinations for [`SubblockStore::materialize`].
pub(crate) struct MaterializeTarget<'a> {
    /// Destination directory for `manifest.json`, `<runner>.xml`, and
    /// `rustdoc.status.json` (e.g. `target/gate-evidence/<seq>-<step>-reused-<slug>/`).
    pub(crate) evidence_dir: &'a Path,
    /// Optional destination file path for restored `insta-refs.txt`.
    pub(crate) insta_refs_dest: Option<&'a Path>,
    /// Optional destination directory for restored `test-records/*.json` files.
    pub(crate) test_records_dest: Option<&'a Path>,
    /// Optional destination directory for restored `docs-samples-counts/*.json` files.
    pub(crate) docs_samples_counts_dest: Option<&'a Path>,
    /// Current `GOODFETCH_DOCS_SAMPLES_RUN_ID` to re-stamp onto every restored
    /// `docs-samples-counts/*.json` report upon verified materialization.
    pub(crate) docs_samples_run_id: Option<&'a str>,
}

/// Summary returned by [`SubblockStore::materialize`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MaterializedSubblock {
    pub(crate) entry: SubblockEntry,
    pub(crate) evidence_dir: PathBuf,
    pub(crate) has_manifest: bool,
    pub(crate) restored_insta_refs: bool,
    pub(crate) restored_test_records: usize,
    pub(crate) restored_docs_samples_counts: usize,
    pub(crate) rustdoc_status: Option<RustdocStatus>,
}

/// Bounds for [`SubblockStore::gc`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GcOptions {
    pub(crate) max_age_hours: u64,
    pub(crate) max_bytes: u64,
    pub(crate) now: u64,
}

/// Summary returned by [`SubblockStore::gc`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GcReport {
    pub(crate) evicted_dirs: usize,
    pub(crate) evicted_expired: usize,
    pub(crate) evicted_over_quota: usize,
    pub(crate) freed_bytes: u64,
    pub(crate) remaining_dirs: usize,
    pub(crate) remaining_bytes: u64,
    pub(crate) compacted_entries: Option<usize>,
    pub(crate) compacted_docs_axe_entries: Option<usize>,
    pub(crate) evicted_journal_dirs: usize,
    pub(crate) journal_freed_bytes: u64,
}

/// CLI arguments for `xtask gate cache-gc`.
#[derive(clap::Args)]
pub(crate) struct GcArguments {
    /// Shared gate records directory holding `subblocks.tsv` and `subblocks/`.
    #[arg(long)]
    records: PathBuf,
    /// Optional host gate key used to compact `subblocks.tsv`; defaults to the
    /// host's key outside every worktree when present.
    #[arg(long)]
    key: Option<PathBuf>,
    /// Evict cached sub-block artifact directories older than this many hours.
    #[arg(long, default_value_t = DEFAULT_GC_MAX_AGE_HOURS)]
    max_age_hours: u64,
    /// Maximum total cached sub-block size in GiB before LRU eviction.
    #[arg(long, default_value_t = DEFAULT_GC_MAX_GIB)]
    max_gib: u64,
    /// Exact maximum total cached sub-block size in bytes (overrides `--max-gib`).
    #[arg(long)]
    max_bytes: Option<u64>,
    /// Optional Unix timestamp in seconds (defaults to current wall clock).
    #[arg(long)]
    now: Option<u64>,
}

/// Executes `xtask gate cache-gc`.
pub(crate) fn run_gc(arguments: &GcArguments, environment: &Environment) -> Result<ExitCode> {
    let records = environment.path(&arguments.records);
    let key = match arguments.key.as_deref() {
        Some(path) => Some(super::resolve_key(environment, Some(path), false)?),
        None => super::resolve_key(environment, None, false).ok(),
    };
    let now = arguments.now.unwrap_or_else(current_unix_secs);
    let max_bytes = arguments
        .max_bytes
        .unwrap_or_else(|| arguments.max_gib.saturating_mul(GIB));
    let store = SubblockStore::new(records);
    let report = store.gc(
        key.as_ref(),
        GcOptions {
            max_age_hours: arguments.max_age_hours,
            max_bytes,
            now,
        },
    )?;
    output::line(&format!(
        "evicted_dirs={} evicted_expired={} evicted_over_quota={} freed_bytes={} remaining_dirs={} remaining_bytes={} evicted_journal_dirs={} journal_freed_bytes={}",
        report.evicted_dirs,
        report.evicted_expired,
        report.evicted_over_quota,
        report.freed_bytes,
        report.remaining_dirs,
        report.remaining_bytes,
        report.evicted_journal_dirs,
        report.journal_freed_bytes,
    ));
    Ok(ExitCode::SUCCESS)
}

/// Clamps a recorded unit timestamp to `min(reused sub-block timestamps..., now)`
/// so chained Level 1 reuse can never outlive `MAX_AGE` (Blueprint §1.3).
pub(crate) fn clamp_reused_at(reused_ats: impl IntoIterator<Item = u64>, now: u64) -> u64 {
    reused_ats.into_iter().fold(now, std::cmp::Ord::min)
}

/// Filters `insta-refs.txt` lines to references belonging to `crate_rel_dir`
/// (e.g. `crates/goodfetch-engine`), normalizing each matched line to a
/// repo-relative forward-slash path (`<crate_rel_dir>/...`) so cross-worktree
/// Level 1 cache hits match `_test-unreferenced-snapshots` in any worktree.
pub(crate) fn filter_insta_refs_for_crate(refs_text: &str, crate_rel_dir: &str) -> String {
    let normalized_dir = crate_rel_dir.trim_matches('/').replace('\\', "/");
    if normalized_dir.is_empty() {
        return String::new();
    }
    let rel_prefix = format!("{normalized_dir}/");
    let abs_segment = format!("/{normalized_dir}/");
    let abs_suffix = format!("/{normalized_dir}");
    let mut kept = BTreeSet::new();
    for raw in refs_text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = trimmed.replace('\\', "/");
        if normalized.starts_with(&rel_prefix) || normalized == normalized_dir {
            kept.insert(normalized);
        } else if let Some(offset) = normalized.find(&abs_segment) {
            kept.insert(normalized[offset + 1..].to_owned());
        } else if normalized.ends_with(&abs_suffix) {
            kept.insert(normalized_dir.clone());
        }
    }
    let mut out = String::new();
    for line in kept {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Re-stamps the `run_id` field of a `docs-samples-counts/*.json` payload
/// (supporting both single-entry objects and `{"counts": [...]}` arrays) so
/// `xtask docs-samples check --expected-run-id` stays airtight on materialization.
pub(crate) fn restamp_docs_samples_count_json(raw: &str, run_id: &str) -> Result<String> {
    let mut value: serde_json::Value =
        serde_json::from_str(raw).context("parsing docs-samples-counts JSON")?;
    let object = value
        .as_object_mut()
        .context("docs-samples-counts JSON root must be an object")?;
    if let Some(counts) = object.get_mut("counts") {
        let entries = counts
            .as_array_mut()
            .context("docs-samples-counts `counts` field must be a JSON array")?;
        for entry in entries {
            let entry_obj = entry
                .as_object_mut()
                .context("docs-samples-counts array entry must be a JSON object")?;
            entry_obj.insert(
                "run_id".to_owned(),
                serde_json::Value::String(run_id.to_owned()),
            );
        }
    } else {
        object.insert(
            "run_id".to_owned(),
            serde_json::Value::String(run_id.to_owned()),
        );
    }
    let mut serialized =
        serde_json::to_string_pretty(&value).context("serializing re-stamped docs-samples JSON")?;
    serialized.push('\n');
    Ok(serialized)
}

/// Content-addressed Level 1 sub-block store rooted at `<records>`.
#[derive(Clone, Debug)]
pub(crate) struct SubblockStore {
    records: PathBuf,
}

impl SubblockStore {
    pub(crate) fn new(records: PathBuf) -> Self {
        Self { records }
    }

    /// Path to `<records>/subblocks.tsv`.
    pub(crate) fn ledger_path(&self) -> PathBuf {
        self.records.join(LEDGER_FILE)
    }

    /// Root directory `<records>/subblocks`.
    pub(crate) fn store_root(&self) -> PathBuf {
        self.records.join(STORE_DIR)
    }

    /// Content-addressed artifact directory `<records>/subblocks/<host_tag>/<content_key>`.
    pub(crate) fn artifact_dir(&self, host: &str, content_key: &ContentKey) -> PathBuf {
        self.store_root()
            .join(host_tag(host))
            .join(content_key.as_str())
    }

    /// Reads and verifies every signed entry in `<records>/subblocks.tsv`.
    /// Returns an empty vector when the ledger does not exist yet; fails closed
    /// on any unsigned, tampered, foreign-signed, or malformed line.
    pub(crate) fn read_ledger(&self, key: &Key) -> Result<Vec<SubblockEntry>> {
        let path = self.ledger_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
        };
        parse_ledger(&text, key).with_context(|| format!("reading {}", path.display()))
    }

    /// Looks up a verified, unexpired, same-host Level 1 sub-block hit for
    /// `(step, subblock_id, content_key)`.
    ///
    /// Fails closed with `Err` if `subblocks.tsv` contains any tampered or
    /// foreign-signed line; returns `Ok(LookupOutcome::Miss(MissReason::ArtifactCorrupt(_)))`
    /// if the on-disk cached artifacts fail `artifact_digest` or symlink-escape
    /// verification.
    #[expect(
        clippy::too_many_arguments,
        reason = "lookup takes the key, canonical subblock coordinates, host, clock, and cache policy"
    )]
    pub(crate) fn lookup(
        &self,
        key: &Key,
        step: &str,
        subblock_id: &SubblockId,
        content_key: &ContentKey,
        host: &str,
        now: u64,
        policy: SubblockCachePolicy,
    ) -> Result<LookupOutcome> {
        if let Some(reason) = policy.bypass_reason() {
            return Ok(LookupOutcome::Miss(MissReason::Bypassed(reason)));
        }
        validate_step(step)?;
        validate_host(host)?;

        let entries = self.read_ledger(key)?;
        let mut saw_other_host = false;
        let mut saw_expired = false;

        for entry in entries.into_iter().rev() {
            if entry.step != step
                || entry.subblock_id != *subblock_id
                || entry.content_key != *content_key
            {
                continue;
            }
            if entry.host != host {
                saw_other_host = true;
                continue;
            }
            if past_max_age(now, entry.at) {
                saw_expired = true;
                continue;
            }
            let dir = self.artifact_dir(&entry.host, &entry.content_key);
            match std::fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(LookupOutcome::Miss(MissReason::ArtifactMissing));
                }
                Err(error) => {
                    return Ok(LookupOutcome::Miss(MissReason::ArtifactCorrupt(format!(
                        "reading metadata of {}: {error}",
                        dir.display()
                    ))));
                }
                Ok(_) => {}
            }
            let canonical_dir = match ensure_real_dir_under(&self.store_root(), &dir) {
                Ok(path) => path,
                Err(error) => {
                    return Ok(LookupOutcome::Miss(MissReason::ArtifactCorrupt(format!(
                        "{error:#}"
                    ))));
                }
            };
            match compute_artifact_digest(&canonical_dir) {
                Ok(actual) if actual == entry.artifact_digest => {
                    return Ok(LookupOutcome::Hit(entry));
                }
                Ok(actual) => {
                    return Ok(LookupOutcome::Miss(MissReason::ArtifactCorrupt(format!(
                        "artifact_digest mismatch in {}: expected {}, got {actual}",
                        dir.display(),
                        entry.artifact_digest
                    ))));
                }
                Err(error) => {
                    return Ok(LookupOutcome::Miss(MissReason::ArtifactCorrupt(format!(
                        "{error:#}"
                    ))));
                }
            }
        }

        if saw_expired {
            Ok(LookupOutcome::Miss(MissReason::Expired))
        } else if saw_other_host {
            Ok(LookupOutcome::Miss(MissReason::OtherHost))
        } else {
            Ok(LookupOutcome::Miss(MissReason::NotFound))
        }
    }

    /// Validates, atomically persists, and signs a passing sub-block's evidence
    /// and side-fragments into `<records>/subblocks/<host_tag>/<content_key>/`
    /// and `<records>/subblocks.tsv`.
    pub(crate) fn record(&self, key: &Key, input: &RecordInput<'_>) -> Result<SubblockEntry> {
        input.policy.check_recordable()?;
        validate_step(input.step)?;
        validate_host(input.host)?;
        ensure!(
            is_valid_commit_sha(input.origin),
            "invalid origin commit SHA {:?} for sub-block {}",
            input.origin,
            input.subblock_id
        );
        ensure!(
            is_valid_commit_sha(input.tree),
            "invalid tree SHA {:?} for sub-block {}",
            input.tree,
            input.subblock_id
        );
        ensure!(
            input.evidence_dir.is_some() || input.side_fragments.rustdoc_status.is_some(),
            "refusing to record sub-block {} without evidence_dir or rustdoc_status",
            input.subblock_id
        );

        // Fail closed before writing anything if the existing ledger is tampered.
        let _ = self.read_ledger(key)?;

        // Validate source evidence & rustdoc status before copying into store.
        let validated_manifest = if let Some(ev_dir) = input.evidence_dir {
            let manifest = junit_manifest::read_manifest(ev_dir)?;
            verify_green_evidence(ev_dir, &manifest)?;
            Some(manifest)
        } else {
            None
        };
        if let Some(status) = &input.side_fragments.rustdoc_status {
            ensure!(
                status.exit_status == 0,
                "refusing to cache failing rustdoc sub-block {} (exit_status={})",
                status.krate,
                status.exit_status
            );
        }

        let host_dir = self.store_root().join(host_tag(input.host));
        std::fs::create_dir_all(&host_dir)
            .with_context(|| format!("creating {}", host_dir.display()))?;
        let staging = create_staging_dir(&host_dir)?;
        let stage_result = (|| -> Result<ArtifactDigest> {
            if let (Some(ev_dir), Some(manifest)) = (input.evidence_dir, &validated_manifest) {
                copy_evidence_files(ev_dir, manifest, &staging)?;
            }
            copy_side_fragments_into_staging(input.side_fragments, &staging)?;
            compute_artifact_digest(&staging)
        })();

        let artifact_digest = match stage_result {
            Ok(digest) => digest,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(error);
            }
        };

        let dest = self.artifact_dir(input.host, input.content_key);
        if let Err(error) = install_staging_dir(&staging, &dest, &artifact_digest) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(error);
        }

        let entry = SubblockEntry {
            step: input.step.to_owned(),
            subblock_id: input.subblock_id.clone(),
            content_key: input.content_key.clone(),
            host: input.host.to_owned(),
            origin: input.origin.to_owned(),
            tree: input.tree.to_owned(),
            at: input.at,
            by: input.by,
            artifact_digest,
        };
        std::fs::create_dir_all(&self.records)
            .with_context(|| format!("creating {}", self.records.display()))?;
        let line = render_entry_line(&entry, key);
        output::append(&self.ledger_path(), &line)?;
        Ok(entry)
    }

    /// Verifies the on-disk cached artifact directory against `entry.artifact_digest`
    /// (with symlink-escape enforcement) and materializes `manifest.json`,
    /// `<runner>.xml`, and side-fragments into `target`.
    pub(crate) fn materialize(
        &self,
        entry: &SubblockEntry,
        expected_host: &str,
        now: u64,
        target: &MaterializeTarget<'_>,
    ) -> Result<MaterializedSubblock> {
        ensure!(
            entry.host == expected_host,
            "refusing to materialize sub-block {} from host {} on host {expected_host}",
            entry.subblock_id,
            entry.host
        );
        ensure!(
            !past_max_age(now, entry.at),
            "refusing to materialize expired sub-block {} (at={}, now={now})",
            entry.subblock_id,
            entry.at
        );
        let src_dir = self.artifact_dir(&entry.host, &entry.content_key);
        let canonical_src =
            ensure_real_dir_under(&self.store_root(), &src_dir).with_context(|| {
                format!(
                    "validating cached artifact directory {} for sub-block {}",
                    src_dir.display(),
                    entry.subblock_id
                )
            })?;
        let actual_digest = compute_artifact_digest(&canonical_src)?;
        ensure!(
            actual_digest == entry.artifact_digest,
            "cached artifact_digest mismatch for {} in {}: expected {}, got {actual_digest}",
            entry.subblock_id,
            src_dir.display(),
            entry.artifact_digest
        );

        std::fs::create_dir_all(target.evidence_dir)
            .with_context(|| format!("creating {}", target.evidence_dir.display()))?;

        let mut has_manifest = false;
        if src_dir.join(junit_manifest::MANIFEST_FILE).is_file() {
            let manifest = junit_manifest::read_manifest(&src_dir)?;
            copy_evidence_files(&src_dir, &manifest, target.evidence_dir)?;
            // Re-validate the materialized directory so downstream inventory &
            // ratchet consumers observe a verified immutable evidence folder.
            let _ = junit_manifest::read_manifest(target.evidence_dir)?;
            has_manifest = true;
        }

        let mut restored_insta_refs = false;
        let cached_insta = src_dir.join(INSTA_REFS_FILE);
        if cached_insta.is_file()
            && let Some(dest) = target.insta_refs_dest
        {
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::copy(&cached_insta, dest).with_context(|| {
                format!(
                    "materializing {} -> {}",
                    cached_insta.display(),
                    dest.display()
                )
            })?;
            restored_insta_refs = true;
        }

        let mut restored_test_records = 0_usize;
        let cached_records = src_dir.join(TEST_RECORDS_DIR);
        if cached_records.is_dir()
            && let Some(dest_dir) = target.test_records_dest
        {
            restored_test_records = copy_dir_files(&cached_records, dest_dir)?;
        }

        let mut restored_docs_samples_counts = 0_usize;
        let cached_counts = src_dir.join(DOCS_SAMPLES_COUNTS_DIR);
        if cached_counts.is_dir()
            && let Some(dest_dir) = target.docs_samples_counts_dest
        {
            restored_docs_samples_counts =
                copy_docs_samples_counts(&cached_counts, dest_dir, target.docs_samples_run_id)?;
        }

        let mut rustdoc_status = None;
        let cached_rustdoc = src_dir.join(RUSTDOC_STATUS_FILE);
        if cached_rustdoc.is_file() {
            let raw = std::fs::read_to_string(&cached_rustdoc)
                .with_context(|| format!("reading {}", cached_rustdoc.display()))?;
            let parsed: RustdocStatus = serde_json::from_str(&raw)
                .with_context(|| format!("parsing {}", cached_rustdoc.display()))?;
            std::fs::write(target.evidence_dir.join(RUSTDOC_STATUS_FILE), &raw).with_context(
                || {
                    format!(
                        "writing {}",
                        target.evidence_dir.join(RUSTDOC_STATUS_FILE).display()
                    )
                },
            )?;
            rustdoc_status = Some(parsed);
        }

        Ok(MaterializedSubblock {
            entry: entry.clone(),
            evidence_dir: target.evidence_dir.to_path_buf(),
            has_manifest,
            restored_insta_refs,
            restored_test_records,
            restored_docs_samples_counts,
            rustdoc_status,
        })
    }

    /// Garbage-collects cached sub-block artifact directories exceeding
    /// `max_age_hours` or `max_bytes` (oldest first), removes stale staging
    /// directories, and compacts `subblocks.tsv` when `key` verifies it.
    pub(crate) fn gc(&self, key: Option<&Key>, options: GcOptions) -> Result<GcReport> {
        let mut report = GcReport::default();
        let max_age_secs = options.max_age_hours.saturating_mul(3600);
        let verified_entries = match key {
            Some(k) if self.ledger_path().is_file() => Some(self.read_ledger(k)?),
            _ => None,
        };
        let ledger_timestamps = newest_ledger_timestamps(verified_entries.as_deref());
        let candidates = scan_gc_candidates(&self.store_root(), &ledger_timestamps)?;

        let mut surviving = Vec::new();
        for candidate in candidates {
            if options.now.saturating_sub(candidate.timestamp) > max_age_secs {
                remove_dir_if_exists(&candidate.path)?;
                report.evicted_dirs += 1;
                report.evicted_expired += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(candidate.size_bytes);
            } else {
                surviving.push(candidate);
            }
        }

        surviving.sort_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.path.cmp(&b.path))
        });
        let mut total_bytes: u64 = surviving.iter().map(|c| c.size_bytes).sum();
        let mut kept_slots: BTreeSet<(String, String)> = BTreeSet::new();
        for candidate in surviving {
            if total_bytes > options.max_bytes {
                remove_dir_if_exists(&candidate.path)?;
                total_bytes = total_bytes.saturating_sub(candidate.size_bytes);
                report.evicted_dirs += 1;
                report.evicted_over_quota += 1;
                report.freed_bytes = report.freed_bytes.saturating_add(candidate.size_bytes);
            } else {
                kept_slots.insert((candidate.host_tag, candidate.content_key));
                report.remaining_dirs += 1;
            }
        }
        report.remaining_bytes = total_bytes;

        if let (Some(k), Some(entries)) = (key, verified_entries) {
            report.compacted_entries = Some(compact_ledger(
                &self.ledger_path(),
                k,
                entries,
                &kept_slots,
                options.now,
                max_age_secs,
            )?);
        }

        // Compact `records/docs-axe.tsv` under its companion exclusive lock
        // (fail-closed on tamper, pruning expired > MAX_AGE and superseded
        // entries via atomic write-and-rename, `X-37`, `#4530`).
        if let Some(k) = key {
            report.compacted_docs_axe_entries =
                super::docs_axe::compact_ledger(&self.records, k, options.now)?;
        }

        // Prune expired Level 2 journal commit directories while leaving
        // `<records>/resume-audit.tsv` strictly untouched (`X-36` x `R-9a`).
        let journal_gc = super::journal::gc_journals(&self.records, options.now, max_age_secs)?;
        report.evicted_journal_dirs = journal_gc.evicted_dirs;
        report.journal_freed_bytes = journal_gc.freed_bytes;

        Ok(report)
    }
}

fn newest_ledger_timestamps(entries: Option<&[SubblockEntry]>) -> BTreeMap<(String, String), u64> {
    let mut timestamps: BTreeMap<(String, String), u64> = BTreeMap::new();
    let Some(entries) = entries else {
        return timestamps;
    };
    for entry in entries {
        let slot = (host_tag(&entry.host), entry.content_key.as_str().to_owned());
        timestamps
            .entry(slot)
            .and_modify(|ts| *ts = (*ts).max(entry.at))
            .or_insert(entry.at);
    }
    timestamps
}

fn scan_gc_candidates(
    store_root: &Path,
    ledger_timestamps: &BTreeMap<(String, String), u64>,
) -> Result<Vec<GcCandidate>> {
    let mut candidates = Vec::new();
    if !store_root.is_dir() {
        return Ok(candidates);
    }
    for host_entry in std::fs::read_dir(store_root)
        .with_context(|| format!("reading {}", store_root.display()))?
    {
        let host_entry = host_entry.with_context(|| format!("reading {}", store_root.display()))?;
        let host_path = host_entry.path();
        let Some(h_tag) = host_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !host_path.is_dir() || !is_valid_host_tag(h_tag) {
            continue;
        }
        for item in std::fs::read_dir(&host_path)
            .with_context(|| format!("reading {}", host_path.display()))?
        {
            let item = item.with_context(|| format!("reading {}", host_path.display()))?;
            let path = item.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with(TMP_PREFIX) {
                let _ = std::fs::remove_dir_all(&path);
                continue;
            }
            if !path.is_dir() || !ContentKey::is_valid(name) {
                continue;
            }
            let size_bytes = directory_size_bytes(&path)?;
            let timestamp = ledger_timestamps
                .get(&(h_tag.to_owned(), name.to_owned()))
                .copied()
                .unwrap_or_else(|| path_mtime_secs(&path));
            candidates.push(GcCandidate {
                host_tag: h_tag.to_owned(),
                content_key: name.to_owned(),
                path,
                timestamp,
                size_bytes,
            });
        }
    }
    Ok(candidates)
}

fn compact_ledger(
    ledger_path: &Path,
    key: &Key,
    entries: Vec<SubblockEntry>,
    kept_slots: &BTreeSet<(String, String)>,
    now: u64,
    max_age_secs: u64,
) -> Result<usize> {
    let mut latest: BTreeMap<(String, SubblockId, ContentKey, String), SubblockEntry> =
        BTreeMap::new();
    for entry in entries {
        let slot = (host_tag(&entry.host), entry.content_key.as_str().to_owned());
        if now.saturating_sub(entry.at) <= max_age_secs && kept_slots.contains(&slot) {
            latest.insert(
                (
                    entry.step.clone(),
                    entry.subblock_id.clone(),
                    entry.content_key.clone(),
                    entry.host.clone(),
                ),
                entry,
            );
        }
    }
    let mut rendered = String::new();
    for entry in latest.values() {
        rendered.push_str(&render_entry_line(entry, key));
    }
    atomic_write_file(ledger_path, rendered.as_bytes())?;
    Ok(latest.len())
}

struct GcCandidate {
    host_tag: String,
    content_key: String,
    path: PathBuf,
    timestamp: u64,
    size_bytes: u64,
}

/// Renders one HMAC-SHA256 signed `subblock` line for `subblocks.tsv`.
pub(crate) fn render_entry_line(entry: &SubblockEntry, key: &Key) -> String {
    let mut payload = String::new();
    let _ = write!(
        payload,
        "{ENTRY_KIND}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        entry.step,
        entry.subblock_id,
        entry.content_key,
        entry.host,
        entry.origin,
        entry.tree,
        entry.at,
        entry.by.name(),
        entry.artifact_digest.as_str(),
    );
    signed_line(LEDGER_DOMAIN, &payload, key)
}

/// Parses every signed entry in `subblocks.tsv`, requiring every non-empty
/// line to carry a valid HMAC-SHA256 MAC under `key` and domain `subblock-v1`.
pub(crate) fn parse_ledger(text: &str, key: &Key) -> Result<Vec<SubblockEntry>> {
    let mut entries = Vec::new();
    for (number, signed) in text
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
    {
        let payload = match signed.rsplit_once('\t') {
            Some((payload, mac)) if key.signed(LEDGER_DOMAIN, payload, mac) => payload,
            _ => bail!(
                "line {} of {LEDGER_FILE} is not signed by this host's gate key",
                number + 1
            ),
        };
        let fields: Vec<&str> = payload.split('\t').collect();
        let [
            kind,
            step,
            subblock_id,
            content_key,
            host,
            origin,
            tree,
            at,
            by,
            artifact_digest,
        ] = fields.as_slice()
        else {
            bail!(
                "line {} of {LEDGER_FILE} has unrecognized format: {payload:?}",
                number + 1
            );
        };
        ensure!(
            *kind == ENTRY_KIND,
            "line {} of {LEDGER_FILE} has unknown kind {kind:?}",
            number + 1
        );
        validate_step(step).with_context(|| format!("line {} of {LEDGER_FILE}", number + 1))?;
        let subblock_id = SubblockId::parse(subblock_id)
            .with_context(|| format!("line {} of {LEDGER_FILE}", number + 1))?;
        let content_key = ContentKey::parse(content_key)
            .with_context(|| format!("line {} of {LEDGER_FILE}", number + 1))?;
        validate_host(host).with_context(|| format!("line {} of {LEDGER_FILE}", number + 1))?;
        ensure!(
            is_valid_commit_sha(origin),
            "line {} of {LEDGER_FILE} has invalid origin commit {origin:?}",
            number + 1
        );
        ensure!(
            is_valid_commit_sha(tree),
            "line {} of {LEDGER_FILE} has invalid tree SHA {tree:?}",
            number + 1
        );
        let at: u64 = at.parse().with_context(|| {
            format!(
                "line {} of {LEDGER_FILE} has invalid timestamp {at:?}",
                number + 1
            )
        })?;
        let by = Layer::from_name(by).with_context(|| {
            format!(
                "line {} of {LEDGER_FILE} names unknown layer {by:?}",
                number + 1
            )
        })?;
        let artifact_digest = ArtifactDigest::parse(artifact_digest)
            .with_context(|| format!("line {} of {LEDGER_FILE}", number + 1))?;
        entries.push(SubblockEntry {
            step: (*step).to_owned(),
            subblock_id,
            content_key,
            host: (*host).to_owned(),
            origin: (*origin).to_owned(),
            tree: (*tree).to_owned(),
            at,
            by,
            artifact_digest,
        });
    }
    Ok(entries)
}

/// Computes the canonical SHA-256 `artifact_digest` over every file in `dir`,
/// enforcing canonical symlink-escape guards on `dir` and every entry.
pub(crate) fn compute_artifact_digest(dir: &Path) -> Result<ArtifactDigest> {
    let canonical_base = ensure_real_dir(dir)?;
    let mut files = Vec::new();
    collect_regular_files_checked(&canonical_base, &canonical_base, &mut files)?;
    ensure!(
        !files.is_empty(),
        "cached artifact directory {} holds no files",
        dir.display()
    );
    files.sort_by(|(left, _), (right, _)| left.cmp(right));

    let mut manifest_hasher = Sha256::new();
    manifest_hasher.update(ARTIFACT_DIGEST_DOMAIN);
    for (rel_path, full_path) in files {
        let bytes = std::fs::read(&full_path)
            .with_context(|| format!("reading cached artifact {}", full_path.display()))?;
        let file_sha = format!("{:x}", Sha256::digest(&bytes));
        manifest_hasher.update(b"file\0");
        manifest_hasher.update(rel_path.as_bytes());
        manifest_hasher.update(b"\0");
        manifest_hasher.update(file_sha.as_bytes());
        manifest_hasher.update(b"\n");
    }
    ArtifactDigest::parse(&format!("{:x}", manifest_hasher.finalize()))
}

fn verify_green_evidence(dir: &Path, manifest: &junit_manifest::EvidenceManifest) -> Result<()> {
    ensure!(
        manifest.exit_status == 0,
        "refusing to cache non-green evidence {} (exit_status={})",
        dir.display(),
        manifest.exit_status
    );
    ensure!(
        manifest.non_test_failures.is_empty(),
        "refusing to cache evidence {} with non_test_failures: {:?}",
        dir.display(),
        manifest.non_test_failures
    );
    for runner in &manifest.runners {
        ensure!(
            runner.exit_status == 0,
            "refusing to cache evidence {} with failing runner `{}` (exit_status={})",
            dir.display(),
            runner.runner,
            runner.exit_status
        );
        for rel in &runner.junit_paths {
            let full = dir.join(rel);
            let text = std::fs::read_to_string(&full)
                .with_context(|| format!("reading JUnit XML {}", full.display()))?;
            let cases = junit::test_case_outcomes(&runner.runner, &text)
                .with_context(|| format!("parsing JUnit XML {}", full.display()))?;
            if let Some(failed) = cases.iter().find(|case| case.ending == Ending::Failed) {
                bail!(
                    "refusing to cache evidence {}: JUnit {} contains failing test `{}`",
                    dir.display(),
                    full.display(),
                    failed.test
                );
            }
            let suite_failed = junit::has_suite_level_failure(&text).with_context(|| {
                format!(
                    "checking suite-level failures in JUnit XML {}",
                    full.display()
                )
            })?;
            ensure!(
                !suite_failed,
                "refusing to cache evidence {}: JUnit {} declares suite-level failures or errors",
                dir.display(),
                full.display()
            );
        }
    }
    Ok(())
}

fn copy_evidence_files(
    src_dir: &Path,
    manifest: &junit_manifest::EvidenceManifest,
    dest_dir: &Path,
) -> Result<()> {
    let manifest_src = src_dir.join(junit_manifest::MANIFEST_FILE);
    std::fs::copy(&manifest_src, dest_dir.join(junit_manifest::MANIFEST_FILE)).with_context(
        || {
            format!(
                "copying {} into {}",
                manifest_src.display(),
                dest_dir.display()
            )
        },
    )?;
    for runner in &manifest.runners {
        for rel in &runner.junit_paths {
            validate_safe_rel_path(rel)?;
            let src = src_dir.join(rel);
            let dst = dest_dir.join(rel);
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            std::fs::copy(&src, &dst)
                .with_context(|| format!("copying {} -> {}", src.display(), dst.display()))?;
        }
    }
    Ok(())
}

fn copy_side_fragments_into_staging(fragments: &SideFragments, staging: &Path) -> Result<()> {
    if let Some(insta_src) = &fragments.insta_refs {
        ensure!(
            insta_src.is_file(),
            "insta-refs side-fragment {} does not exist",
            insta_src.display()
        );
        std::fs::copy(insta_src, staging.join(INSTA_REFS_FILE))
            .with_context(|| format!("copying insta-refs {}", insta_src.display()))?;
    }
    if let Some(records_src) = &fragments.test_records_dir {
        ensure!(
            records_src.is_dir(),
            "test-records side-fragment dir {} does not exist",
            records_src.display()
        );
        copy_dir_files(records_src, &staging.join(TEST_RECORDS_DIR))?;
    }
    if let Some(counts_src) = &fragments.docs_samples_counts_dir {
        ensure!(
            counts_src.is_dir(),
            "docs-samples-counts side-fragment dir {} does not exist",
            counts_src.display()
        );
        copy_docs_samples_counts(counts_src, &staging.join(DOCS_SAMPLES_COUNTS_DIR), None)?;
    }
    if let Some(status) = &fragments.rustdoc_status {
        let mut json =
            serde_json::to_string_pretty(status).context("serializing rustdoc.status.json")?;
        json.push('\n');
        std::fs::write(staging.join(RUSTDOC_STATUS_FILE), json)
            .with_context(|| format!("writing {}", staging.join(RUSTDOC_STATUS_FILE).display()))?;
    }
    Ok(())
}

fn copy_docs_samples_counts(
    src_dir: &Path,
    dest_dir: &Path,
    run_id: Option<&str>,
) -> Result<usize> {
    let canonical_src = ensure_real_dir(src_dir)?;
    let mut files = Vec::new();
    collect_regular_files_checked(&canonical_src, &canonical_src, &mut files)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    let json_files: Vec<(String, PathBuf)> = files
        .into_iter()
        .filter(|(rel, _)| {
            Path::new(rel)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    if !json_files.is_empty() {
        std::fs::create_dir_all(dest_dir)
            .with_context(|| format!("creating {}", dest_dir.display()))?;
    }
    for (rel, full) in &json_files {
        let raw =
            std::fs::read_to_string(full).with_context(|| format!("reading {}", full.display()))?;
        let output = if let Some(id) = run_id {
            restamp_docs_samples_count_json(&raw, id)
                .with_context(|| format!("re-stamping {}", full.display()))?
        } else {
            // Validate JSON syntax even when storing raw without re-stamping.
            let _: serde_json::Value = serde_json::from_str(&raw)
                .with_context(|| format!("validating {}", full.display()))?;
            raw
        };
        let dst = dest_dir.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&dst, output).with_context(|| format!("writing {}", dst.display()))?;
    }
    Ok(json_files.len())
}

fn create_staging_dir(parent: &Path) -> Result<PathBuf> {
    let mut nonce = [0_u8; 8];
    getrandom::fill(&mut nonce)
        .map_err(|error| anyhow::anyhow!("generating staging nonce: {error}"))?;
    let mut hex = String::with_capacity(16);
    for byte in nonce {
        let _ = write!(hex, "{byte:02x}");
    }
    let dir = parent.join(format!("{TMP_PREFIX}{}-{hex}", std::process::id()));
    std::fs::create_dir(&dir).with_context(|| format!("creating staging dir {}", dir.display()))?;
    Ok(dir)
}

fn install_staging_dir(staging: &Path, dest: &Path, digest: &ArtifactDigest) -> Result<()> {
    if dest.exists() {
        if let Ok(existing) = compute_artifact_digest(dest)
            && existing == *digest
        {
            let _ = std::fs::remove_dir_all(staging);
            return Ok(());
        }
        let parent = dest
            .parent()
            .context("artifact destination has no parent directory")?;
        let replaced = create_staging_dir(parent)?;
        std::fs::remove_dir(&replaced)
            .with_context(|| format!("clearing swap slot {}", replaced.display()))?;
        std::fs::rename(dest, &replaced).with_context(|| {
            format!(
                "moving existing cached artifact {} -> {}",
                dest.display(),
                replaced.display()
            )
        })?;
        match std::fs::rename(staging, dest) {
            Ok(()) => {
                let _ = std::fs::remove_dir_all(&replaced);
                Ok(())
            }
            Err(error) => {
                let _ = std::fs::rename(&replaced, dest);
                Err(error).with_context(|| {
                    format!(
                        "installing cached artifact {} -> {}",
                        staging.display(),
                        dest.display()
                    )
                })
            }
        }
    } else {
        std::fs::rename(staging, dest).with_context(|| {
            format!(
                "installing cached artifact {} -> {}",
                staging.display(),
                dest.display()
            )
        })
    }
}

fn directory_size_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0_u64;
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("stat {}", path.display()))?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            total = total.saturating_add(directory_size_bytes(&path)?);
        } else if file_type.is_file() {
            let len = entry
                .metadata()
                .with_context(|| format!("metadata {}", path.display()))?
                .len();
            total = total.saturating_add(len);
        }
    }
    Ok(total)
}

fn path_mtime_secs(path: &Path) -> u64 {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

fn validate_host(host: &str) -> Result<()> {
    ensure!(
        !host.is_empty()
            && !host
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace()),
        "invalid host fingerprint {host:?}"
    );
    Ok(())
}

fn validate_safe_rel_path(rel: &str) -> Result<()> {
    let path = Path::new(rel);
    ensure!(!path.is_absolute(), "path must be relative, not {rel:?}");
    for component in path.components() {
        ensure!(
            !matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ),
            "path escapes directory: {rel:?}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::plan::MAX_AGE;

    const ORIGIN: &str = "1111111111111111111111111111111111111111";
    const TREE: &str = "2222222222222222222222222222222222222222";
    const HOST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_HOST: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const NOW: u64 = 1_800_000_000;

    fn test_key() -> Key {
        Key::new(b"test-subblock-cache-hmac-key-0123456789abcdef".to_vec())
    }

    fn content_key(hex_char: char) -> ContentKey {
        ContentKey::parse(&hex_char.to_string().repeat(64)).unwrap()
    }

    fn write_passing_evidence(dir: &Path, krate: &str, test_name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0" errors="0">
  <testsuite name="{krate}::it" tests="1" failures="0">
    <testcase classname="{krate}::it" name="{test_name}" time="0.05"/>
  </testsuite>
</testsuites>
"#
        );
        std::fs::write(dir.join("nextest.xml"), xml).unwrap();
        let manifest = format!(
            r#"{{"schema_version":1,"invocation_id":"001-t2-suite-{krate}","step":"t2-suite","chunk":"{krate}","exit_status":0,"runners":[{{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}}],"non_test_failures":[]}}"#
        );
        std::fs::write(dir.join(junit_manifest::MANIFEST_FILE), manifest).unwrap();
    }

    fn build_full_side_fragments(tmp: &Path) -> SideFragments {
        let insta_src = tmp.join("insta.txt");
        let filtered = filter_insta_refs_for_crate(
            "/repo/crates/goodfetch-engine/src/snapshots/a.snap\n\
             /repo/crates/goodfetch-page/src/snapshots/b.snap\n\
             crates/goodfetch-engine/tests/snapshots/c.snap\n",
            "crates/goodfetch-engine",
        );
        std::fs::write(&insta_src, &filtered).unwrap();

        let records_src = tmp.join("src-test-records");
        std::fs::create_dir_all(&records_src).unwrap();
        std::fs::write(records_src.join("engine.json"), r#"{"feature":"F-1"}"#).unwrap();

        let counts_src = tmp.join("src-docs-counts");
        std::fs::create_dir_all(&counts_src).unwrap();
        std::fs::write(
            counts_src.join("rustdoc-collie.json"),
            r#"{"runner":"rustdoc","product":"collie","count":7,"run_id":"old-run-1"}"#,
        )
        .unwrap();

        SideFragments {
            insta_refs: Some(insta_src),
            test_records_dir: Some(records_src),
            docs_samples_counts_dir: Some(counts_src),
            rustdoc_status: Some(RustdocStatus {
                krate: "goodfetch-engine".to_owned(),
                exit_status: 0,
                docs_samples_count: Some(7),
            }),
        }
    }

    #[test]
    fn record_lookup_and_materialize_with_all_side_fragments_and_run_id_restamp() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let src_ev = tmp.path().join("src-ev");
        write_passing_evidence(&src_ev, "goodfetch-engine", "smoke::works");

        let subblock_id = SubblockId::parse("nextest:goodfetch-engine").unwrap();
        let ckey = content_key('a');
        let fragments = build_full_side_fragments(tmp.path());
        let policy = SubblockCachePolicy::standard(Layer::Merge);

        let recorded = store
            .record(
                &key,
                &RecordInput {
                    step: "pre-merge",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy,
                    evidence_dir: Some(&src_ev),
                    side_fragments: &fragments,
                },
            )
            .unwrap();

        let outcome = store
            .lookup(
                &key,
                "pre-merge",
                &subblock_id,
                &ckey,
                HOST,
                NOW + 60,
                policy,
            )
            .unwrap();
        assert_eq!(outcome, LookupOutcome::Hit(recorded.clone()));

        let dest_ev = tmp.path().join("dest-ev");
        let dest_insta = tmp.path().join("dest-insta/refs.txt");
        let dest_records = tmp.path().join("dest-records");
        let dest_counts = tmp.path().join("dest-counts");
        let mat = store
            .materialize(
                &recorded,
                HOST,
                NOW + 60,
                &MaterializeTarget {
                    evidence_dir: &dest_ev,
                    insta_refs_dest: Some(&dest_insta),
                    test_records_dest: Some(&dest_records),
                    docs_samples_counts_dest: Some(&dest_counts),
                    docs_samples_run_id: Some("new-run-42"),
                },
            )
            .unwrap();

        assert!(mat.has_manifest && mat.restored_insta_refs);
        assert_eq!(mat.restored_test_records, 1);
        assert_eq!(mat.restored_docs_samples_counts, 1);
        assert_eq!(
            mat.rustdoc_status
                .as_ref()
                .and_then(|s| s.docs_samples_count),
            Some(7)
        );
        assert!(junit_manifest::read_manifest(&dest_ev).is_ok());
        let restored_insta = std::fs::read_to_string(&dest_insta).unwrap();
        assert!(restored_insta.contains("goodfetch-engine") && !restored_insta.contains("page"));
        assert_eq!(
            std::fs::read_to_string(dest_records.join("engine.json")).unwrap(),
            r#"{"feature":"F-1"}"#
        );
        let restored_count: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dest_counts.join("rustdoc-collie.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(restored_count["run_id"], "new-run-42");
        assert_eq!(restored_count["count"], 7);
    }

    #[test]
    fn tampered_mac_fails_closed_on_lookup_and_record() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let src_ev = tmp.path().join("src-ev");
        write_passing_evidence(&src_ev, "goodfetch-engine", "unit::ok");
        let subblock_id = SubblockId::parse("nextest:goodfetch-engine").unwrap();
        let ckey = content_key('1');

        store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy: SubblockCachePolicy::standard(Layer::Merge),
                    evidence_dir: Some(&src_ev),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        // Flip one byte in the trailing MAC.
        let ledger = store.ledger_path();
        let mut raw = std::fs::read_to_string(&ledger).unwrap();
        let replacement = if raw.ends_with("0\n") { "1\n" } else { "0\n" };
        raw.truncate(raw.len() - 2);
        raw.push_str(replacement);
        std::fs::write(&ledger, raw).unwrap();

        let err = store
            .lookup(
                &key,
                "t2-suite",
                &subblock_id,
                &ckey,
                HOST,
                NOW + 10,
                SubblockCachePolicy::standard(Layer::Merge),
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("not signed by this host's gate key"),
            "{err:#}"
        );

        // Recording onto a tampered ledger also fails closed.
        assert!(
            store
                .record(
                    &key,
                    &RecordInput {
                        step: "t2-suite",
                        subblock_id: &subblock_id,
                        content_key: &content_key('2'),
                        host: HOST,
                        origin: ORIGIN,
                        tree: TREE,
                        at: NOW + 10,
                        by: Layer::Merge,
                        policy: SubblockCachePolicy::standard(Layer::Merge),
                        evidence_dir: Some(&src_ev),
                        side_fragments: &SideFragments::default(),
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn modified_cached_xml_turns_lookup_into_corrupt_miss_and_blocks_materialize() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let src_ev = tmp.path().join("src-ev");
        write_passing_evidence(&src_ev, "goodfetch-page", "unit::ok");
        let subblock_id = SubblockId::parse("nextest:goodfetch-page").unwrap();
        let ckey = content_key('3');

        let entry = store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy: SubblockCachePolicy::standard(Layer::Merge),
                    evidence_dir: Some(&src_ev),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        // Tamper with cached XML on disk.
        let cached_xml = store.artifact_dir(HOST, &ckey).join("nextest.xml");
        let mut text = std::fs::read_to_string(&cached_xml).unwrap();
        text.push_str("<!-- tampered -->");
        std::fs::write(&cached_xml, text).unwrap();

        let lookup = store
            .lookup(
                &key,
                "t2-suite",
                &subblock_id,
                &ckey,
                HOST,
                NOW + 5,
                SubblockCachePolicy::standard(Layer::Merge),
            )
            .unwrap();
        assert!(
            matches!(lookup, LookupOutcome::Miss(MissReason::ArtifactCorrupt(ref msg)) if msg.contains("artifact_digest mismatch")),
            "expected ArtifactCorrupt miss, got {lookup:?}"
        );

        let err = store
            .materialize(
                &entry,
                HOST,
                NOW + 5,
                &MaterializeTarget {
                    evidence_dir: &tmp.path().join("out"),
                    insta_refs_dest: None,
                    test_records_dest: None,
                    docs_samples_counts_dest: None,
                    docs_samples_run_id: None,
                },
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("artifact_digest mismatch"),
            "{err:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_inside_cached_artifact_dir_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let src_ev = tmp.path().join("src-ev");
        write_passing_evidence(&src_ev, "goodfetch-page", "unit::ok");
        let subblock_id = SubblockId::parse("nextest:goodfetch-page").unwrap();
        let ckey = content_key('4');

        let entry = store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy: SubblockCachePolicy::standard(Layer::Merge),
                    evidence_dir: Some(&src_ev),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        let outside = tmp.path().join("outside-secret.txt");
        std::fs::write(&outside, "secret").unwrap();
        std::os::unix::fs::symlink(&outside, store.artifact_dir(HOST, &ckey).join("escape.txt"))
            .unwrap();

        let lookup = store
            .lookup(
                &key,
                "t2-suite",
                &subblock_id,
                &ckey,
                HOST,
                NOW + 5,
                SubblockCachePolicy::standard(Layer::Merge),
            )
            .unwrap();
        assert!(
            matches!(lookup, LookupOutcome::Miss(MissReason::ArtifactCorrupt(ref msg)) if msg.contains("escapes")),
            "expected symlink escape corrupt miss, got {lookup:?}"
        );

        let err = store
            .materialize(
                &entry,
                HOST,
                NOW + 5,
                &MaterializeTarget {
                    evidence_dir: &tmp.path().join("out"),
                    insta_refs_dest: None,
                    test_records_dest: None,
                    docs_samples_counts_dest: None,
                    docs_samples_run_id: None,
                },
            )
            .unwrap_err();
        assert!(format!("{err:#}").contains("escapes"), "{err:#}");
    }

    #[test]
    fn expired_other_host_and_bypass_policies_are_enforced_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let src_ev = tmp.path().join("src-ev");
        write_passing_evidence(&src_ev, "goodfetch-engine", "unit::ok");
        let subblock_id = SubblockId::parse("nextest:goodfetch-engine").unwrap();
        let ckey = content_key('5');

        let bad_policies = [
            SubblockCachePolicy::from_flags(Layer::Merge, (false, false), (true, false)),
            SubblockCachePolicy::from_flags(Layer::Merge, (false, false), (false, true)),
            SubblockCachePolicy::standard(Layer::Release),
            SubblockCachePolicy::from_flags(Layer::Merge, (true, false), (false, false)),
            SubblockCachePolicy::from_flags(Layer::Merge, (false, true), (false, false)),
        ];
        for policy in bad_policies {
            let input = RecordInput {
                step: "t2-suite",
                subblock_id: &subblock_id,
                content_key: &ckey,
                host: HOST,
                origin: ORIGIN,
                tree: TREE,
                at: NOW,
                by: policy.layer,
                policy,
                evidence_dir: Some(&src_ev),
                side_fragments: &SideFragments::default(),
            };
            assert!(store.record(&key, &input).is_err());
            let out = store
                .lookup(&key, "t2-suite", &subblock_id, &ckey, HOST, NOW, policy)
                .unwrap();
            assert!(matches!(out, LookupOutcome::Miss(MissReason::Bypassed(_))));
        }

        let standard = SubblockCachePolicy::standard(Layer::Merge);
        store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy: standard,
                    evidence_dir: Some(&src_ev),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        assert_eq!(
            store
                .lookup(
                    &key,
                    "t2-suite",
                    &subblock_id,
                    &ckey,
                    HOST,
                    NOW + MAX_AGE + 1,
                    standard,
                )
                .unwrap(),
            LookupOutcome::Miss(MissReason::Expired)
        );
        assert_eq!(
            store
                .lookup(
                    &key,
                    "t2-suite",
                    &subblock_id,
                    &ckey,
                    OTHER_HOST,
                    NOW + 10,
                    standard
                )
                .unwrap(),
            LookupOutcome::Miss(MissReason::OtherHost)
        );
        assert_eq!(clamp_reused_at([NOW - 300, NOW - 100], NOW), NOW - 300);
        assert_eq!(clamp_reused_at([NOW + 50], NOW), NOW);
    }

    #[test]
    fn gc_evicts_expired_and_over_quota_oldest_first_and_compacts_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();

        let make_ev = |name: &str, pad_bytes: usize| {
            let dir = tmp.path().join(name);
            write_passing_evidence(&dir, name, "unit::ok");
            let pad = "a".repeat(pad_bytes);
            let xml_path = dir.join("nextest.xml");
            let mut xml = std::fs::read_to_string(&xml_path).unwrap();
            let _ = writeln!(xml, "<!-- {pad} -->");
            std::fs::write(&xml_path, xml).unwrap();
            dir
        };

        let expired_dir = make_ev("crate-expired", 200);
        let old_dir = make_ev("crate-old", 1000);
        let fresh_dir = make_ev("crate-fresh", 1000);

        let k_exp = content_key('a');
        let k_old = content_key('b');
        let k_new = content_key('c');

        for (id, ckey, ev_dir, at) in [
            (
                "nextest:crate-expired",
                &k_exp,
                &expired_dir,
                NOW - 50 * 3600,
            ),
            ("nextest:crate-old", &k_old, &old_dir, NOW - 10 * 3600),
            ("nextest:crate-fresh", &k_new, &fresh_dir, NOW - 3600),
        ] {
            store
                .record(
                    &key,
                    &RecordInput {
                        step: "t2-suite",
                        subblock_id: &SubblockId::parse(id).unwrap(),
                        content_key: ckey,
                        host: HOST,
                        origin: ORIGIN,
                        tree: TREE,
                        at,
                        by: Layer::Merge,
                        policy: SubblockCachePolicy::standard(Layer::Merge),
                        evidence_dir: Some(ev_dir),
                        side_fragments: &SideFragments::default(),
                    },
                )
                .unwrap();
        }

        let fresh_size = directory_size_bytes(&store.artifact_dir(HOST, &k_new)).unwrap();
        let report = store
            .gc(
                Some(&key),
                GcOptions {
                    max_age_hours: 48,
                    // Allow fresh_dir to survive, force old_dir to be evicted over quota.
                    max_bytes: fresh_size + 50,
                    now: NOW,
                },
            )
            .unwrap();

        assert_eq!(report.evicted_expired, 1);
        assert_eq!(report.evicted_over_quota, 1);
        assert_eq!(report.evicted_dirs, 2);
        assert_eq!(report.remaining_dirs, 1);
        assert_eq!(report.remaining_bytes, fresh_size);
        assert_eq!(report.compacted_entries, Some(1));

        assert!(!store.artifact_dir(HOST, &k_exp).exists());
        assert!(!store.artifact_dir(HOST, &k_old).exists());
        assert!(store.artifact_dir(HOST, &k_new).exists());

        let remaining_entries = store.read_ledger(&key).unwrap();
        assert_eq!(remaining_entries.len(), 1);
        assert_eq!(remaining_entries[0].content_key, k_new);
    }

    #[test]
    fn filter_insta_refs_normalizes_worktree_absolute_paths_to_repo_relative() {
        let raw = "\
            /wt-a/crates/goodfetch-engine/src/snapshots/a.snap\n\
            /wt-b/crates/goodfetch-engine/src/snapshots/a.snap\n\
            C:\\wt-c\\crates\\goodfetch-engine\\tests\\snapshots\\b.snap\n\
            crates/goodfetch-engine/src/snapshots/c.snap\n\
            /wt-a/crates/goodfetch-page/src/snapshots/other.snap\n";
        let filtered = filter_insta_refs_for_crate(raw, "crates/goodfetch-engine");
        assert_eq!(
            filtered,
            "\
crates/goodfetch-engine/src/snapshots/a.snap\n\
crates/goodfetch-engine/src/snapshots/c.snap\n\
crates/goodfetch-engine/tests/snapshots/b.snap\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_artifact_root_dir_is_rejected_on_digest_lookup_and_materialize() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let ev_dir = tmp.path().join("ev");
        write_passing_evidence(&ev_dir, "goodfetch-engine", "unit::ok");
        let subblock_id = SubblockId::parse("nextest:goodfetch-engine").unwrap();
        let ckey = content_key('d');
        let policy = SubblockCachePolicy::standard(Layer::Merge);
        let entry = store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &subblock_id,
                    content_key: &ckey,
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy,
                    evidence_dir: Some(&ev_dir),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        // Replace cached artifact directory with a symlink to an external directory
        // holding the exact same files (same digest if followed blindly).
        let external = tmp.path().join("external-artifact");
        let cached_dir = store.artifact_dir(HOST, &ckey);
        std::fs::rename(&cached_dir, &external).unwrap();
        std::os::unix::fs::symlink(&external, &cached_dir).unwrap();

        assert!(
            compute_artifact_digest(&cached_dir).is_err(),
            "compute_artifact_digest must reject symlinked root directory"
        );
        let outcome = store
            .lookup(
                &key,
                "t2-suite",
                &subblock_id,
                &ckey,
                HOST,
                NOW + 10,
                policy,
            )
            .unwrap();
        assert!(
            matches!(outcome, LookupOutcome::Miss(MissReason::ArtifactCorrupt(_))),
            "lookup must report ArtifactCorrupt on symlinked root dir, got {outcome:?}"
        );
        let mat_err = store
            .materialize(
                &entry,
                HOST,
                NOW + 10,
                &MaterializeTarget {
                    evidence_dir: &tmp.path().join("mat"),
                    insta_refs_dest: None,
                    test_records_dest: None,
                    docs_samples_counts_dest: None,
                    docs_samples_run_id: None,
                },
            )
            .unwrap_err();
        assert!(
            format!("{mat_err:#}").contains("symlink"),
            "materialize must reject symlinked root dir, got: {mat_err:#}"
        );
    }

    #[test]
    fn gc_fails_closed_on_tampered_ledger() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        let ev_dir = tmp.path().join("ev");
        write_passing_evidence(&ev_dir, "goodfetch-engine", "unit::ok");
        store
            .record(
                &key,
                &RecordInput {
                    step: "t2-suite",
                    subblock_id: &SubblockId::parse("nextest:goodfetch-engine").unwrap(),
                    content_key: &content_key('e'),
                    host: HOST,
                    origin: ORIGIN,
                    tree: TREE,
                    at: NOW,
                    by: Layer::Merge,
                    policy: SubblockCachePolicy::standard(Layer::Merge),
                    evidence_dir: Some(&ev_dir),
                    side_fragments: &SideFragments::default(),
                },
            )
            .unwrap();

        let mut raw = std::fs::read_to_string(store.ledger_path()).unwrap();
        raw.push_str("tampered\tline\n");
        std::fs::write(store.ledger_path(), raw).unwrap();

        let err = store
            .gc(
                Some(&key),
                GcOptions {
                    max_age_hours: 48,
                    max_bytes: u64::MAX,
                    now: NOW,
                },
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("subblocks.tsv")
                || format!("{err:#}").contains("signature"),
            "gc must fail closed on tampered ledger, got: {err:#}"
        );
    }

    #[test]
    fn install_staging_dir_rolls_back_dest_when_staging_rename_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("keep.txt"), "original-content").unwrap();

        let missing_staging = tmp.path().join("nonexistent-staging");
        let other_digest = ArtifactDigest::parse(&"f".repeat(64)).unwrap();

        let err = install_staging_dir(&missing_staging, &dest, &other_digest).unwrap_err();
        assert!(format!("{err:#}").contains("installing cached artifact"));
        assert_eq!(
            std::fs::read_to_string(dest.join("keep.txt")).unwrap(),
            "original-content",
            "existing dest must be restored when staging rename fails"
        );
    }

    #[test]
    fn verify_green_evidence_rejects_suite_level_failures_with_zero_cases_and_exit_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let store = SubblockStore::new(tmp.path().join("records"));
        let key = test_key();
        for (label, xml) in [
            (
                "failures",
                r#"<testsuites tests="0" failures="1" errors="0"><testsuite name="s" tests="0" failures="1" errors="0"/></testsuites>"#,
            ),
            (
                "errors",
                r#"<testsuites tests="0" failures="0" errors="1"><testsuite name="s" tests="0" failures="0" errors="1"/></testsuites>"#,
            ),
        ] {
            let ev_dir = tmp.path().join(format!("ev-{label}"));
            std::fs::create_dir_all(&ev_dir).unwrap();
            std::fs::write(ev_dir.join("pytest.xml"), xml).unwrap();
            let manifest = junit_manifest::EvidenceManifest {
                schema_version: junit_manifest::MANIFEST_SCHEMA_VERSION,
                invocation_id: format!("inv-{label}"),
                step: "t2-suite".to_owned(),
                chunk: None,
                exit_status: 0,
                runners: vec![junit_manifest::RunnerEvidence {
                    runner: "pytest".to_owned(),
                    exit_status: 0,
                    junit_paths: vec!["pytest.xml".to_owned()],
                }],
                phases: Vec::new(),
                non_test_failures: Vec::new(),
            };
            std::fs::write(
                ev_dir.join(junit_manifest::MANIFEST_FILE),
                serde_json::to_string_pretty(&manifest).unwrap(),
            )
            .unwrap();
            let err = store
                .record(
                    &key,
                    &RecordInput {
                        step: "t2-suite",
                        subblock_id: &SubblockId::parse("pytest:sdks/python/collie").unwrap(),
                        content_key: &content_key('7'),
                        host: HOST,
                        origin: ORIGIN,
                        tree: TREE,
                        at: NOW,
                        by: Layer::Merge,
                        policy: SubblockCachePolicy::standard(Layer::Merge),
                        evidence_dir: Some(&ev_dir),
                        side_fragments: &SideFragments::default(),
                    },
                )
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("suite-level"),
                "verify_green_evidence must refuse {label}-bearing empty suite, got: {err:#}"
            );
        }
    }

    #[test]
    fn gc_prunes_expired_journal_dirs_removes_empty_host_dirs_and_preserves_resume_audit() {
        use crate::gate::journal::{
            AttemptOutcomeSource, AttemptSideFragments, JOURNALS_DIR, JournalKey, JournalRunner,
            JournalStore, RESUME_AUDIT_FILE, RecordAttemptInput, ResumeAuditEntry,
            append_resume_audit,
        };

        let tmp = tempfile::tempdir().unwrap();
        let records = tmp.path().join("records");
        let store = SubblockStore::new(records.clone());
        let jstore = JournalStore::new(records.clone());
        let key = test_key();
        let xml_path = tmp.path().join("ok.xml");
        std::fs::write(
            &xml_path,
            r#"<testsuites tests="1" failures="0"><testsuite name="crate::it" tests="1" failures="0"><testcase classname="crate::it" name="ok" time="0.01"/></testsuite></testsuites>"#,
        )
        .unwrap();

        let old_head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fresh_head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mk_id = |head, host, sub| {
            JournalKey::new(head, host, "t2-suite", SubblockId::parse(sub).unwrap()).unwrap()
        };
        let old_id = mk_id(old_head, HOST, "nextest:crate-old");
        let fresh_id = mk_id(fresh_head, HOST, "nextest:crate-fresh");
        let other_old_id = mk_id(
            old_head,
            "other-host-fingerprint-0123456789",
            "nextest:crate-other",
        );

        for (id, ckey, at) in [
            (&old_id, content_key('1'), NOW - 49 * 3600),
            (&fresh_id, content_key('2'), NOW - 10 * 3600),
            (&other_old_id, content_key('3'), NOW - 60 * 3600),
        ] {
            let input = RecordAttemptInput {
                id,
                content_key: &ckey,
                tree: TREE,
                order_seed: None,
                runner: JournalRunner::Nextest,
                exit_status: 0,
                interrupted: false,
                source: AttemptOutcomeSource::JunitFile(&xml_path),
                side_fragments: AttemptSideFragments::default(),
                at,
            };
            jstore.record_attempt(&key, &input).unwrap();
        }

        append_resume_audit(
            &records,
            &key,
            &[ResumeAuditEntry {
                head: old_head.to_owned(),
                host: HOST.to_owned(),
                step: "t2-suite".to_owned(),
                subblock_id: "nextest:crate-old".to_owned(),
                runner: JournalRunner::Nextest,
                test_id: "crate::it ok".to_owned(),
                content_key: content_key('1').as_str().to_owned(),
                prev_attempt: 1,
                curr_attempt: 2,
                at: NOW - 72 * 3600,
            }],
        )
        .unwrap();
        let audit_before = std::fs::read_to_string(records.join(RESUME_AUDIT_FILE)).unwrap();

        let opts = GcOptions {
            max_age_hours: 48,
            max_bytes: u64::MAX,
            now: NOW,
        };
        let report = store.gc(Some(&key), opts).unwrap();
        assert_eq!(report.evicted_journal_dirs, 2);
        assert!(report.journal_freed_bytes > 0);
        assert!(!jstore.journal_path(&old_id).parent().unwrap().exists());
        assert!(jstore.journal_path(&fresh_id).is_file());
        assert!(
            !records
                .join(JOURNALS_DIR)
                .join(&other_old_id.host_tag)
                .exists()
        );
        assert_eq!(
            audit_before,
            std::fs::read_to_string(records.join(RESUME_AUDIT_FILE)).unwrap(),
            "resume-audit.tsv must never be truncated or deleted by 48h journal GC"
        );
    }

    #[test]
    fn gc_compacts_docs_axe_ledger_and_fails_closed_on_tampered_docs_axe_ledger() {
        use crate::gate::docs_axe::{
            LedgerEntry, PageEntry, SiteEntry, append_page_entries, append_site_entry, ledger_file,
            read_ledger_entries, verify_signed_entry,
        };

        let tmp = tempfile::tempdir().unwrap();
        let records = tmp.path().join("records");
        let store = SubblockStore::new(records.clone());
        let key = test_key();

        let expired_site = SiteEntry {
            content_key: "1".repeat(64),
            host: HOST.to_owned(),
            origin: ORIGIN.to_owned(),
            tree: TREE.to_owned(),
            at: NOW - MAX_AGE - 10,
            by: Layer::Merge,
        };
        let superseded_site = SiteEntry {
            content_key: "2".repeat(64),
            host: HOST.to_owned(),
            origin: ORIGIN.to_owned(),
            tree: TREE.to_owned(),
            at: NOW - 3600,
            by: Layer::Merge,
        };
        let fresh_site = SiteEntry {
            content_key: "2".repeat(64),
            host: HOST.to_owned(),
            origin: "3333333333333333333333333333333333333333".to_owned(),
            tree: TREE.to_owned(),
            at: NOW - 60,
            by: Layer::Merge,
        };
        let expired_page = PageEntry {
            page_id: "/collie/expired".to_owned(),
            audit_key: "4".repeat(64),
            host: HOST.to_owned(),
            origin: ORIGIN.to_owned(),
            tree: TREE.to_owned(),
            at: NOW - MAX_AGE - 5,
            by: Layer::Merge,
        };
        let fresh_page = PageEntry {
            page_id: "/collie/fresh".to_owned(),
            audit_key: "5".repeat(64),
            host: HOST.to_owned(),
            origin: ORIGIN.to_owned(),
            tree: TREE.to_owned(),
            at: NOW - 120,
            by: Layer::Merge,
        };

        append_site_entry(&records, &expired_site, &key).unwrap();
        append_site_entry(&records, &superseded_site, &key).unwrap();
        append_site_entry(&records, &fresh_site, &key).unwrap();
        append_page_entries(&records, &[expired_page, fresh_page.clone()], &key).unwrap();

        let report = store
            .gc(
                Some(&key),
                GcOptions {
                    max_age_hours: 48,
                    max_bytes: u64::MAX,
                    now: NOW,
                },
            )
            .unwrap();
        assert_eq!(report.compacted_docs_axe_entries, Some(2));
        let remaining = read_ledger_entries(&records, &key).unwrap();
        assert_eq!(remaining.len(), 2);
        assert!(remaining.contains(&LedgerEntry::Site(fresh_site.clone())));
        assert!(remaining.contains(&LedgerEntry::Page(fresh_page)));
        verify_signed_entry(&records, &key, &fresh_site, NOW).unwrap();

        // Tamper docs-axe.tsv: cache-gc must fail closed and leave file intact.
        let axe_path = ledger_file(&records);
        let mut tampered = std::fs::read_to_string(&axe_path).unwrap();
        tampered.push_str("tampered\tdocs-axe\n");
        std::fs::write(&axe_path, &tampered).unwrap();

        let err = store
            .gc(
                Some(&key),
                GcOptions {
                    max_age_hours: 48,
                    max_bytes: u64::MAX,
                    now: NOW,
                },
            )
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("docs-axe.tsv"),
            "cache-gc must fail closed on tampered docs-axe.tsv, got: {err:#}"
        );
        assert_eq!(std::fs::read_to_string(&axe_path).unwrap(), tampered);
    }
}
