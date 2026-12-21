//! Bounded-disk per-PR LRU merge-gate target-slot pool (`TC1`/`TC2`, spec `#4360` / `#4365` / `#4366`).
//!
//! Keeps the merge-gate checkout at its fixed canonical path (`.claude/worktrees/merge-gate`)
//! and swaps per-PR `target/` directories into `$worktree/target` via `O(1)` atomic
//! `rename(2)` (or via a `$worktree/target -> $pool/active` symlink when the pool lives on
//! a separate filesystem), paired with Git-blob-OID-verified `mtime` capture and restoration,
//! post-merge `main-seed` promotion/reclamation, multi-slot `--free-gb` disk-floor sweeping,
//! and closed-PR slot pruning so interleaved PRs keep unchanged Cargo crates `Fresh` without
//! copying or exceeding disk budgets.
//!
//! Size: one cohesive concern — the target-slot pool CLI, atomic `rename(2)` slot
//! lifecycle and crash recovery, post-merge `main-seed` handoff, disk-headroom LRU
//! eviction/sweeping, closed-PR pruning, and Git-blob-OID-verified tracked-file `mtime`
//! manifest capture and restoration.

use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, ExitCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::environment::Environment;
use crate::output;

/// Default maximum target slots kept in the pool (`GOODFETCH_GATE_TARGET_SLOTS`).
pub(super) const DEFAULT_MAX_SLOTS: u32 = 2;
/// Default fail-closed free-disk floor in GiB (`GOODFETCH_GATE_MIN_FREE_GB`).
pub(super) const DEFAULT_MIN_FREE_GB: u64 = 65;
/// Default additional GiB headroom required above `min_free_gb` to hold > 1 slot
/// (`GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB`; `65 + 55 = 120 GiB`).
pub(super) const DEFAULT_HEADROOM_GB: u64 = 55;
/// Reserved baseline slot key used by `on-merge` handoff (`TC2`).
pub(super) const MAIN_SEED_KEY: &str = "main-seed";
/// Default parked-slot `--free-gb` sweep margin above `min_free_gb` (`65 + 20 = 85 GiB`).
pub(super) const DEFAULT_SWEEP_LINE_OFFSET_GB: u64 = 20;
/// Default whole-slot LRU eviction margin above `min_free_gb` (`65 + 10 = 75 GiB`).
pub(super) const DEFAULT_EVICT_LINE_OFFSET_GB: u64 = 10;
/// Default `--keep-hours` window for parked-slot free-space sweeps.
pub(super) const DEFAULT_SWEEP_KEEP_HOURS: u64 = 2;

const GIB: u64 = 1024 * 1024 * 1024;
const INDEX_FILE: &str = "pool.json";
const SLOTS_DIR: &str = "slots";
const MANIFESTS_DIR: &str = "manifests";
const ACTIVE_LINK_TARGET: &str = "active";
const IN_FLIGHT_EVICT_PREFIX: &str = ".in-flight-evict-";
const IN_FLIGHT_PARK_PREFIX: &str = ".in-flight-park-";
const IN_FLIGHT_ACTIVATE_PREFIX: &str = ".in-flight-activate-";
const IN_FLIGHT_SEED_PREFIX: &str = ".in-flight-seed-";
const MANIFEST_SCHEMA_VERSION: u32 = 1;
const POOL_SCHEMA_VERSION: u32 = 1;

/// Subcommands of `xtask gate target-pool`.
#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Recovers stale swap state, enforces slot and disk-headroom bounds, and
    /// activates the requested PR's target slot into `<worktree>/target` via `O(1)` rename.
    Activate(ActivateArguments),
    /// Captures clean tracked-file `(path, blob_oid, mtime_sec, mtime_nsec)` for
    /// the active (or named) slot before `git checkout --force`.
    Park(ParkArguments),
    /// Restores parked file modification times strictly on verified clean tracked
    /// files whose current Git blob OID matches the slot's manifest byte-for-byte.
    RestoreMtimes(RestoreMtimesArguments),
    /// Promotes a merged PR's slot to the reusable `main-seed` baseline slot
    /// (replacing any prior `main-seed` atomically), or reclaims it when
    /// `GOODFETCH_GATE_TARGET_SLOTS=1` (`TC2`, `#4366`).
    OnMerge(OnMergeArguments),
    /// Sweeps parked target-pool slots under `--free-gb` (`min_free_gb + 20`) with
    /// `--leave stress-base` and evicts whole LRU parked slots when free space stays
    /// below `min_free_gb + 10`, enforcing the `>= 65 GiB` disk floor (`TC2`, `#4366`).
    Sweep(SweepArguments),
    /// Best-effort prunes parked `pr-<n>` slots whose pull requests are already merged
    /// or closed without blocking offline runs (`TC2`, `#4366`).
    PruneClosed(PruneClosedArguments),
}

#[derive(clap::Args)]
pub(crate) struct ActivateArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Slot key, typically `pr-<number>`.
    #[arg(long)]
    key: String,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
    /// Maximum active+parked slots (overrides `GOODFETCH_GATE_TARGET_SLOTS`, default `2`).
    #[arg(long)]
    max_slots: Option<u32>,
    /// Minimum free GiB floor (overrides `GOODFETCH_GATE_MIN_FREE_GB`, default `65`).
    #[arg(long)]
    min_free_gb: Option<u64>,
    /// Extra GiB headroom above `min_free_gb` to allow > 1 slot
    /// (overrides `GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB`, default `55`).
    #[arg(long)]
    headroom_gb: Option<u64>,
    /// Unix timestamp in seconds (defaults to wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Hidden test seam overriding measured free GiB on the pool filesystem.
    #[arg(long, hide = true)]
    free_gb_override: Option<u64>,
    /// Hidden test seam forcing external-filesystem symlink mode (`$worktree/target -> $pool/active`).
    #[arg(long, hide = true)]
    force_symlink_mode: bool,
}

#[derive(clap::Args)]
pub(crate) struct ParkArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
    /// Optional explicit slot key (defaults to the currently active slot key).
    #[arg(long)]
    key: Option<String>,
    /// Unix timestamp in seconds (defaults to wall clock).
    #[arg(long)]
    now: Option<u64>,
}

#[derive(clap::Args)]
pub(crate) struct RestoreMtimesArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Slot key whose parked manifest should be applied.
    #[arg(long)]
    key: String,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
}

#[derive(clap::Args)]
pub(crate) struct OnMergeArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Merged PR slot key, typically `pr-<number>`.
    #[arg(long)]
    key: String,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
    /// Maximum active+parked slots (overrides `GOODFETCH_GATE_TARGET_SLOTS`, default `2`).
    #[arg(long)]
    max_slots: Option<u32>,
    /// Unix timestamp in seconds (defaults to wall clock).
    #[arg(long)]
    now: Option<u64>,
    /// Hidden test seam forcing external-filesystem symlink mode (`$worktree/target -> $pool/active`).
    #[arg(long, hide = true)]
    force_symlink_mode: bool,
}

#[derive(clap::Args)]
pub(crate) struct SweepArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
    /// Minimum free GiB floor (overrides `GOODFETCH_GATE_MIN_FREE_GB`, default `65`).
    #[arg(long)]
    min_free_gb: Option<u64>,
    /// Free-space unit-sweep threshold in GiB (defaults to `min_free_gb + 20`).
    #[arg(long)]
    sweep_line_gb: Option<u64>,
    /// Whole-slot LRU eviction threshold in GiB (defaults to `min_free_gb + 10`).
    #[arg(long)]
    evict_line_gb: Option<u64>,
    /// Never remove units a build may have read within this many hours (default `2`).
    #[arg(long)]
    keep_hours: Option<u64>,
    /// Also include the active `<worktree>/target` directory in the `--free-gb` sweep.
    #[arg(long)]
    include_active: bool,
    /// Report what would be swept or evicted without deleting files.
    #[arg(long)]
    dry_run: bool,
    /// Hidden test seam overriding measured free GiB on the pool filesystem.
    #[arg(long, hide = true)]
    free_gb_override: Option<u64>,
    /// Hidden test seam forcing external-filesystem symlink mode.
    #[arg(long, hide = true)]
    force_symlink_mode: bool,
}

#[derive(clap::Args)]
pub(crate) struct PruneClosedArguments {
    /// Merge-gate worktree path (defaults to current workspace root).
    #[arg(long)]
    worktree: Option<PathBuf>,
    /// Pool root directory (overrides `GOODFETCH_GATE_TARGET_CACHE_DIR`).
    #[arg(long)]
    pool_dir: Option<PathBuf>,
    /// Explicit closed/merged PR numbers for deterministic offline pruning.
    #[arg(long = "closed-pr")]
    closed_pr: Vec<u64>,
    /// Never invoke `gh`; use only `--closed-pr` values.
    #[arg(long)]
    offline: bool,
    /// Report which parked slots would be evicted without deleting them.
    #[arg(long)]
    dry_run: bool,
    /// Hidden test seam forcing external-filesystem symlink mode.
    #[arg(long, hide = true)]
    force_symlink_mode: bool,
}

/// Validated, path-safe target-pool slot identifier (e.g. `pr-4353`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct SlotKey(String);

impl TryFrom<String> for SlotKey {
    type Error = anyhow::Error;

    fn try_from(raw: String) -> Result<Self> {
        Self::parse(&raw)
    }
}

/// Returns whether `raw` is a safe stored pool key (`SlotKey::parse` passes, or
/// `allow_seed` is true and `raw == MAIN_SEED_KEY`).
fn is_valid_stored_key(raw: &str, allow_seed: bool) -> bool {
    SlotKey::parse(raw).is_ok() || (allow_seed && raw == MAIN_SEED_KEY)
}

impl SlotKey {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty() || raw.len() > 128 {
            bail!("target-pool slot key must be 1..=128 characters, got `{raw}`");
        }
        if raw == MAIN_SEED_KEY {
            bail!("target-pool slot key `{MAIN_SEED_KEY}` is reserved");
        }
        if raw.starts_with('.') {
            bail!("target-pool slot key must not start with `.`, got `{raw}`");
        }
        if !raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            bail!("target-pool slot key must contain only ASCII `[A-Za-z0-9._-]`, got `{raw}`");
        }
        Ok(Self(raw.to_owned()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

/// How `$worktree/target` maps to the pool's active slot directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StorageMode {
    /// Pool and worktree share a filesystem: `$worktree/target` is a real directory
    /// swapped directly with `$pool/slots/<key>` via `rename(2)`.
    SameFs,
    /// Pool lives on a separate filesystem: `$worktree/target` is an invariant symlink
    /// to `$pool/active`, and `rename(2)` swaps occur inside `$pool/`.
    ExternalSymlink,
}

impl StorageMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::SameFs => "same-fs",
            Self::ExternalSymlink => "external-symlink",
        }
    }
}

/// Classification of one slot activation for telemetry and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivationOutcome {
    Hit,
    SeedHit,
    Miss,
    Evicted,
    DegradedSingle,
}

impl ActivationOutcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::SeedHit => "seed-hit",
            Self::Miss => "miss",
            Self::Evicted => "evicted",
            Self::DegradedSingle => "degraded-single",
        }
    }
}

/// Runtime policy for one target-pool operation.
#[derive(Debug, Clone)]
pub(super) struct PoolConfig {
    pub(super) worktree: PathBuf,
    pub(super) pool_dir: PathBuf,
    pub(super) max_slots: u32,
    pub(super) min_free_gb: u64,
    pub(super) headroom_gb: u64,
    pub(super) force_symlink_mode: bool,
}

/// Persistent JSON index stored atomically at `<pool>/pool.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PoolIndex {
    schema_version: u32,
    active_key: Option<String>,
    active_last_used_epoch: u64,
    active_head_commit: Option<String>,
    slots: BTreeMap<String, SlotRecord>,
}

/// Metadata for one parked slot in `<pool>/slots/<key>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SlotRecord {
    last_used_epoch: u64,
    #[serde(default)]
    head_commit: Option<String>,
}

/// Tracked-file modification-time manifest stored at `<pool>/manifests/<key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MtimeManifest {
    schema_version: u32,
    head_commit: String,
    entries: Vec<MtimeEntry>,
}

/// One tracked regular file's Git blob OID and nanosecond modification time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MtimeEntry {
    path: String,
    blob_oid: String,
    mtime_sec: i64,
    mtime_nsec: u32,
}

/// Result returned by [`activate_slot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActivateReport {
    pub(super) slot_key: String,
    pub(super) outcome: ActivationOutcome,
    pub(super) slots_active: u32,
    pub(super) free_gb_before: u64,
    pub(super) effective_max_slots: u32,
    pub(super) evicted: Vec<String>,
    pub(super) storage_mode: StorageMode,
}

/// Result returned by [`park_mtimes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParkReport {
    pub(super) parked_key: Option<String>,
    pub(super) files_recorded: u64,
    pub(super) skipped_reason: Option<&'static str>,
}

/// Result returned by [`restore_mtimes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RestoreReport {
    pub(super) mtimes_restored: u64,
    pub(super) matched_blobs: u64,
    pub(super) skipped_blobs: u64,
    pub(super) skipped_reason: Option<&'static str>,
}

/// Disposition of a merged PR's target slot after `gh pr merge` succeeds (`TC2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OnMergeAction {
    Promoted,
    Reclaimed,
    NotFound,
}

impl OnMergeAction {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Promoted => "promoted",
            Self::Reclaimed => "reclaimed",
            Self::NotFound => "not-found",
        }
    }
}

/// Result returned by [`on_merge_slot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OnMergeReport {
    pub(super) slot_key: String,
    pub(super) action: OnMergeAction,
    pub(super) replaced_prior_seed: bool,
    pub(super) slots_remaining: u32,
    pub(super) seed_dir: Option<PathBuf>,
}

/// Configuration for [`sweep_parked_slots_with_free`].
#[derive(Debug, Clone)]
pub(super) struct SweepConfig {
    pub(super) worktree: PathBuf,
    pub(super) pool_dir: PathBuf,
    pub(super) sweep_line_gb: u64,
    pub(super) evict_line_gb: u64,
    pub(super) keep_hours: u64,
    pub(super) include_active: bool,
    pub(super) dry_run: bool,
    pub(super) force_symlink_mode: bool,
}

/// Result returned by [`sweep_parked_slots_with_free`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SweepReport {
    pub(super) parked_swept: usize,
    pub(super) units_removed: usize,
    pub(super) bytes_freed: u64,
    pub(super) rearmed: usize,
    pub(super) evicted_slots: Vec<String>,
    pub(super) free_gb_after: u64,
}

/// State of a pull request queried during `prune-closed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrState {
    Open,
    ClosedOrMerged,
    Unknown,
}

/// Result returned by [`prune_closed_slots_with_probe`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PruneReport {
    pub(super) pruned: Vec<String>,
    pub(super) checked: usize,
}

/// CLI entrypoint for `xtask gate target-pool`.
pub(super) fn run(command: Command, environment: &Environment) -> Result<ExitCode> {
    match command {
        Command::Activate(args) => run_activate(&args, environment)?,
        Command::Park(args) => run_park(&args, environment)?,
        Command::RestoreMtimes(args) => run_restore_mtimes(&args, environment)?,
        Command::OnMerge(args) => run_on_merge(&args, environment)?,
        Command::Sweep(args) => run_sweep(&args, environment)?,
        Command::PruneClosed(args) => run_prune_closed(&args, environment)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn force_symlink_from_env(explicit: bool, environment: &Environment) -> bool {
    explicit || environment.target_pool_env.symlink_mode
}

fn run_activate(args: &ActivateArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let max_slots = resolve_u32_setting(
        args.max_slots,
        environment.target_pool_env.max_slots.as_deref(),
        "GOODFETCH_GATE_TARGET_SLOTS",
        DEFAULT_MAX_SLOTS,
    )?;
    if max_slots == 0 {
        bail!("GOODFETCH_GATE_TARGET_SLOTS / --max-slots must be >= 1");
    }
    let min_free_gb = resolve_u64_setting(
        args.min_free_gb,
        environment.target_pool_env.min_free_gb.as_deref(),
        "GOODFETCH_GATE_MIN_FREE_GB",
        DEFAULT_MIN_FREE_GB,
    )?;
    let headroom_gb = resolve_u64_setting(
        args.headroom_gb,
        environment.target_pool_env.headroom_gb.as_deref(),
        "GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB",
        DEFAULT_HEADROOM_GB,
    )?;
    let key = SlotKey::parse(&args.key)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let config = PoolConfig {
        worktree,
        pool_dir,
        max_slots,
        min_free_gb,
        headroom_gb,
        force_symlink_mode: force_symlink_from_env(args.force_symlink_mode, environment),
    };
    let free_gb = if let Some(gb) = args.free_gb_override {
        gb
    } else {
        fs::create_dir_all(&config.pool_dir)
            .with_context(|| format!("creating target pool {}", config.pool_dir.display()))?;
        free_gib(&config.pool_dir)?
    };
    let report = activate_slot(&config, &key, now, free_gb)?;
    output::line(&format!(
        "slot_key={}\noutcome={}\nslots_active={}\nfree_gb_before={}\neffective_max_slots={}\nevicted={}\nstorage_mode={}",
        report.slot_key,
        report.outcome.as_str(),
        report.slots_active,
        report.free_gb_before,
        report.effective_max_slots,
        report.evicted.join(","),
        report.storage_mode.as_str(),
    ));
    Ok(())
}

fn run_park(args: &ParkArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let explicit_key = args.key.as_deref().map(SlotKey::parse).transpose()?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let report = park_mtimes(&worktree, &pool_dir, explicit_key.as_ref(), now)?;
    let key_str = report.parked_key.as_deref().unwrap_or("none");
    let skipped = report.skipped_reason.unwrap_or("");
    output::line(&format!(
        "parked_key={key_str}\nfiles_recorded={}\nskipped_reason={skipped}",
        report.files_recorded
    ));
    Ok(())
}

fn run_restore_mtimes(args: &RestoreMtimesArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let key = SlotKey::parse(&args.key)?;
    let report = restore_mtimes(&worktree, &pool_dir, &key)?;
    let skipped = report.skipped_reason.unwrap_or("");
    output::line(&format!(
        "mtimes_restored={}\nmatched_blobs={}\nskipped_blobs={}\nskipped_reason={skipped}",
        report.mtimes_restored, report.matched_blobs, report.skipped_blobs
    ));
    Ok(())
}

fn run_on_merge(args: &OnMergeArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let max_slots = resolve_u32_setting(
        args.max_slots,
        environment.target_pool_env.max_slots.as_deref(),
        "GOODFETCH_GATE_TARGET_SLOTS",
        DEFAULT_MAX_SLOTS,
    )?;
    if max_slots == 0 {
        bail!("GOODFETCH_GATE_TARGET_SLOTS / --max-slots must be >= 1");
    }
    let key = SlotKey::parse(&args.key)?;
    let now = args.now.unwrap_or_else(current_unix_secs);
    let config = PoolConfig {
        worktree,
        pool_dir,
        max_slots,
        min_free_gb: DEFAULT_MIN_FREE_GB,
        headroom_gb: DEFAULT_HEADROOM_GB,
        force_symlink_mode: force_symlink_from_env(args.force_symlink_mode, environment),
    };
    let report = on_merge_slot(&config, &key, now)?;
    let seed_dir = report
        .seed_dir
        .as_deref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    output::line(&format!(
        "slot_key={}\naction={}\nreplaced_prior_seed={}\nslots_remaining={}\nseed_dir={seed_dir}",
        report.slot_key,
        report.action.as_str(),
        report.replaced_prior_seed,
        report.slots_remaining,
    ));
    Ok(())
}

fn run_sweep(args: &SweepArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let min_free_gb = resolve_u64_setting(
        args.min_free_gb,
        environment.target_pool_env.min_free_gb.as_deref(),
        "GOODFETCH_GATE_MIN_FREE_GB",
        DEFAULT_MIN_FREE_GB,
    )?;
    let sweep_line_gb = args
        .sweep_line_gb
        .unwrap_or_else(|| min_free_gb.saturating_add(DEFAULT_SWEEP_LINE_OFFSET_GB));
    let evict_line_gb = args
        .evict_line_gb
        .unwrap_or_else(|| min_free_gb.saturating_add(DEFAULT_EVICT_LINE_OFFSET_GB));
    let keep_hours = args.keep_hours.unwrap_or(DEFAULT_SWEEP_KEEP_HOURS);
    let config = SweepConfig {
        worktree,
        pool_dir,
        sweep_line_gb,
        evict_line_gb,
        keep_hours,
        include_active: args.include_active,
        dry_run: args.dry_run,
        force_symlink_mode: force_symlink_from_env(args.force_symlink_mode, environment),
    };
    let now = SystemTime::now();
    let report = if let Some(override_gb) = args.free_gb_override {
        sweep_parked_slots_with_free(&config, now, |_| Ok(override_gb.saturating_mul(GIB)))?
    } else {
        sweep_parked_slots_with_free(&config, now, crate::sweep_target::free_bytes)?
    };
    output::line(&format!(
        "parked_swept={}\nunits_removed={}\nbytes_freed={}\nrearmed={}\nevicted_slots={}\nfree_gb_after={}",
        report.parked_swept,
        report.units_removed,
        report.bytes_freed,
        report.rearmed,
        report.evicted_slots.join(","),
        report.free_gb_after,
    ));
    Ok(())
}

fn run_prune_closed(args: &PruneClosedArguments, environment: &Environment) -> Result<()> {
    let worktree = resolve_worktree(environment, args.worktree.as_deref());
    let pool_dir = resolve_pool_dir(&worktree, args.pool_dir.as_deref(), environment);
    let active_path = resolve_active_path(&PoolConfig {
        worktree: worktree.clone(),
        pool_dir: pool_dir.clone(),
        max_slots: DEFAULT_MAX_SLOTS,
        min_free_gb: DEFAULT_MIN_FREE_GB,
        headroom_gb: DEFAULT_HEADROOM_GB,
        force_symlink_mode: force_symlink_from_env(args.force_symlink_mode, environment),
    })?;
    let closed_set = &args.closed_pr;
    let offline = args.offline;
    let report = prune_closed_slots_with_probe(&pool_dir, &active_path, args.dry_run, |num| {
        if !closed_set.is_empty() {
            if closed_set.contains(&num) {
                PrState::ClosedOrMerged
            } else {
                PrState::Open
            }
        } else if offline {
            PrState::Unknown
        } else {
            query_gh_pr_state(&worktree, num)
        }
    })?;
    output::line(&format!(
        "pruned={}\npruned_count={}\nchecked_count={}",
        report.pruned.join(","),
        report.pruned.len(),
        report.checked,
    ));
    Ok(())
}

fn resolve_worktree(environment: &Environment, explicit: Option<&Path>) -> PathBuf {
    explicit.map_or_else(|| environment.root.clone(), |path| environment.path(path))
}

/// Resolves the portable pool root: `--pool-dir`, else `GOODFETCH_GATE_TARGET_CACHE_DIR`,
/// else `<worktree-parent>/merge-gate-targets`.
pub(super) fn resolve_pool_dir(
    worktree: &Path,
    explicit: Option<&Path>,
    environment: &Environment,
) -> PathBuf {
    if let Some(dir) = explicit {
        return dir.to_path_buf();
    }
    if let Some(env_dir) = environment.target_pool_env.cache_dir.as_ref() {
        return env_dir.clone();
    }
    let abs = fs::canonicalize(worktree).unwrap_or_else(|_| worktree.to_path_buf());
    let parent = abs.parent().unwrap_or(abs.as_path());
    parent.join("merge-gate-targets")
}

fn resolve_u32_setting(
    explicit: Option<u32>,
    env_val: Option<&str>,
    env_name: &str,
    default: u32,
) -> Result<u32> {
    if let Some(val) = explicit {
        return Ok(val);
    }
    match env_val {
        Some(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u32>()
            .with_context(|| format!("{env_name} must be a positive integer, got `{raw}`")),
        _ => Ok(default),
    }
}

fn resolve_u64_setting(
    explicit: Option<u64>,
    env_val: Option<&str>,
    env_name: &str,
    default: u64,
) -> Result<u64> {
    if let Some(val) = explicit {
        return Ok(val);
    }
    match env_val {
        Some(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u64>()
            .with_context(|| format!("{env_name} must be a non-negative integer, got `{raw}`")),
        _ => Ok(default),
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |dur| dur.as_secs())
}

fn slots_root(pool_dir: &Path) -> PathBuf {
    pool_dir.join(SLOTS_DIR)
}

fn manifests_root(pool_dir: &Path) -> PathBuf {
    pool_dir.join(MANIFESTS_DIR)
}

fn slot_dir(pool_dir: &Path, key: &str) -> PathBuf {
    slots_root(pool_dir).join(key)
}

fn manifest_path(pool_dir: &Path, key: &str) -> PathBuf {
    manifests_root(pool_dir).join(format!("{key}.json"))
}

fn index_path(pool_dir: &Path) -> PathBuf {
    pool_dir.join(INDEX_FILE)
}

fn detect_storage_mode(
    worktree: &Path,
    pool_dir: &Path,
    force_symlink: bool,
) -> Result<StorageMode> {
    if force_symlink {
        return Ok(StorageMode::ExternalSymlink);
    }
    let worktree_dev = crate::sweep_target::device(worktree)?;
    let pool_dev = crate::sweep_target::device(pool_dir)?;
    if worktree_dev == pool_dev {
        Ok(StorageMode::SameFs)
    } else {
        Ok(StorageMode::ExternalSymlink)
    }
}

/// Free GiB available to an unprivileged user on `folder`'s filesystem.
pub(super) fn free_gib(folder: &Path) -> Result<u64> {
    Ok(crate::sweep_target::free_bytes(folder)? / GIB)
}

/// Unescapes Linux `/proc/self/mountinfo` octal sequences (`\040`, `\011`, `\012`, `\134`).
#[cfg(any(target_os = "linux", test))]
fn unescape_mountinfo_field(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(idx) = rest.find('\\') {
        out.push_str(&rest[..idx]);
        rest = &rest[idx..];
        if let Some(after) = rest.strip_prefix(r"\040") {
            out.push(' ');
            rest = after;
        } else if let Some(after) = rest.strip_prefix(r"\011") {
            out.push('\t');
            rest = after;
        } else if let Some(after) = rest.strip_prefix(r"\012") {
            out.push('\n');
            rest = after;
        } else if let Some(after) = rest.strip_prefix(r"\134") {
            out.push('\\');
            rest = after;
        } else {
            out.push('\\');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

/// Returns `true` if `canonical_target` is a mount point or contains a nested
/// submount (field 5) in Linux `/proc/self/mountinfo` content.
#[cfg(any(target_os = "linux", test))]
fn parse_mountinfo_contains(content: &str, canonical_target: &Path) -> bool {
    content.lines().any(|line| {
        line.split(' ').nth(4).is_some_and(|field| {
            Path::new(&unescape_mountinfo_field(field)).starts_with(canonical_target)
        })
    })
}

/// Returns `true` if `path` is an active Linux mount point (including same-FS bind
/// mounts) or contains a nested submount.
///
/// Missing paths and symlinks themselves are not mount points and return `Ok(false)`.
/// Non-`NotFound` metadata errors (such as stale FUSE `ENOTCONN`, `EIO`, or
/// `PermissionDenied`) fail closed as `Err`. On non-Linux hosts this returns `Ok(false)`.
#[cfg(target_os = "linux")]
fn is_mount_point(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("inspecting target-pool path {}", path.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() => return Ok(false),
        Ok(_) => {}
    }
    let canonical = fs::canonicalize(path)
        .with_context(|| format!("canonicalizing target pool path {}", path.display()))?;
    let content = fs::read_to_string("/proc/self/mountinfo")
        .context("reading /proc/self/mountinfo to check mount points")?;
    Ok(parse_mountinfo_contains(&content, &canonical))
}

#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Linux `is_mount_point` and `impl FnOnce(&Path) -> Result<bool>` signature"
)]
fn is_mount_point(_path: &Path) -> Result<bool> {
    Ok(false)
}

fn ensure_not_mount_point_with(
    path: &Path,
    check_mount: impl FnOnce(&Path) -> Result<bool>,
) -> Result<()> {
    if check_mount(path)? {
        bail!(
            "refusing to manage target pool path {} because it is an active mount point \
             (which would fail with EBUSY on rename or wipe mounted data on removal); \
             unmount it first with `sudo umount {}`",
            path.display(),
            path.display(),
        );
    }
    Ok(())
}

fn ensure_not_mount_point(path: &Path) -> Result<()> {
    ensure_not_mount_point_with(path, is_mount_point)
}

/// Ensures `$worktree/target` matches `mode` and returns the canonical directory path
/// where atomic `rename(2)` swaps place the active slot (`$worktree/target` on same-FS
/// or `$pool/active` when symlinked across filesystems).
fn prepare_active_path(worktree: &Path, pool_dir: &Path, mode: StorageMode) -> Result<PathBuf> {
    prepare_active_path_with(worktree, pool_dir, mode, is_mount_point)
}

fn prepare_active_path_with(
    worktree: &Path,
    pool_dir: &Path,
    mode: StorageMode,
    mut check_mount: impl FnMut(&Path) -> Result<bool>,
) -> Result<PathBuf> {
    let wt_target = worktree.join("target");
    ensure_not_mount_point_with(&wt_target, &mut check_mount)?;
    match mode {
        StorageMode::SameFs => {
            if let Ok(meta) = fs::symlink_metadata(&wt_target)
                && meta.file_type().is_symlink()
            {
                fs::remove_file(&wt_target).with_context(|| {
                    format!("removing stale target symlink {}", wt_target.display())
                })?;
            }
            Ok(wt_target)
        }
        StorageMode::ExternalSymlink => {
            let active = pool_dir.join(ACTIVE_LINK_TARGET);
            ensure_not_mount_point_with(&active, &mut check_mount)?;
            let needs_link = match fs::symlink_metadata(&wt_target) {
                Ok(meta) if meta.file_type().is_symlink() => match fs::read_link(&wt_target) {
                    Ok(dest) if dest == active => false,
                    _ => {
                        fs::remove_file(&wt_target).with_context(|| {
                            format!("removing old target symlink {}", wt_target.display())
                        })?;
                        true
                    }
                },
                Ok(meta) if meta.is_dir() => {
                    fs::remove_dir_all(&wt_target).with_context(|| {
                        format!(
                            "removing local worktree target {} before linking external pool",
                            wt_target.display()
                        )
                    })?;
                    true
                }
                Ok(_) => {
                    fs::remove_file(&wt_target).with_context(|| {
                        format!("removing non-directory target {}", wt_target.display())
                    })?;
                    true
                }
                Err(_) => true,
            };
            if needs_link {
                create_dir_symlink(&active, &wt_target)?;
            }
            Ok(active)
        }
    }
}

#[cfg(unix)]
fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).with_context(|| {
        format!(
            "creating target symlink {} -> {}",
            link.display(),
            target.display()
        )
    })
}

#[cfg(not(unix))]
fn create_dir_symlink(target: &Path, link: &Path) -> Result<()> {
    bail!(
        "external-filesystem target-pool symlink mode ({} -> {}) requires Unix",
        link.display(),
        target.display()
    )
}

fn load_index(pool_dir: &Path) -> PoolIndex {
    let path = index_path(pool_dir);
    let Ok(bytes) = fs::read(&path) else {
        return PoolIndex {
            schema_version: POOL_SCHEMA_VERSION,
            ..PoolIndex::default()
        };
    };
    match serde_json::from_slice::<PoolIndex>(&bytes) {
        Ok(index) if index.schema_version == POOL_SCHEMA_VERSION => {
            let active_ok = index
                .active_key
                .as_deref()
                .is_none_or(|key| is_valid_stored_key(key, false));
            let slots_ok = index.slots.keys().all(|key| is_valid_stored_key(key, true));
            if active_ok && slots_ok {
                index
            } else {
                output::error(&format!(
                    "warning: target-pool: pool.json at {} contains invalid slot key(s); rebuilding from disk",
                    path.display()
                ));
                PoolIndex {
                    schema_version: POOL_SCHEMA_VERSION,
                    ..PoolIndex::default()
                }
            }
        }
        Ok(other) => {
            output::error(&format!(
                "warning: target-pool: ignoring unsupported pool.json schema_version {} at {}; rebuilding from disk",
                other.schema_version,
                path.display()
            ));
            PoolIndex {
                schema_version: POOL_SCHEMA_VERSION,
                ..PoolIndex::default()
            }
        }
        Err(err) => {
            output::error(&format!(
                "warning: target-pool: corrupt pool.json at {} ({err}); rebuilding from disk",
                path.display()
            ));
            PoolIndex {
                schema_version: POOL_SCHEMA_VERSION,
                ..PoolIndex::default()
            }
        }
    }
}

fn save_index(pool_dir: &Path, index: &PoolIndex) -> Result<()> {
    let path = index_path(pool_dir);
    let tmp = pool_dir.join(format!("{INDEX_FILE}.tmp.{}", std::process::id()));
    let payload = serde_json::to_vec_pretty(index).context("serializing pool.json")?;
    fs::write(&tmp, payload).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("replacing {} atomically", path.display()))?;
    Ok(())
}

/// Completes or cleans up any interrupted `.in-flight-*` swap state and reconciles
/// `pool.json` against directories actually present on disk.
fn recover_and_reconcile(pool_dir: &Path, active_path: &Path, index: &mut PoolIndex) -> Result<()> {
    let slots_dir = slots_root(pool_dir);
    fs::create_dir_all(&slots_dir).with_context(|| format!("creating {}", slots_dir.display()))?;
    fs::create_dir_all(manifests_root(pool_dir))
        .with_context(|| format!("creating {}", manifests_root(pool_dir).display()))?;

    recover_in_flight_entries(pool_dir, active_path, index)?;

    // Drop index entries whose slot directory vanished on disk.
    let stale_keys: Vec<String> = index
        .slots
        .keys()
        .filter(|key| !slot_dir(pool_dir, key).is_dir())
        .cloned()
        .collect();
    for stale in stale_keys {
        index.slots.remove(&stale);
        let _ = fs::remove_file(manifest_path(pool_dir, &stale));
    }

    // Adopt any untracked slot directories under `slots/` with epoch 0 so LRU accounts for them.
    for entry in sorted_dir_entries(&slots_dir)? {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if entry.is_dir() && is_valid_stored_key(name, true) {
            index.slots.entry(name.to_owned()).or_insert(SlotRecord {
                last_used_epoch: 0,
                head_commit: None,
            });
        }
    }

    if index.active_key.is_some() && !active_path.is_dir() {
        index.active_key = None;
        index.active_head_commit = None;
    }

    Ok(())
}

fn recover_in_flight_entries(
    pool_dir: &Path,
    active_path: &Path,
    index: &mut PoolIndex,
) -> Result<()> {
    let mut entries = sorted_dir_entries(pool_dir)?;
    for entry in entries.drain(..) {
        let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with(IN_FLIGHT_EVICT_PREFIX) {
            remove_path_best_effort(&entry)?;
        } else if let Some(key) = name.strip_prefix(IN_FLIGHT_PARK_PREFIX) {
            if is_valid_stored_key(key, true) {
                recover_parked_dir(pool_dir, &entry, key, index)?;
            } else {
                output::error(&format!(
                    "warning: target-pool: discarding invalid in-flight park entry `{name}`"
                ));
                remove_path_best_effort(&entry)?;
            }
        } else if let Some(key) = name.strip_prefix(IN_FLIGHT_ACTIVATE_PREFIX) {
            if !is_valid_stored_key(key, false) {
                output::error(&format!(
                    "warning: target-pool: discarding invalid in-flight activate entry `{name}`"
                ));
                remove_path_best_effort(&entry)?;
            } else if active_path.exists() {
                recover_parked_dir(pool_dir, &entry, key, index)?;
            } else {
                fs::rename(&entry, active_path).with_context(|| {
                    format!(
                        "recovering in-flight active slot {} -> {}",
                        entry.display(),
                        active_path.display()
                    )
                })?;
                index.active_key = Some(key.to_owned());
            }
        } else if name.starts_with(IN_FLIGHT_SEED_PREFIX) {
            recover_parked_dir(pool_dir, &entry, MAIN_SEED_KEY, index)?;
        }
    }
    Ok(())
}

fn recover_parked_dir(
    pool_dir: &Path,
    entry: &Path,
    key: &str,
    index: &mut PoolIndex,
) -> Result<()> {
    let dest = slot_dir(pool_dir, key);
    if dest.exists() {
        remove_path_best_effort(entry)?;
    } else {
        fs::rename(entry, &dest).with_context(|| {
            format!(
                "recovering parked slot {} -> {}",
                entry.display(),
                dest.display()
            )
        })?;
        index.slots.entry(key.to_owned()).or_insert(SlotRecord {
            last_used_epoch: 0,
            head_commit: None,
        });
    }
    Ok(())
}

fn evict_path_atomically(pool_dir: &Path, path: &Path, label: &str) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let staging = pool_dir.join(format!(
        "{IN_FLIGHT_EVICT_PREFIX}{label}-{}",
        std::process::id()
    ));
    if staging.exists() {
        remove_path_best_effort(&staging)?;
    }
    fs::rename(path, &staging)
        .with_context(|| format!("staging {} for eviction", path.display()))?;
    remove_path_best_effort(&staging)
}

fn evict_parked_slot(pool_dir: &Path, index: &mut PoolIndex, key: &str) -> Result<()> {
    let path = slot_dir(pool_dir, key);
    evict_path_atomically(pool_dir, &path, key)?;
    let _ = fs::remove_file(manifest_path(pool_dir, key));
    index.slots.remove(key);
    Ok(())
}

/// Evicts least-recently-used parked slots (excluding any keys in `keep`) until
/// `index.slots.len() <= max_parked`.
fn evict_lru_parked(
    pool_dir: &Path,
    index: &mut PoolIndex,
    max_parked: usize,
    keep: &[&str],
) -> Result<Vec<String>> {
    let mut evicted = Vec::new();
    while index.slots.len() > max_parked {
        let victim = index
            .slots
            .iter()
            .filter(|(k, _)| !keep.contains(&k.as_str()))
            .min_by_key(|(k, rec)| (k.as_str() == MAIN_SEED_KEY, rec.last_used_epoch, k.as_str()))
            .map(|(k, _)| k.clone());
        let Some(victim) = victim else {
            break;
        };
        evict_parked_slot(pool_dir, index, &victim)?;
        evicted.push(victim);
    }
    Ok(evicted)
}

/// Parks the currently active target directory into `slots/<prev_key>` atomically.
fn park_active_dir(
    pool_dir: &Path,
    active_path: &Path,
    prev_key: &str,
    index: &mut PoolIndex,
) -> Result<()> {
    if !active_path.is_dir() {
        return Ok(());
    }
    let dest = slot_dir(pool_dir, prev_key);
    if dest.exists() {
        evict_path_atomically(pool_dir, &dest, prev_key)?;
    }
    let staging = pool_dir.join(format!("{IN_FLIGHT_PARK_PREFIX}{prev_key}"));
    if staging.exists() {
        remove_path_best_effort(&staging)?;
    }
    fs::rename(active_path, &staging)
        .with_context(|| format!("staging active slot `{prev_key}` for park"))?;
    fs::rename(&staging, &dest)
        .with_context(|| format!("moving staged slot `{prev_key}` to {}", dest.display()))?;
    index.slots.insert(
        prev_key.to_owned(),
        SlotRecord {
            last_used_epoch: index.active_last_used_epoch,
            head_commit: index.active_head_commit.clone(),
        },
    );
    index.active_key = None;
    index.active_head_commit = None;
    Ok(())
}

/// Moves `slots/<src_key>` into `active_path` via `O(1)` atomic rename.
fn promote_parked_to_active(
    pool_dir: &Path,
    active_path: &Path,
    src_key: &str,
    dest_key: &str,
    now: u64,
    index: &mut PoolIndex,
) -> Result<()> {
    let src = slot_dir(pool_dir, src_key);
    let staging = pool_dir.join(format!("{IN_FLIGHT_ACTIVATE_PREFIX}{dest_key}"));
    if staging.exists() {
        remove_path_best_effort(&staging)?;
    }
    fs::rename(&src, &staging)
        .with_context(|| format!("staging parked slot `{src_key}` for activation"))?;
    fs::rename(&staging, active_path).with_context(|| {
        format!(
            "activating staged slot `{dest_key}` into {}",
            active_path.display()
        )
    })?;
    let prior = index.slots.remove(src_key);
    if src_key != dest_key {
        let src_manifest = manifest_path(pool_dir, src_key);
        let dst_manifest = manifest_path(pool_dir, dest_key);
        if src_manifest.is_file() {
            let _ = fs::rename(&src_manifest, &dst_manifest);
        }
    }
    index.active_key = Some(dest_key.to_owned());
    index.active_last_used_epoch = now;
    index.active_head_commit = prior.and_then(|rec| rec.head_commit);
    Ok(())
}

/// Core slot activation driver with crash recovery, disk-headroom degradation,
/// LRU eviction, and `O(1)` atomic rename into the canonical target path.
pub(super) fn activate_slot(
    config: &PoolConfig,
    key: &SlotKey,
    now: u64,
    free_gb_before: u64,
) -> Result<ActivateReport> {
    fs::create_dir_all(&config.worktree)
        .with_context(|| format!("creating worktree {}", config.worktree.display()))?;
    fs::create_dir_all(&config.pool_dir)
        .with_context(|| format!("creating pool {}", config.pool_dir.display()))?;

    let storage_mode = detect_storage_mode(
        &config.worktree,
        &config.pool_dir,
        config.force_symlink_mode,
    )?;
    let active_path = prepare_active_path(&config.worktree, &config.pool_dir, storage_mode)?;

    let mut index = load_index(&config.pool_dir);
    recover_and_reconcile(&config.pool_dir, &active_path, &mut index)?;

    let headroom_line = config.min_free_gb.saturating_add(config.headroom_gb);
    let degraded = config.max_slots > 1 && free_gb_before < headroom_line;
    let effective_max_slots = if degraded { 1 } else { config.max_slots.max(1) };
    let max_parked = usize::try_from(effective_max_slots.saturating_sub(1)).unwrap_or(0);
    let key_str = key.as_str();
    let mut evicted = Vec::new();

    let outcome = if index.active_key.as_deref() == Some(key_str) && active_path.is_dir() {
        evicted.extend(evict_lru_parked(
            &config.pool_dir,
            &mut index,
            max_parked,
            &[],
        )?);
        index.active_last_used_epoch = now;
        if degraded {
            ActivationOutcome::DegradedSingle
        } else {
            ActivationOutcome::Hit
        }
    } else if index.slots.contains_key(key_str) && slot_dir(&config.pool_dir, key_str).is_dir() {
        evicted.extend(swap_to_existing_parked(
            &config.pool_dir,
            &active_path,
            &mut index,
            key_str,
            key_str,
            effective_max_slots,
            max_parked,
            now,
        )?);
        if degraded {
            ActivationOutcome::DegradedSingle
        } else {
            ActivationOutcome::Hit
        }
    } else if index.slots.contains_key(MAIN_SEED_KEY)
        && slot_dir(&config.pool_dir, MAIN_SEED_KEY).is_dir()
    {
        evicted.extend(swap_to_existing_parked(
            &config.pool_dir,
            &active_path,
            &mut index,
            MAIN_SEED_KEY,
            key_str,
            effective_max_slots,
            max_parked,
            now,
        )?);
        if degraded {
            ActivationOutcome::DegradedSingle
        } else {
            ActivationOutcome::SeedHit
        }
    } else {
        activate_miss(
            &config.pool_dir,
            &active_path,
            &mut index,
            key_str,
            effective_max_slots,
            max_parked,
            now,
            degraded,
            &mut evicted,
        )?
    };

    save_index(&config.pool_dir, &index)?;
    let slots_active = u32::try_from(usize::from(index.active_key.is_some()) + index.slots.len())
        .unwrap_or(u32::MAX);

    Ok(ActivateReport {
        slot_key: key_str.to_owned(),
        outcome,
        slots_active,
        free_gb_before,
        effective_max_slots,
        evicted,
        storage_mode,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "atomic swap helper keeps pool path, active path, mutable index, source/dest keys, bounds, and clock explicit"
)]
fn swap_to_existing_parked(
    pool_dir: &Path,
    active_path: &Path,
    index: &mut PoolIndex,
    src_key: &str,
    dest_key: &str,
    effective_max_slots: u32,
    max_parked: usize,
    now: u64,
) -> Result<Vec<String>> {
    let mut evicted = Vec::new();
    if effective_max_slots == 1 {
        if let Some(prev) = index.active_key.take() {
            evict_path_atomically(pool_dir, active_path, &prev)?;
            let _ = fs::remove_file(manifest_path(pool_dir, &prev));
            evicted.push(prev);
        } else if active_path.is_dir() {
            evict_path_atomically(pool_dir, active_path, "orphan-active")?;
        }
        evicted.extend(evict_lru_parked(pool_dir, index, 1, &[src_key])?);
    } else {
        if let Some(prev) = index.active_key.clone() {
            park_active_dir(pool_dir, active_path, &prev, index)?;
        } else if active_path.is_dir() {
            evict_path_atomically(pool_dir, active_path, "orphan-active")?;
        }
        // Keep `src_key` while trimming excess parked slots so total stays <= effective_max_slots.
        evicted.extend(evict_lru_parked(
            pool_dir,
            index,
            max_parked + 1,
            &[src_key],
        )?);
    }
    promote_parked_to_active(pool_dir, active_path, src_key, dest_key, now, index)?;
    Ok(evicted)
}

#[expect(
    clippy::too_many_arguments,
    reason = "miss handler keeps pool path, active path, mutable index, key, bounds, clock, degraded flag, and evicted list explicit"
)]
fn activate_miss(
    pool_dir: &Path,
    active_path: &Path,
    index: &mut PoolIndex,
    key_str: &str,
    effective_max_slots: u32,
    max_parked: usize,
    now: u64,
    degraded: bool,
    evicted: &mut Vec<String>,
) -> Result<ActivationOutcome> {
    if effective_max_slots == 1 {
        evicted.extend(evict_lru_parked(pool_dir, index, 0, &[])?);
        if !active_path.is_dir() {
            fs::create_dir_all(active_path)
                .with_context(|| format!("creating {}", active_path.display()))?;
        }
        if let Some(prev) = index.active_key.as_deref()
            && prev != key_str
        {
            let _ = fs::remove_file(manifest_path(pool_dir, prev));
        }
        let _ = fs::remove_file(manifest_path(pool_dir, key_str));
        index.active_key = Some(key_str.to_owned());
        index.active_last_used_epoch = now;
        index.active_head_commit = None;
        return Ok(if degraded {
            ActivationOutcome::DegradedSingle
        } else {
            ActivationOutcome::Miss
        });
    }

    // First-rollout warm adoption: adopt an existing pre-pool target/ directly with zero copy.
    if index.active_key.is_none() && active_path.is_dir() {
        evicted.extend(evict_lru_parked(pool_dir, index, max_parked, &[])?);
        index.active_key = Some(key_str.to_owned());
        index.active_last_used_epoch = now;
        index.active_head_commit = None;
        return Ok(if evicted.is_empty() {
            ActivationOutcome::Miss
        } else {
            ActivationOutcome::Evicted
        });
    }

    if let Some(prev) = index.active_key.clone() {
        park_active_dir(pool_dir, active_path, &prev, index)?;
    }
    // Enforce cap BEFORE allocating the new slot so peak count never exceeds effective_max_slots.
    evicted.extend(evict_lru_parked(pool_dir, index, max_parked, &[])?);
    fs::create_dir_all(active_path)
        .with_context(|| format!("creating new slot target {}", active_path.display()))?;
    let _ = fs::remove_file(manifest_path(pool_dir, key_str));
    index.active_key = Some(key_str.to_owned());
    index.active_last_used_epoch = now;
    index.active_head_commit = None;

    Ok(if evicted.is_empty() {
        ActivationOutcome::Miss
    } else {
        ActivationOutcome::Evicted
    })
}

/// Resolves the canonical active target directory path without mutating the worktree.
fn resolve_active_path(config: &PoolConfig) -> Result<PathBuf> {
    let wt_target = config.worktree.join("target");
    ensure_not_mount_point(&wt_target)?;
    if !config.worktree.exists() || !config.pool_dir.exists() {
        return if config.force_symlink_mode {
            let active = config.pool_dir.join(ACTIVE_LINK_TARGET);
            ensure_not_mount_point(&active)?;
            Ok(active)
        } else {
            Ok(wt_target)
        };
    }
    let mode = detect_storage_mode(
        &config.worktree,
        &config.pool_dir,
        config.force_symlink_mode,
    )?;
    match mode {
        StorageMode::SameFs => Ok(wt_target),
        StorageMode::ExternalSymlink => {
            let active = config.pool_dir.join(ACTIVE_LINK_TARGET);
            ensure_not_mount_point(&active)?;
            Ok(active)
        }
    }
}

fn total_slots(index: &PoolIndex) -> u32 {
    u32::try_from(usize::from(index.active_key.is_some()) + index.slots.len()).unwrap_or(u32::MAX)
}

fn reclaim_merged_slot(
    pool_dir: &Path,
    active_path: &Path,
    index: &mut PoolIndex,
    key_str: &str,
    is_active: bool,
) -> Result<OnMergeReport> {
    if is_active {
        evict_path_atomically(pool_dir, active_path, key_str)?;
        let _ = fs::remove_file(manifest_path(pool_dir, key_str));
        index.active_key = None;
        index.active_head_commit = None;
    } else {
        evict_parked_slot(pool_dir, index, key_str)?;
    }
    evict_parked_slot(pool_dir, index, MAIN_SEED_KEY)?;
    evict_lru_parked(pool_dir, index, 0, &[])?;
    save_index(pool_dir, index)?;
    Ok(OnMergeReport {
        slot_key: key_str.to_owned(),
        action: OnMergeAction::Reclaimed,
        replaced_prior_seed: false,
        slots_remaining: total_slots(index),
        seed_dir: None,
    })
}

/// Promotes a merged PR's slot to the reusable `main-seed` baseline slot
/// (replacing any prior `main-seed` atomically so peak disk never grows), or
/// reclaims the slot when `config.max_slots <= 1` (`TC2`, `#4366`).
pub(super) fn on_merge_slot(config: &PoolConfig, key: &SlotKey, now: u64) -> Result<OnMergeReport> {
    let key_str = key.as_str();
    if !config.pool_dir.exists() && !config.worktree.join("target").exists() {
        return Ok(OnMergeReport {
            slot_key: key_str.to_owned(),
            action: OnMergeAction::NotFound,
            replaced_prior_seed: false,
            slots_remaining: 0,
            seed_dir: None,
        });
    }

    fs::create_dir_all(&config.pool_dir)
        .with_context(|| format!("creating pool {}", config.pool_dir.display()))?;
    let active_path = resolve_active_path(config)?;
    let mut index = load_index(&config.pool_dir);
    recover_and_reconcile(&config.pool_dir, &active_path, &mut index)?;

    let is_active = index.active_key.as_deref() == Some(key_str) && active_path.is_dir();
    let is_parked = !is_active
        && index.slots.contains_key(key_str)
        && slot_dir(&config.pool_dir, key_str).is_dir();

    if !is_active && !is_parked {
        let _ = fs::remove_file(manifest_path(&config.pool_dir, key_str));
        save_index(&config.pool_dir, &index)?;
        return Ok(OnMergeReport {
            slot_key: key_str.to_owned(),
            action: OnMergeAction::NotFound,
            replaced_prior_seed: false,
            slots_remaining: total_slots(&index),
            seed_dir: None,
        });
    }

    if config.max_slots <= 1 {
        return reclaim_merged_slot(
            &config.pool_dir,
            &active_path,
            &mut index,
            key_str,
            is_active,
        );
    }

    promote_slot_to_seed(config, &active_path, &mut index, key_str, is_active, now)
}

fn promote_slot_to_seed(
    config: &PoolConfig,
    active_path: &Path,
    index: &mut PoolIndex,
    key_str: &str,
    is_active: bool,
    now: u64,
) -> Result<OnMergeReport> {
    let prior_seed_path = slot_dir(&config.pool_dir, MAIN_SEED_KEY);
    let replaced_prior_seed = prior_seed_path.exists() || index.slots.contains_key(MAIN_SEED_KEY);
    let head_commit = if is_active {
        capture_seed_manifest_from_worktree(
            &config.worktree,
            &config.pool_dir,
            key_str,
            index.active_head_commit.clone(),
        )?
    } else {
        transfer_manifest_to_seed(&config.pool_dir, key_str);
        index
            .slots
            .get(key_str)
            .and_then(|rec| rec.head_commit.clone())
    };

    // Evict any prior `main-seed` atomically BEFORE moving the new slot into place
    // so peak disk never exceeds the pool bound.
    if replaced_prior_seed {
        evict_path_atomically(&config.pool_dir, &prior_seed_path, MAIN_SEED_KEY)?;
        index.slots.remove(MAIN_SEED_KEY);
    }

    let source = if is_active {
        active_path.to_path_buf()
    } else {
        slot_dir(&config.pool_dir, key_str)
    };
    let staging = config
        .pool_dir
        .join(format!("{IN_FLIGHT_SEED_PREFIX}{key_str}"));
    if staging.exists() {
        remove_path_best_effort(&staging)?;
    }
    fs::rename(&source, &staging)
        .with_context(|| format!("staging merged slot `{key_str}` for main-seed"))?;
    fs::rename(&staging, &prior_seed_path).with_context(|| {
        format!(
            "promoting staged slot `{key_str}` to {}",
            prior_seed_path.display()
        )
    })?;
    let _ = fs::remove_file(manifest_path(&config.pool_dir, key_str));

    if is_active {
        index.active_key = None;
        index.active_head_commit = None;
    } else {
        index.slots.remove(key_str);
    }
    index.slots.insert(
        MAIN_SEED_KEY.to_owned(),
        SlotRecord {
            last_used_epoch: now,
            head_commit,
        },
    );

    let max_parked = usize::try_from(config.max_slots)
        .unwrap_or(usize::MAX)
        .saturating_sub(usize::from(index.active_key.is_some()));
    evict_lru_parked(&config.pool_dir, index, max_parked, &[MAIN_SEED_KEY])?;
    save_index(&config.pool_dir, index)?;

    Ok(OnMergeReport {
        slot_key: key_str.to_owned(),
        action: OnMergeAction::Promoted,
        replaced_prior_seed,
        slots_remaining: total_slots(index),
        seed_dir: Some(prior_seed_path),
    })
}

fn collect_mtime_entries(worktree: &Path) -> Result<Vec<MtimeEntry>> {
    let blobs = git_tracked_regular_blobs(worktree)?;
    let mut entries = Vec::with_capacity(blobs.len());
    for (repo_path, blob_oid) in blobs {
        let full = worktree.join(&repo_path);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let (secs, nanos) = metadata_mtime(&meta);
        entries.push(MtimeEntry {
            path: repo_path,
            blob_oid,
            mtime_sec: secs,
            mtime_nsec: nanos,
        });
    }
    Ok(entries)
}

fn capture_seed_manifest_from_worktree(
    worktree: &Path,
    pool_dir: &Path,
    key_str: &str,
    fallback_head: Option<String>,
) -> Result<Option<String>> {
    if worktree.join(".git").exists()
        && is_worktree_clean(worktree)?
        && let Some(head_commit) = git_head_commit(worktree)?
    {
        let entries = collect_mtime_entries(worktree)?;
        let manifest = MtimeManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            head_commit: head_commit.clone(),
            entries,
        };
        write_manifest_atomic(pool_dir, MAIN_SEED_KEY, &manifest)?;
        return Ok(Some(head_commit));
    }
    transfer_manifest_to_seed(pool_dir, key_str);
    Ok(fallback_head)
}

fn transfer_manifest_to_seed(pool_dir: &Path, key_str: &str) {
    let src = manifest_path(pool_dir, key_str);
    let dst = manifest_path(pool_dir, MAIN_SEED_KEY);
    if src.is_file() {
        let _ = fs::rename(&src, &dst);
    } else {
        let _ = fs::remove_file(&dst);
    }
}

/// Sweeps parked target-pool slots (plus active target when `config.include_active`)
/// under `--free-gb` with `--leave stress-base`, then evicts whole LRU parked slots
/// if free space remains below `config.evict_line_gb` (`TC2`, `#4366`).
pub(super) fn sweep_parked_slots_with_free(
    config: &SweepConfig,
    now: SystemTime,
    read_free_bytes: impl Fn(&Path) -> Result<u64>,
) -> Result<SweepReport> {
    if !config.pool_dir.exists() {
        let free_gb_after = if config.worktree.exists() {
            read_free_bytes(&config.worktree).map_or(0, |b| b / GIB)
        } else {
            0
        };
        return Ok(SweepReport {
            free_gb_after,
            ..SweepReport::default()
        });
    }

    let active_path = resolve_active_path(&PoolConfig {
        worktree: config.worktree.clone(),
        pool_dir: config.pool_dir.clone(),
        max_slots: DEFAULT_MAX_SLOTS,
        min_free_gb: DEFAULT_MIN_FREE_GB,
        headroom_gb: DEFAULT_HEADROOM_GB,
        force_symlink_mode: config.force_symlink_mode,
    })?;
    let mut index = load_index(&config.pool_dir);
    recover_and_reconcile(&config.pool_dir, &active_path, &mut index)?;

    let mut targets: Vec<PathBuf> = index
        .slots
        .keys()
        .map(|key| slot_dir(&config.pool_dir, key))
        .filter(|path| path.is_dir())
        .collect();
    let parked_swept = targets.len();
    if config.include_active && active_path.is_dir() {
        targets.push(active_path);
    }

    let mut report = SweepReport {
        parked_swept,
        ..SweepReport::default()
    };

    if !targets.is_empty() {
        let since = now
            .checked_sub(Duration::from_hours(config.keep_hours))
            .context("the keep window precedes the clock's range")?;
        let line_bytes = config.sweep_line_gb.saturating_mul(GIB);
        let leave = [String::from("stress-base")];
        match crate::sweep_target::sweep_to_line_with_free(
            &targets,
            line_bytes,
            since,
            &leave,
            config.dry_run,
            &read_free_bytes,
        ) {
            Ok(results) => {
                for (swept, _) in results {
                    report.units_removed += swept.units;
                    report.bytes_freed = report.bytes_freed.saturating_add(swept.bytes);
                    report.rearmed += swept.rearmed;
                }
            }
            Err(err) => {
                // Fail-safe: log unit-sweep warning (e.g. `noatime` FS) and still enforce
                // the whole-slot LRU eviction floor below so disk never drops below 65 GiB.
                output::error(&format!(
                    "warning: target-pool parked-slot unit sweep failed ({err}); enforcing whole-slot free-space floor"
                ));
            }
        }
    }

    let mut free_gb_after = read_free_bytes(&config.pool_dir)? / GIB;
    while free_gb_after < config.evict_line_gb && !index.slots.is_empty() {
        // Evict `main-seed` strictly last so the warm baseline seed survives
        // disk-floor pressure until all regular parked PR slots have been reclaimed.
        let victim = index
            .slots
            .iter()
            .min_by_key(|(k, rec)| (k.as_str() == MAIN_SEED_KEY, rec.last_used_epoch, k.as_str()))
            .map(|(k, _)| k.clone());
        let Some(victim) = victim else {
            break;
        };
        if config.dry_run {
            index.slots.remove(&victim);
            report.evicted_slots.push(victim);
        } else {
            evict_parked_slot(&config.pool_dir, &mut index, &victim)?;
            report.evicted_slots.push(victim);
            free_gb_after = read_free_bytes(&config.pool_dir)? / GIB;
        }
    }
    if !config.dry_run && !report.evicted_slots.is_empty() {
        save_index(&config.pool_dir, &index)?;
    }
    report.free_gb_after = free_gb_after;
    Ok(report)
}

fn parse_pr_slot_number(key: &str) -> Option<u64> {
    key.strip_prefix("pr-")?.parse::<u64>().ok()
}

fn query_gh_pr_state(worktree: &Path, pr_number: u64) -> PrState {
    let Ok(out) = Process::new("gh")
        .current_dir(worktree)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .args([
            "pr",
            "view",
            &pr_number.to_string(),
            "--json",
            "state",
            "--jq",
            ".state",
        ])
        .output()
    else {
        return PrState::Unknown;
    };
    if !out.status.success() {
        return PrState::Unknown;
    }
    match String::from_utf8_lossy(&out.stdout).trim() {
        "MERGED" | "CLOSED" => PrState::ClosedOrMerged,
        "OPEN" => PrState::Open,
        _ => PrState::Unknown,
    }
}

/// Evicts parked `pr-<n>` slots whose pull request state is closed or merged,
/// leaving `main-seed`, the active slot, open PRs, and unknown/offline PRs intact
/// (`TC2`, `#4366`).
pub(super) fn prune_closed_slots_with_probe(
    pool_dir: &Path,
    active_path: &Path,
    dry_run: bool,
    mut probe: impl FnMut(u64) -> PrState,
) -> Result<PruneReport> {
    if !pool_dir.exists() {
        return Ok(PruneReport::default());
    }
    let mut index = load_index(pool_dir);
    recover_and_reconcile(pool_dir, active_path, &mut index)?;

    let candidates: Vec<(String, u64)> = index
        .slots
        .keys()
        .filter_map(|key| parse_pr_slot_number(key).map(|num| (key.clone(), num)))
        .collect();

    let mut report = PruneReport::default();
    for (key, num) in candidates {
        report.checked += 1;
        if probe(num) == PrState::ClosedOrMerged {
            if !dry_run {
                evict_parked_slot(pool_dir, &mut index, &key)?;
            }
            report.pruned.push(key);
        }
    }
    if !dry_run && !report.pruned.is_empty() {
        save_index(pool_dir, &index)?;
    }
    Ok(report)
}

/// Captures tracked regular-file `(path, blob_oid, mtime_sec, mtime_nsec)` for the
/// currently checked-out clean commit in `worktree`.
pub(super) fn park_mtimes(
    worktree: &Path,
    pool_dir: &Path,
    explicit_key: Option<&SlotKey>,
    now: u64,
) -> Result<ParkReport> {
    if !worktree.join(".git").exists() {
        return Ok(ParkReport {
            parked_key: None,
            files_recorded: 0,
            skipped_reason: Some("no-worktree"),
        });
    }
    fs::create_dir_all(manifests_root(pool_dir))
        .with_context(|| format!("creating {}", manifests_root(pool_dir).display()))?;

    let mut index = load_index(pool_dir);
    let Some(key_str) = explicit_key
        .map(|k| k.as_str().to_owned())
        .or_else(|| index.active_key.clone())
    else {
        return Ok(ParkReport {
            parked_key: None,
            files_recorded: 0,
            skipped_reason: Some("no-active-slot"),
        });
    };

    if !is_worktree_clean(worktree)? {
        output::error(&format!(
            "warning: target-pool: skipping mtime park for `{key_str}` because {} is not clean",
            worktree.display()
        ));
        let _ = fs::remove_file(manifest_path(pool_dir, &key_str));
        return Ok(ParkReport {
            parked_key: Some(key_str),
            files_recorded: 0,
            skipped_reason: Some("dirty-worktree"),
        });
    }

    let Some(head_commit) = git_head_commit(worktree)? else {
        return Ok(ParkReport {
            parked_key: Some(key_str),
            files_recorded: 0,
            skipped_reason: Some("no-head"),
        });
    };
    let entries = collect_mtime_entries(worktree)?;

    let files_recorded = u64::try_from(entries.len()).unwrap_or(u64::MAX);
    let manifest = MtimeManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        head_commit: head_commit.clone(),
        entries,
    };
    write_manifest_atomic(pool_dir, &key_str, &manifest)?;

    if index.active_key.as_deref() == Some(key_str.as_str()) {
        index.active_last_used_epoch = now;
        index.active_head_commit = Some(head_commit);
    } else if let Some(slot) = index.slots.get_mut(&key_str) {
        slot.last_used_epoch = now;
        slot.head_commit = Some(head_commit);
    }
    save_index(pool_dir, &index)?;

    Ok(ParkReport {
        parked_key: Some(key_str),
        files_recorded,
        skipped_reason: None,
    })
}

/// Restores recorded modification times strictly for clean tracked regular files
/// whose current Git blob OID matches `manifests/<key>.json` byte-for-byte.
pub(super) fn restore_mtimes(
    worktree: &Path,
    pool_dir: &Path,
    key: &SlotKey,
) -> Result<RestoreReport> {
    if !is_worktree_clean(worktree)? {
        output::error(&format!(
            "warning: target-pool: skipping mtime restore for `{}` because {} is not clean",
            key.as_str(),
            worktree.display()
        ));
        return Ok(RestoreReport {
            mtimes_restored: 0,
            matched_blobs: 0,
            skipped_blobs: 0,
            skipped_reason: Some("dirty-worktree"),
        });
    }

    let path = manifest_path(pool_dir, key.as_str());
    let Ok(bytes) = fs::read(&path) else {
        return Ok(RestoreReport {
            mtimes_restored: 0,
            matched_blobs: 0,
            skipped_blobs: 0,
            skipped_reason: Some("missing-manifest"),
        });
    };
    let manifest = match serde_json::from_slice::<MtimeManifest>(&bytes) {
        Ok(m) if m.schema_version == MANIFEST_SCHEMA_VERSION => m,
        Ok(other) => {
            output::error(&format!(
                "warning: target-pool: skipping mtime restore for `{}` (unsupported manifest schema_version {})",
                key.as_str(),
                other.schema_version
            ));
            return Ok(RestoreReport {
                mtimes_restored: 0,
                matched_blobs: 0,
                skipped_blobs: 0,
                skipped_reason: Some("corrupt-manifest"),
            });
        }
        Err(err) => {
            output::error(&format!(
                "warning: target-pool: skipping mtime restore for `{}` (corrupt manifest {}: {err})",
                key.as_str(),
                path.display()
            ));
            return Ok(RestoreReport {
                mtimes_restored: 0,
                matched_blobs: 0,
                skipped_blobs: 0,
                skipped_reason: Some("corrupt-manifest"),
            });
        }
    };

    let by_path: BTreeMap<&str, (&str, i64, u32)> = manifest
        .entries
        .iter()
        .map(|entry| {
            (
                entry.path.as_str(),
                (entry.blob_oid.as_str(), entry.mtime_sec, entry.mtime_nsec),
            )
        })
        .collect();

    let current_blobs = git_tracked_regular_blobs(worktree)?;
    let mut mtimes_restored = 0u64;
    let mut matched_blobs = 0u64;
    let mut skipped_blobs = 0u64;

    for (repo_path, current_oid) in current_blobs {
        let Some(&(recorded_oid, want_secs, want_nanos)) = by_path.get(repo_path.as_str()) else {
            skipped_blobs += 1;
            continue;
        };
        if recorded_oid != current_oid {
            skipped_blobs += 1;
            continue;
        }
        matched_blobs += 1;
        let full = worktree.join(&repo_path);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let (cur_secs, cur_nanos) = metadata_mtime(&meta);
        if cur_secs == want_secs && cur_nanos == want_nanos {
            continue;
        }
        if let Some(target_time) = system_time_from_parts(want_secs, want_nanos) {
            open_for_set_times(&full)
                .and_then(|file| file.set_times(FileTimes::new().set_modified(target_time)))
                .with_context(|| format!("restoring mtime on {}", full.display()))?;
            mtimes_restored += 1;
        }
    }

    Ok(RestoreReport {
        mtimes_restored,
        matched_blobs,
        skipped_blobs,
        skipped_reason: None,
    })
}

fn open_for_set_times(path: &Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        File::options().write(true).open(path)
    }
    #[cfg(not(windows))]
    {
        File::open(path)
    }
}

fn write_manifest_atomic(pool_dir: &Path, key: &str, manifest: &MtimeManifest) -> Result<()> {
    let dir = manifests_root(pool_dir);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = manifest_path(pool_dir, key);
    let tmp = dir.join(format!("{key}.json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec(manifest).context("serializing mtime manifest")?;
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &dest).with_context(|| format!("replacing {} atomically", dest.display()))?;
    Ok(())
}

fn is_worktree_clean(worktree: &Path) -> Result<bool> {
    match crate::git::bytes(worktree, &["status", "--porcelain"]) {
        Ok(stdout) => Ok(stdout.is_empty()),
        Err(crate::git::Error::Refused { .. }) => Ok(false),
        Err(err) => {
            Err(err).with_context(|| format!("running git status in {}", worktree.display()))
        }
    }
}

fn git_head_commit(worktree: &Path) -> Result<Option<String>> {
    match crate::git::commit(worktree, "HEAD") {
        Ok(sha) => Ok((!sha.is_empty()).then_some(sha)),
        Err(crate::git::Error::Refused { .. }) => Ok(None),
        Err(err) => Err(err)
            .with_context(|| format!("running git rev-parse HEAD in {}", worktree.display())),
    }
}

/// Parses `git ls-tree -r -z HEAD` into `(repo_path, blob_oid)` for regular tracked files only.
fn git_tracked_regular_blobs(worktree: &Path) -> Result<Vec<(String, String)>> {
    let stdout = crate::git::bytes(worktree, &["ls-tree", "-r", "-z", "HEAD"])
        .with_context(|| format!("running git ls-tree in {}", worktree.display()))?;
    let mut blobs = Vec::new();
    for record in stdout.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab_pos) = record.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let header = std::str::from_utf8(&record[..tab_pos]).unwrap_or("");
        let path_bytes = &record[tab_pos + 1..];
        let Ok(repo_path) = std::str::from_utf8(path_bytes) else {
            continue;
        };
        let mut parts = header.split_whitespace();
        let (Some(mode), Some(kind), Some(oid)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        // Regular files only (100644, 100755); exclude symlinks (120000) and submodules (160000).
        if kind == "blob" && (mode == "100644" || mode == "100755") {
            blobs.push((repo_path.to_owned(), oid.to_owned()));
        }
    }
    Ok(blobs)
}

#[cfg(unix)]
fn metadata_mtime(meta: &fs::Metadata) -> (i64, u32) {
    use std::os::unix::fs::MetadataExt as _;

    let nsec = u32::try_from(meta.mtime_nsec()).unwrap_or(0);
    (meta.mtime(), nsec)
}

#[cfg(not(unix))]
fn metadata_mtime(meta: &fs::Metadata) -> (i64, u32) {
    meta.modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |dur| {
            (
                i64::try_from(dur.as_secs()).unwrap_or(0),
                dur.subsec_nanos(),
            )
        })
}

fn system_time_from_parts(sec: i64, nsec: u32) -> Option<SystemTime> {
    if sec >= 0 {
        let secs = u64::try_from(sec).ok()?;
        UNIX_EPOCH.checked_add(Duration::new(secs, nsec))
    } else {
        let abs_secs = sec.unsigned_abs();
        let base = UNIX_EPOCH.checked_sub(Duration::from_secs(abs_secs))?;
        base.checked_add(Duration::from_nanos(u64::from(nsec)))
    }
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("reading directory {}", dir.display()))?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("reading directory {}", dir.display()))?;
    entries.sort();
    Ok(entries)
}

fn remove_path_best_effort(path: &Path) -> Result<()> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    if meta.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Process::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_git_repo(dir: &Path) {
        git(dir, &["init", "--quiet", "-b", "main"]);
        git(dir, &["config", "user.name", "Test"]);
        git(dir, &["config", "user.email", "test@example.invalid"]);
    }

    fn test_config(root: &Path, max_slots: u32, force_symlink: bool) -> PoolConfig {
        PoolConfig {
            worktree: root.join("merge-gate"),
            pool_dir: root.join("merge-gate-targets"),
            max_slots,
            min_free_gb: 65,
            headroom_gb: 55,
            force_symlink_mode: force_symlink,
        }
    }

    fn slot_count_on_disk(config: &PoolConfig) -> usize {
        let active_dir = if config.force_symlink_mode {
            config.pool_dir.join(ACTIVE_LINK_TARGET)
        } else {
            config.worktree.join("target")
        };
        let active = usize::from(active_dir.is_dir());
        let parked = fs::read_dir(slots_root(&config.pool_dir)).map_or(0, |entries| {
            entries
                .filter_map(Result::ok)
                .filter(|e| e.path().is_dir())
                .count()
        });
        active + parked
    }

    #[test]
    fn slot_key_rejects_traversal_and_reserved_names() {
        for bad in ["", ".", "..", ".hidden", "a/b", "a\\b", "pr 1", "main-seed"] {
            assert!(SlotKey::parse(bad).is_err(), "expected `{bad}` to fail");
        }
        for good in ["pr-4353", "pr-1", "branch_name.v2"] {
            assert!(SlotKey::parse(good).is_ok(), "expected `{good}` to pass");
        }
    }

    #[test]
    fn lru_eviction_and_strict_max_slots_cap_preserve_hot_slots() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 2, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr2 = SlotKey::parse("pr-2").unwrap();
        let pr3 = SlotKey::parse("pr-3").unwrap();

        // Activate pr-1 and write a sentinel artifact.
        let r1 = activate_slot(&cfg, &pr1, 100, 200).unwrap();
        assert_eq!(r1.outcome, ActivationOutcome::Miss);
        assert_eq!(r1.slots_active, 1);
        assert_eq!(slot_count_on_disk(&cfg), 1);
        fs::write(cfg.worktree.join("target/pr1.marker"), b"v1").unwrap();

        // Activate pr-2: pr-1 is parked atomically; peak count = 2.
        let r2 = activate_slot(&cfg, &pr2, 200, 200).unwrap();
        assert_eq!(r2.outcome, ActivationOutcome::Miss);
        assert_eq!(r2.slots_active, 2);
        assert_eq!(slot_count_on_disk(&cfg), 2);
        assert!(!cfg.worktree.join("target/pr1.marker").exists());
        fs::write(cfg.worktree.join("target/pr2.marker"), b"v2").unwrap();

        // Switch back to pr-1: warm hit, pr-1's artifact is restored at canonical path!
        let r1_again = activate_slot(&cfg, &pr1, 300, 200).unwrap();
        assert_eq!(r1_again.outcome, ActivationOutcome::Hit);
        assert_eq!(r1_again.slots_active, 2);
        assert_eq!(
            fs::read_to_string(cfg.worktree.join("target/pr1.marker")).unwrap(),
            "v1"
        );

        // Activate pr-3: pr-2 (epoch 200) is LRU vs pr-1 (epoch 300) -> pr-2 evicted!
        let r3 = activate_slot(&cfg, &pr3, 400, 200).unwrap();
        assert_eq!(r3.outcome, ActivationOutcome::Evicted);
        assert_eq!(r3.evicted, vec!["pr-2"]);
        assert_eq!(r3.slots_active, 2);
        assert_eq!(slot_count_on_disk(&cfg), 2);
        assert!(slot_dir(&cfg.pool_dir, "pr-1").join("pr1.marker").is_file());
        assert!(!slot_dir(&cfg.pool_dir, "pr-2").exists());
    }

    #[test]
    fn disk_headroom_below_threshold_degrades_to_single_slot_and_evicts_parked() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 2, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr2 = SlotKey::parse("pr-2").unwrap();
        let pr3 = SlotKey::parse("pr-3").unwrap();

        activate_slot(&cfg, &pr1, 100, 200).unwrap();
        fs::write(cfg.worktree.join("target/a"), b"1").unwrap();
        activate_slot(&cfg, &pr2, 200, 200).unwrap();
        assert_eq!(slot_count_on_disk(&cfg), 2);

        // Free space drops to 119 GiB (< 65 + 55 = 120 GiB): degrades cleanly to 1 slot.
        let degraded = activate_slot(&cfg, &pr3, 300, 119).unwrap();
        assert_eq!(degraded.outcome, ActivationOutcome::DegradedSingle);
        assert_eq!(degraded.effective_max_slots, 1);
        assert_eq!(degraded.slots_active, 1);
        assert_eq!(degraded.evicted, vec!["pr-1"]);
        assert_eq!(slot_count_on_disk(&cfg), 1);
        assert!(!slot_dir(&cfg.pool_dir, "pr-1").exists());
    }

    #[cfg(unix)]
    #[test]
    fn external_symlink_mode_keeps_canonical_target_symlink_invariant_across_swaps() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 2, true);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr2 = SlotKey::parse("pr-2").unwrap();

        let r1 = activate_slot(&cfg, &pr1, 100, 200).unwrap();
        assert_eq!(r1.storage_mode, StorageMode::ExternalSymlink);
        let link = cfg.worktree.join("target");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            cfg.pool_dir.join(ACTIVE_LINK_TARGET)
        );
        fs::write(link.join("from-pr1"), b"1").unwrap();

        activate_slot(&cfg, &pr2, 200, 200).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!link.join("from-pr1").exists());
        fs::write(link.join("from-pr2"), b"2").unwrap();

        let r1_hit = activate_slot(&cfg, &pr1, 300, 200).unwrap();
        assert_eq!(r1_hit.outcome, ActivationOutcome::Hit);
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(link.join("from-pr1")).unwrap(), "1");
    }

    #[test]
    fn crash_recovery_cleans_in_flight_dirs_and_rebuilds_corrupt_index() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 2, false);
        fs::create_dir_all(&cfg.worktree).unwrap();
        fs::create_dir_all(slots_root(&cfg.pool_dir)).unwrap();

        // Simulate crash mid-park, mid-evict, and corrupt pool.json.
        let stale_park = cfg.pool_dir.join(format!("{IN_FLIGHT_PARK_PREFIX}pr-1"));
        fs::create_dir_all(&stale_park).unwrap();
        fs::write(stale_park.join("saved"), b"ok").unwrap();

        let stale_evict = cfg
            .pool_dir
            .join(format!("{IN_FLIGHT_EVICT_PREFIX}old-999"));
        fs::create_dir_all(&stale_evict).unwrap();
        fs::write(stale_evict.join("trash"), b"x").unwrap();

        fs::write(index_path(&cfg.pool_dir), b"{not valid json").unwrap();

        let pr1 = SlotKey::parse("pr-1").unwrap();
        let report = activate_slot(&cfg, &pr1, 500, 200).unwrap();
        assert_eq!(report.outcome, ActivationOutcome::Hit);
        assert!(!stale_park.exists());
        assert!(!stale_evict.exists());
        assert_eq!(
            fs::read_to_string(cfg.worktree.join("target/saved")).unwrap(),
            "ok"
        );
    }

    #[test]
    fn park_and_restore_mtimes_only_touches_exact_blob_matches_and_fails_closed_on_dirty_or_corrupt()
     {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("merge-gate");
        let pool = dir.path().join("merge-gate-targets");
        fs::create_dir_all(&wt).unwrap();
        init_git_repo(&wt);

        fs::write(wt.join("unchanged.rs"), b"pub fn a() -> u32 { 1 }\n").unwrap();
        fs::write(wt.join("changed.rs"), b"pub fn b() -> u32 { 1 }\n").unwrap();
        git(&wt, &["add", "."]);
        git(&wt, &["commit", "--quiet", "-m", "initial"]);

        // Set deterministic old mtimes on both files.
        let old_time = UNIX_EPOCH + Duration::new(1_700_000_000, 123_000_000);
        for name in ["unchanged.rs", "changed.rs"] {
            open_for_set_times(&wt.join(name))
                .set_times(FileTimes::new().set_modified(old_time))
                .unwrap();
        }
        let expected_old = metadata_mtime(&fs::symlink_metadata(wt.join("unchanged.rs")).unwrap());

        let pr1 = SlotKey::parse("pr-1").unwrap();
        let parked = park_mtimes(&wt, &pool, Some(&pr1), 100).unwrap();
        assert_eq!(parked.files_recorded, 2);
        assert_eq!(parked.skipped_reason, None);

        // Commit a change to `changed.rs` and bump mtime of `unchanged.rs` (simulating checkout).
        let newer_time = UNIX_EPOCH + Duration::new(1_750_000_000, 0);
        fs::write(wt.join("changed.rs"), b"pub fn b() -> u32 { 2 }\n").unwrap();
        git(&wt, &["add", "changed.rs"]);
        git(&wt, &["commit", "--quiet", "-m", "modify changed.rs"]);
        for name in ["unchanged.rs", "changed.rs"] {
            open_for_set_times(&wt.join(name))
                .set_times(FileTimes::new().set_modified(newer_time))
                .unwrap();
        }
        let newer_recorded = metadata_mtime(&fs::symlink_metadata(wt.join("changed.rs")).unwrap());

        // Dirty worktree refuses restore fail-closed.
        fs::write(wt.join("untracked.tmp"), b"dirty").unwrap();
        let dirty_report = restore_mtimes(&wt, &pool, &pr1).unwrap();
        assert_eq!(dirty_report.mtimes_restored, 0);
        assert_eq!(dirty_report.skipped_reason, Some("dirty-worktree"));
        fs::remove_file(wt.join("untracked.tmp")).unwrap();

        // Clean worktree restores ONLY `unchanged.rs` (exact blob match), leaving `changed.rs` newer!
        let restored = restore_mtimes(&wt, &pool, &pr1).unwrap();
        assert_eq!(restored.mtimes_restored, 1);
        assert_eq!(restored.matched_blobs, 1);
        assert_eq!(restored.skipped_blobs, 1);
        assert_eq!(restored.skipped_reason, None);
        assert_eq!(
            metadata_mtime(&fs::symlink_metadata(wt.join("unchanged.rs")).unwrap()),
            expected_old
        );
        assert_eq!(
            metadata_mtime(&fs::symlink_metadata(wt.join("changed.rs")).unwrap()),
            newer_recorded
        );

        // Corrupt manifest fails closed without touching files.
        fs::write(manifest_path(&pool, "pr-1"), b"corrupt").unwrap();
        let corrupt = restore_mtimes(&wt, &pool, &pr1).unwrap();
        assert_eq!(corrupt.mtimes_restored, 0);
        assert_eq!(corrupt.skipped_reason, Some("corrupt-manifest"));
    }

    #[test]
    fn on_merge_promotes_active_slot_to_main_seed_replaces_prior_and_hands_off_to_new_pr() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 2, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr2 = SlotKey::parse("pr-2").unwrap();
        let pr3 = SlotKey::parse("pr-3").unwrap();

        // 1. Activate pr-1 and plant a Cargo artifact.
        activate_slot(&cfg, &pr1, 100, 200).unwrap();
        fs::write(cfg.worktree.join("target/seed-v1.rlib"), b"from-pr1").unwrap();

        // Promote pr-1 on merge -> becomes main-seed atomically.
        let m1 = on_merge_slot(&cfg, &pr1, 150).unwrap();
        assert_eq!(m1.action, OnMergeAction::Promoted);
        assert!(!m1.replaced_prior_seed);
        assert_eq!(m1.slots_remaining, 1);
        assert_eq!(
            m1.seed_dir.as_deref(),
            Some(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).as_path())
        );
        assert!(!cfg.worktree.join("target").exists());
        assert_eq!(
            fs::read_to_string(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).join("seed-v1.rlib"))
                .unwrap(),
            "from-pr1"
        );

        // 2. Brand-new pr-2 arrives -> claims main-seed via O(1) rename with outcome=seed-hit.
        let r2 = activate_slot(&cfg, &pr2, 200, 200).unwrap();
        assert_eq!(r2.outcome, ActivationOutcome::SeedHit);
        assert_eq!(r2.slots_active, 1);
        assert!(!slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).exists());
        assert_eq!(
            fs::read_to_string(cfg.worktree.join("target/seed-v1.rlib")).unwrap(),
            "from-pr1"
        );
        fs::write(cfg.worktree.join("target/seed-v2.rlib"), b"from-pr2").unwrap();

        // Plant a prior stale main-seed alongside active pr-2 to confirm atomic replacement.
        let prior_seed = slot_dir(&cfg.pool_dir, MAIN_SEED_KEY);
        fs::create_dir_all(&prior_seed).unwrap();
        fs::write(prior_seed.join("stale.rlib"), b"old").unwrap();

        let m2 = on_merge_slot(&cfg, &pr2, 250).unwrap();
        assert_eq!(m2.action, OnMergeAction::Promoted);
        assert!(m2.replaced_prior_seed);
        assert_eq!(m2.slots_remaining, 1);
        assert_eq!(slot_count_on_disk(&cfg), 1);
        assert!(
            !slot_dir(&cfg.pool_dir, MAIN_SEED_KEY)
                .join("stale.rlib")
                .exists()
        );
        assert_eq!(
            fs::read_to_string(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).join("seed-v2.rlib"))
                .unwrap(),
            "from-pr2"
        );

        // 3. Brand-new pr-3 claims the replaced main-seed with pr-2's artifact intact.
        let r3 = activate_slot(&cfg, &pr3, 300, 200).unwrap();
        assert_eq!(r3.outcome, ActivationOutcome::SeedHit);
        assert_eq!(
            fs::read_to_string(cfg.worktree.join("target/seed-v2.rlib")).unwrap(),
            "from-pr2"
        );
    }

    #[test]
    fn on_merge_reclaims_slot_when_max_slots_is_one() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 1, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();

        activate_slot(&cfg, &pr1, 100, 200).unwrap();
        fs::write(cfg.worktree.join("target/artifact.rlib"), b"x").unwrap();

        let report = on_merge_slot(&cfg, &pr1, 150).unwrap();
        assert_eq!(report.action, OnMergeAction::Reclaimed);
        assert_eq!(report.slots_remaining, 0);
        assert_eq!(report.seed_dir, None);
        assert_eq!(slot_count_on_disk(&cfg), 0);
        assert!(!cfg.worktree.join("target").exists());
        assert!(!slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).exists());
    }

    fn open_for_set_times(path: &Path) -> File {
        let mut options = fs::OpenOptions::new();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            options.access_mode(FILE_WRITE_ATTRIBUTES);
            if path.is_dir() {
                options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
        }
        #[cfg(not(windows))]
        {
            options.read(true);
        }
        options.open(path).unwrap()
    }

    fn plant_unit(profile: &Path, name: &str, hash: &str, age_hours: u64) -> Vec<PathBuf> {
        let when = SystemTime::now() - Duration::from_hours(age_hours);
        let fp_dir = profile.join(format!(".fingerprint/{name}-{hash}"));
        let deps_dir = profile.join("deps");
        fs::create_dir_all(&fp_dir).unwrap();
        fs::create_dir_all(&deps_dir).unwrap();
        let files = vec![
            fp_dir.join(format!("lib-{name}")),
            fp_dir.join(format!("lib-{name}.json")),
            deps_dir.join(format!("lib{name}-{hash}.rlib")),
        ];
        for file in &files {
            fs::write(file, b"unit-bytes").unwrap();
            open_for_set_times(file)
                .set_times(FileTimes::new().set_accessed(when).set_modified(when))
                .unwrap();
        }
        open_for_set_times(&fp_dir)
            .set_times(FileTimes::new().set_accessed(when).set_modified(when))
            .unwrap();
        files
    }

    #[test]
    fn low_disk_sweep_sweeps_parked_slots_and_evicts_lru_parked_slot_when_still_below_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 3, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr2 = SlotKey::parse("pr-2").unwrap();
        let pr3 = SlotKey::parse("pr-3").unwrap();

        // Populate 3 slots: pr-1 (oldest parked, epoch 100), pr-2 (parked, epoch 200), pr-3 (active, epoch 300).
        activate_slot(&cfg, &pr1, 100, 200).unwrap();
        let pr1_old = plant_unit(
            &cfg.worktree.join("target/debug"),
            "old1",
            "0123456789abcdef",
            30,
        );
        let pr1_recent = plant_unit(
            &cfg.worktree.join("target/debug"),
            "recent1",
            "fedcba9876543210",
            1,
        );

        activate_slot(&cfg, &pr2, 200, 200).unwrap();
        let pr2_old = plant_unit(
            &cfg.worktree.join("target/debug"),
            "old2",
            "1111222233334444",
            30,
        );
        let pr2_recent = plant_unit(
            &cfg.worktree.join("target/debug"),
            "recent2",
            "5555666677778888",
            1,
        );
        let pr2_stress_base = plant_unit(
            &cfg.worktree.join("target/stress-base/debug"),
            "base",
            "9999aaaabbbbcccc",
            72,
        );

        activate_slot(&cfg, &pr3, 300, 200).unwrap();

        // First: free space is 80 GiB (below sweep_line 85 GiB, above evict_line 75 GiB).
        // Unit sweep removes stale units across parked slots, keeps recent units & stress-base, evicts 0 whole slots!
        let sweep_cfg = SweepConfig {
            worktree: cfg.worktree.clone(),
            pool_dir: cfg.pool_dir.clone(),
            sweep_line_gb: 85,
            evict_line_gb: 75,
            keep_hours: 2,
            include_active: false,
            dry_run: false,
            force_symlink_mode: false,
        };
        let first =
            sweep_parked_slots_with_free(&sweep_cfg, SystemTime::now(), |_| Ok(80 * GIB)).unwrap();
        assert_eq!(first.parked_swept, 2);
        assert_eq!(first.units_removed, 2);
        assert_eq!(first.evicted_slots, Vec::<String>::new());
        // Check stale units removed and recent + stress-base preserved in parked dirs.
        for rel in &pr1_old {
            let parked = slot_dir(&cfg.pool_dir, "pr-1")
                .join(rel.strip_prefix(cfg.worktree.join("target")).unwrap());
            assert!(!parked.exists(), "stale pr-1 unit should be swept");
        }
        for rel in &pr1_recent {
            let parked = slot_dir(&cfg.pool_dir, "pr-1")
                .join(rel.strip_prefix(cfg.worktree.join("target")).unwrap());
            assert!(parked.exists(), "recent pr-1 unit must stay");
        }
        for rel in &pr2_old {
            let parked = slot_dir(&cfg.pool_dir, "pr-2")
                .join(rel.strip_prefix(cfg.worktree.join("target")).unwrap());
            assert!(!parked.exists(), "stale pr-2 unit should be swept");
        }
        for rel in pr2_recent.iter().chain(&pr2_stress_base) {
            let parked = slot_dir(&cfg.pool_dir, "pr-2")
                .join(rel.strip_prefix(cfg.worktree.join("target")).unwrap());
            assert!(parked.exists(), "recent/stress-base pr-2 unit must stay");
        }

        // Second: free space starts at 70 GiB (< evict_line 75 GiB) and rises to 105 GiB once pr-1 is evicted.
        let second = sweep_parked_slots_with_free(&sweep_cfg, SystemTime::now(), |_| {
            if slot_dir(&cfg.pool_dir, "pr-1").exists() {
                Ok(70 * GIB)
            } else {
                Ok(105 * GIB)
            }
        })
        .unwrap();
        assert_eq!(second.evicted_slots, vec!["pr-1"]);
        assert_eq!(second.free_gb_after, 105);
        assert!(!slot_dir(&cfg.pool_dir, "pr-1").exists());
        assert!(slot_dir(&cfg.pool_dir, "pr-2").is_dir());
        assert!(cfg.worktree.join("target").is_dir());
    }

    #[test]
    fn sweep_disk_floor_evicts_main_seed_last_even_when_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 4, false);
        let pr1 = SlotKey::parse("pr-1").unwrap();
        let pr3 = SlotKey::parse("pr-3").unwrap();

        // Create main-seed at an OLDER timestamp (10) than pr-1 (50) and pr-2 (60).
        activate_slot(&cfg, &pr1, 10, 200).unwrap();
        on_merge_slot(&cfg, &pr1, 10).unwrap(); // creates main-seed with last_used_epoch=10
        assert!(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).is_dir());

        // Now populate pr-1 (epoch 50), pr-2 (epoch 60), and active pr-3 (epoch 70).
        // Park pr-1 and pr-2 without claiming main-seed by writing slots directly via index.
        let mut index = load_index(&cfg.pool_dir);
        for (key, epoch) in [("pr-1", 50_u64), ("pr-2", 60_u64)] {
            fs::create_dir_all(slot_dir(&cfg.pool_dir, key)).unwrap();
            index.slots.insert(
                key.to_owned(),
                SlotRecord {
                    last_used_epoch: epoch,
                    head_commit: None,
                },
            );
        }
        index.active_key = Some(pr3.as_str().to_owned());
        save_index(&cfg.pool_dir, &index).unwrap();
        fs::create_dir_all(cfg.worktree.join("target")).unwrap();

        let sweep_cfg = SweepConfig {
            worktree: cfg.worktree.clone(),
            pool_dir: cfg.pool_dir.clone(),
            sweep_line_gb: 85,
            evict_line_gb: 75,
            keep_hours: 2,
            include_active: false,
            dry_run: false,
            force_symlink_mode: false,
        };
        // Keep free space below evict_line_gb until all 3 parked slots are evicted so we observe full order.
        let report = sweep_parked_slots_with_free(&sweep_cfg, SystemTime::now(), |_| {
            if slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).exists() {
                Ok(50 * GIB)
            } else {
                Ok(100 * GIB)
            }
        })
        .unwrap();
        assert_eq!(
            report.evicted_slots,
            vec!["pr-1", "pr-2", MAIN_SEED_KEY],
            "main-seed must be evicted strictly last despite having the oldest last_used_epoch"
        );
    }

    #[test]
    fn prune_closed_evicts_only_parked_closed_or_merged_prs_and_keeps_active_open_and_seed() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 4, false);
        let pr1 = SlotKey::parse("pr-101").unwrap();
        let pr2 = SlotKey::parse("pr-102").unwrap();
        let pr3 = SlotKey::parse("pr-103").unwrap();
        let pr4 = SlotKey::parse("pr-104").unwrap();

        activate_slot(&cfg, &pr1, 100, 200).unwrap();
        on_merge_slot(&cfg, &pr1, 110).unwrap(); // creates main-seed
        activate_slot(&cfg, &pr2, 200, 200).unwrap(); // claims main-seed as pr-102
        // Re-create a main-seed beside parked pr-102 and pr-103, with pr-104 active.
        activate_slot(&cfg, &pr3, 300, 200).unwrap();
        activate_slot(&cfg, &pr4, 400, 200).unwrap();
        fs::create_dir_all(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY)).unwrap();

        let active_path = cfg.worktree.join("target");
        let report =
            prune_closed_slots_with_probe(&cfg.pool_dir, &active_path, false, |num| match num {
                102 | 104 => PrState::ClosedOrMerged, // 104 is active, so must never be pruned
                103 => PrState::Open,
                _ => PrState::Unknown,
            })
            .unwrap();

        assert_eq!(report.pruned, vec!["pr-102"]);
        assert_eq!(report.checked, 2);
        assert!(!slot_dir(&cfg.pool_dir, "pr-102").exists());
        assert!(slot_dir(&cfg.pool_dir, "pr-103").is_dir());
        assert!(slot_dir(&cfg.pool_dir, MAIN_SEED_KEY).is_dir());
        assert!(active_path.is_dir());
    }

    #[test]
    fn slot_key_deserialization_and_pool_recovery_reject_path_traversal_keys() {
        // 1. `SlotKey` JSON deserialization must run `SlotKey::parse` via `try_from`.
        for bad in [
            "\"../escape\"",
            "\"..\"",
            "\"\"",
            "\"main-seed\"",
            "\".hidden\"",
        ] {
            assert!(
                serde_json::from_str::<SlotKey>(bad).is_err(),
                "SlotKey must reject {bad}"
            );
        }
        assert_eq!(
            serde_json::from_str::<SlotKey>("\"pr-4360\"")
                .unwrap()
                .as_str(),
            "pr-4360"
        );

        // 2. Malicious `pool.json` keys and `.in-flight-*` entries must never touch external sentinels or `slots/`.
        let dir = tempfile::tempdir().unwrap();
        let cfg = test_config(dir.path(), 3, false);
        fs::create_dir_all(slots_root(&cfg.pool_dir)).unwrap();
        fs::create_dir_all(manifests_root(&cfg.pool_dir)).unwrap();
        let sentinel_dir = dir.path().join("escape");
        fs::create_dir_all(&sentinel_dir).unwrap();
        fs::write(sentinel_dir.join("keep.txt"), b"must-survive").unwrap();
        let sentinel_manifest = cfg.pool_dir.join("escape.json");
        fs::write(&sentinel_manifest, b"must-survive").unwrap();

        let poisoned = serde_json::json!({
            "schema_version": POOL_SCHEMA_VERSION,
            "active_key": "../escape",
            "active_last_used_epoch": 1,
            "active_head_commit": null,
            "slots": {
                "../escape": { "last_used_epoch": 1, "head_commit": null },
                "..": { "last_used_epoch": 2, "head_commit": null },
                "": { "last_used_epoch": 3, "head_commit": null }
            }
        });
        fs::write(index_path(&cfg.pool_dir), poisoned.to_string()).unwrap();
        fs::create_dir_all(cfg.pool_dir.join(format!("{IN_FLIGHT_ACTIVATE_PREFIX}.."))).unwrap();
        fs::create_dir_all(cfg.pool_dir.join(IN_FLIGHT_PARK_PREFIX)).unwrap();

        let pr = SlotKey::parse("pr-77").unwrap();
        activate_slot(&cfg, &pr, 500, 200).unwrap();

        assert!(
            sentinel_dir.join("keep.txt").is_file(),
            "external sentinel dir must stay intact"
        );
        assert!(
            sentinel_manifest.is_file(),
            "external sentinel manifest must stay intact"
        );
        assert!(
            slots_root(&cfg.pool_dir).is_dir(),
            "pool/slots directory itself must stay intact"
        );
        assert!(
            !cfg.pool_dir
                .join(format!("{IN_FLIGHT_ACTIVATE_PREFIX}.."))
                .exists(),
            "invalid in-flight activate dir must be discarded"
        );
        assert!(
            !cfg.pool_dir.join(IN_FLIGHT_PARK_PREFIX).exists(),
            "invalid empty-key in-flight park dir must be discarded"
        );
        let loaded = load_index(&cfg.pool_dir);
        assert_eq!(loaded.active_key.as_deref(), Some("pr-77"));
        assert!(loaded.slots.is_empty());
    }

    #[test]
    fn target_pool_reads_settings_from_environment_without_process_env() {
        use std::ffi::OsString;

        let env = Environment::of(&[
            (
                OsString::from("GOODFETCH_GATE_TARGET_CACHE_DIR"),
                OsString::from("/tmp/custom-target-pool"),
            ),
            (
                OsString::from("GOODFETCH_GATE_TARGET_SLOTS"),
                OsString::from("5"),
            ),
            (
                OsString::from("GOODFETCH_GATE_MIN_FREE_GB"),
                OsString::from("40"),
            ),
            (
                OsString::from("GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB"),
                OsString::from("18"),
            ),
            (
                OsString::from("GOODFETCH_GATE_TARGET_SYMLINK_MODE"),
                OsString::from("1"),
            ),
        ]);
        let worktree = Path::new("/tmp/some-worktree");
        assert_eq!(
            resolve_pool_dir(worktree, None, &env),
            PathBuf::from("/tmp/custom-target-pool")
        );
        assert_eq!(
            resolve_pool_dir(worktree, Some(Path::new("/tmp/explicit")), &env),
            PathBuf::from("/tmp/explicit")
        );
        assert_eq!(
            resolve_u32_setting(
                None,
                env.target_pool_env.max_slots.as_deref(),
                "GOODFETCH_GATE_TARGET_SLOTS",
                DEFAULT_MAX_SLOTS,
            )
            .unwrap(),
            5
        );
        assert_eq!(
            resolve_u64_setting(
                None,
                env.target_pool_env.min_free_gb.as_deref(),
                "GOODFETCH_GATE_MIN_FREE_GB",
                DEFAULT_MIN_FREE_GB,
            )
            .unwrap(),
            40
        );
        assert_eq!(
            resolve_u64_setting(
                None,
                env.target_pool_env.headroom_gb.as_deref(),
                "GOODFETCH_GATE_TARGET_SLOT_HEADROOM_GB",
                DEFAULT_HEADROOM_GB,
            )
            .unwrap(),
            18
        );
        assert!(force_symlink_from_env(false, &env));
    }

    #[test]
    fn git_helpers_use_crate_git_and_handle_clean_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("repo");
        fs::create_dir_all(&wt).unwrap();
        let run_git = |args: &[&str]| {
            let status = crate::git::command(&wt).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test"]);
        fs::write(wt.join("hello.txt"), b"hello\n").unwrap();
        run_git(&["add", "hello.txt"]);
        run_git(&["commit", "-q", "-m", "init"]);

        assert!(is_worktree_clean(&wt).unwrap());
        let head = git_head_commit(&wt).unwrap();
        assert!(head.is_some());
        let blobs = git_tracked_regular_blobs(&wt).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs[0].0, "hello.txt");
    }

    #[test]
    fn parse_mountinfo_contains_handles_standard_bind_submount_escaped_and_prefixes() {
        let mountinfo = "\
24 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
512 24 8:1 /srv/cache /Users/jb/Dev/goodfetch/.claude/worktrees/merge-gate/target rw,relatime shared:1 - ext4 /dev/sda1 rw
513 24 8:2 / /mnt/with\\040space/target rw,relatime - ext4 /dev/sdb1 rw
514 24 8:2 / /mnt/tab\\011nl\\012and\\134slash rw,relatime - ext4 /dev/sdb1 rw
515 24 8:2 / /foo rw,relatime - ext4 /dev/sdb1 rw
516 24 8:2 / /a/b/sub rw,relatime - ext4 /dev/sdb1 rw
";
        assert!(parse_mountinfo_contains(mountinfo, Path::new("/")));
        assert!(parse_mountinfo_contains(
            mountinfo,
            Path::new("/Users/jb/Dev/goodfetch/.claude/worktrees/merge-gate/target"),
        ));
        assert!(parse_mountinfo_contains(
            mountinfo,
            Path::new("/mnt/with space/target"),
        ));
        assert!(parse_mountinfo_contains(
            mountinfo,
            Path::new("/mnt/tab\tnl\nand\\slash"),
        ));
        assert!(parse_mountinfo_contains(mountinfo, Path::new("/foo")));
        assert!(parse_mountinfo_contains(mountinfo, Path::new("/a/b")));
        assert!(parse_mountinfo_contains(mountinfo, Path::new("/a/b/sub")));
        assert!(!parse_mountinfo_contains(mountinfo, Path::new("/foobar")));
        assert!(!parse_mountinfo_contains(
            mountinfo,
            Path::new("/Users/jb/Dev/goodfetch/.claude/worktrees/merge-gate/target-other"),
        ));
        assert!(!parse_mountinfo_contains(
            mountinfo,
            Path::new("/a/b-other"),
        ));
        assert!(!parse_mountinfo_contains(
            mountinfo,
            Path::new("/mnt/with\\040space/target"),
        ));
    }

    #[test]
    fn prepare_active_path_refuses_mount_point_without_deleting_contents() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        let pool = dir.path().join("pool");
        let wt_target = wt.join("target");
        let pool_active = pool.join(ACTIVE_LINK_TARGET);
        fs::create_dir_all(&wt_target).unwrap();
        fs::create_dir_all(&pool_active).unwrap();
        let wt_sentinel = wt_target.join("sentinel.txt");
        let pool_sentinel = pool_active.join("active-sentinel.txt");
        fs::write(&wt_sentinel, b"do not wipe").unwrap();
        fs::write(&pool_sentinel, b"do not wipe active").unwrap();

        for mode in [StorageMode::SameFs, StorageMode::ExternalSymlink] {
            let err = prepare_active_path_with(&wt, &pool, mode, |path| Ok(path == wt_target))
                .expect_err("worktree target mount point must fail closed");
            let msg = err.to_string();
            assert!(
                msg.contains(&wt_target.display().to_string()),
                "error must name mount point: {msg}"
            );
            assert!(
                msg.contains("sudo umount"),
                "error must advise `sudo umount`: {msg}"
            );
            assert!(
                wt_sentinel.is_file(),
                "mount-point guard must not delete anything inside target ({mode:?})"
            );
            assert_eq!(fs::read(&wt_sentinel).unwrap(), b"do not wipe");
        }

        let err = prepare_active_path_with(&wt, &pool, StorageMode::ExternalSymlink, |path| {
            Ok(path == pool_active)
        })
        .expect_err("pool active mount point must fail closed in ExternalSymlink mode");
        let msg = err.to_string();
        assert!(
            msg.contains(&pool_active.display().to_string()),
            "error must name pool active mount point: {msg}"
        );
        assert!(
            msg.contains("sudo umount"),
            "error must advise `sudo umount`: {msg}"
        );
        assert!(
            wt_sentinel.is_file(),
            "pool active mount-point guard must not delete worktree target before failing"
        );
        assert!(
            pool_sentinel.is_file(),
            "pool active mount-point guard must not delete anything inside pool active"
        );
        assert_eq!(fs::read(&pool_sentinel).unwrap(), b"do not wipe active");
    }
}
