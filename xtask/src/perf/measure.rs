//! Measuring the base, head, and pinned reference in one job on one runner
//! (ADR 0071, amended 2026-12-04), in two steps so the job can deny outbound
//! traffic between them (ADR 0043):
//!
//! - **build**, before the deny: moves the base's own worktree, which stays
//!   from one build to the next beside the output folder, to the base, so
//!   Git rewrites only the files the base changed and Cargo rebuilds only
//!   what they reach; checks the host-local multi-entry cache for base and
//!   pinned reference targets; and builds the active trees either concurrently
//!   when granted `>= 24` cores (splitting `CARGO_BUILD_JOBS` statically with
//!   fail-fast sibling cancellation) or sequentially on `< 24` cores (head,
//!   then base, then reference) to avoid thin-LTO contention.
//! - **run**, under the deny: schedules all uncached base, head, and reference
//!   targets in ONE bounded wait-any token pool (ordered longest-first,
//!   reserving `min(8, budget)` tokens with `GUNGRAUN_PARALLEL=P` for
//!   `goodfetch-frontier/heap`), each in an isolated per-target `GUNGRAUN_HOME`
//!   without `--save-baseline`/`--baseline` so `xtask` joins `base.jsonl` and
//!   `head.jsonl` on `(benchmark_id, figure)` directly. New benchmarks run 20
//!   admission passes filtered by benchmark module path (`--bench <name> --
//!   <filter>`). Emits a tail marker (`goodfetch-perf-tail-active <=2`) when
//!   the pool drains to at most two active processes.
//!
//! Size: one concern, the paired base/head/reference build-and-run
//! orchestrator for `xtask perf` (ADR 0071), sharing the plan schema, worktree
//! management, bounded wait-any pool, multi-entry cache integration, and
//! parallel build coordination across `build` and `run`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-process, blocking-fs and thread bans target async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI tool outside loom-tested async crates (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read, Write as _};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{child_cargo, gate_key, git, metadata, output};

use super::{BENCH_FEATURE_UNIFIER_MANIFEST, BENCH_FEATURE_UNIFIER_PACKAGE};

use super::budget;
use super::gungraun;
use super::protocol;
use super::reference;
use super::reference_cache::{self, CacheEntry, CacheHits, HostFingerprint, Lookup, TreePosition};

/// The output folder, under the workspace's `target/`.
pub(crate) const OUT: &str = "target/perf";
/// Where the job's JUnit files are uploaded from; the reports join them.
const JUNIT: &str = "target/junit";
/// The size-limit configuration whose presence turns size-limit on.
const SIZE_LIMIT_CONFIG: &str = ".size-limit.json";
/// `package.json` script that builds gitignored `size-limit` inputs before
/// egress deny.
const SIZE_LIMIT_PREPARE_SCRIPT: &str = "size-limit:prepare";
/// The base's target folder, inside the workspace's.
pub(crate) const BASE_TARGET: &str = "perf-base";
/// The base's worktree, relative to the repository.
const BASE_TREE: &str = "target/perf-base-tree";
/// The reference build's target folder, inside the workspace's, for the
/// base's reason.
const REFERENCE_TARGET: &str = "perf-reference";
/// Subdirectory inside each side's target directory holding isolated
/// production-only (`--profile bench --features executable`, zero
/// `[dev-dependencies]` feature unification) startup executables (#4437).
const STARTUP_ISOLATED_TARGET: &str = "perf-startup-isolated";
/// Environment variable pointing `goodfetch-collie/startup` at its isolated
/// production-only executable built by `xtask perf build` (#4437).
const STARTUP_COLLIE_BIN_ENV: &str = "GOODFETCH_PERF_STARTUP_COLLIE_BIN";
/// Environment variable pointing `goodfetch-foxhound/startup` at its isolated
/// production-only executable built by `xtask perf build` (#4437).
const STARTUP_FOXHOUND_BIN_ENV: &str = "GOODFETCH_PERF_STARTUP_FOXHOUND_BIN";

/// Environment variable overriding the core/token budget for `perf build` and
/// `perf run`.
const PERF_JOBS_ENV: &str = "GOODFETCH_PERF_JOBS";
/// Environment variable enabling cache shadow verification (`1` measures on
/// cache hit and fails loudly on `> 0.5%` diff).
const CACHE_SHADOW_ENV: &str = "GOODFETCH_PERF_CACHE_SHADOW";
/// Environment variable skipping auxiliary (`size-limit` and `protocol`)
/// preparation and measurement on secondary perf shards (`1`, `true`, `yes`).
const SKIP_AUX_ENV: &str = "GOODFETCH_PERF_SKIP_AUX";
/// Environment variable cleared on every `xtask perf` Cargo command so
/// Callgrind symbol-naming builds never leak into `perf` runs.
const CALLGRIND_NAMES_ENV: &str = "GOODFETCH_CALLGRIND_NAMES";
/// Minimum granted cores required before building `[head]`, `[base]`, and
/// `[reference]` trees concurrently.
const PARALLEL_BUILD_MIN_CORES: usize = 24;
/// Estimated peak RAM per concurrent Cargo bench build tree (thin-LTO link +
/// rustc RSS), used to cap concurrent waves without triggering OOM (#4441).
const PARALLEL_BUILD_MEM_PER_TREE_GIB: u64 = 30;
/// Host RAM headroom reserved outside concurrent `xtask perf build` waves (#4441),
/// staying above `constrained-shuffled`'s `MemoryHigh=32G` plus OS/slab overhead.
const PARALLEL_BUILD_MEM_HEADROOM_GIB: u64 = 40;
/// Longest-running heap target granted inner `GUNGRAUN_PARALLEL` tokens.
const FRONTIER_HEAP_TARGET: &str = "goodfetch-frontier/heap";
/// Maximum inner parallelism reserved by [`FRONTIER_HEAP_TARGET`].
const FRONTIER_HEAP_MAX_PARALLEL: usize = 8;
/// Maximum available host RAM (in GiB) at which `xtask perf run` (when
/// `GOODFETCH_PERF_JOBS` is unset) serializes heavy `goodfetch-foxhound/*` and
/// `*/heap` DHAT jobs to 1 at a time to avoid OOM on 16 GiB hosted runners.
const LOW_MEM_POOL_THRESHOLD_GIB: u64 = 24;
/// Shadow-mode mismatch tolerance in basis points (`50` = `0.50%`).
const SHADOW_TOLERANCE_BASIS_POINTS: u64 = 50;
/// Active-token threshold at which the measurement pool announces its tail.
pub(crate) const TAIL_ACTIVE_THRESHOLD: usize = 2;
/// Stderr marker emitted once when `pending.is_empty() && used_tokens <= 2`
/// (or at loop drain if the final job held more than 2 tokens).
pub(crate) const TAIL_ACTIVE_MARKER: &str = "goodfetch-perf-tail-active <=2";

/// Options controlling `xtask perf build` walkback and host-local caching
/// (amended ADR 0071, #4161 / W2-C).
pub(crate) struct BuildOptions<'a> {
    pub(crate) base: &'a str,
    pub(crate) targets: &'a [String],
    pub(crate) all_head_targets: Option<Vec<String>>,
    pub(crate) records: Option<&'a Path>,
    pub(crate) reference_cache: Option<&'a Path>,
    pub(crate) fingerprint: Option<HostFingerprint>,
    pub(crate) mem_available_gib: Option<u64>,
}

/// Function that runs `size-limit --json` in a worktree via `NODE_PATH`
/// without creating `node_modules` symlinks and enforces configured ceilings.
pub(crate) type BundleRunner = fn(&Path, &Path, &Path) -> Result<PathBuf>;

/// Options controlling `xtask perf run` host-local caching and bundle measurement.
pub(crate) struct RunOptions<'a> {
    pub(crate) reference_cache: Option<&'a Path>,
    pub(crate) fingerprint: Option<HostFingerprint>,
    pub(crate) size_limit: BundleRunner,
}

/// What `build` prepared, for `run`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// The resolved base commit (walked back to `perf.base` when gate records
    /// show an earlier last-green `perf` checkpoint).
    base: String,
    /// `HEAD` commit observed during `xtask perf build` (`H3-D`); `perf run`
    /// fails closed if the working tree's `HEAD` changed since `build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_commit: Option<String>,
    /// `<crate>/<bench target>`, as `xtask affected` selects them.
    head_targets: Vec<String>,
    /// The selected targets the base has too.
    base_targets: Vec<String>,
    /// Subset of `base_targets` whose compilation `build` skipped due to a
    /// host-local commit-cache hit.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    base_cached_targets: BTreeSet<String>,
    /// SHA-256 digests of compiled head bench executables, keyed by target.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    head_executable_hashes: BTreeMap<String, String>,
    target_directory: PathBuf,
    /// The pinned reference build, when one is pinned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<Reference>,
    /// Host-local cache path used for perf results caching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference_cache: Option<PathBuf>,
    /// Host fingerprint observed during `build`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<HostFingerprint>,
}

/// The pinned reference build, as `build` checked it out (or matched in the
/// host-local cache).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    commit: String,
    /// The selected targets it has too.
    targets: Vec<String>,
    /// Selected HEAD targets checked against `commit` that do not exist in the
    /// reference tree, recorded in the cache so future runs do not miss on them.
    #[serde(default)]
    absent_targets: BTreeSet<String>,
    /// True when `build` found a valid host-local cache entry and skipped
    /// checking out and compiling the reference build.
    #[serde(default)]
    cached: bool,
}

impl Plan {
    /// The base's own target folder. Cargo names a workspace member's
    /// artifacts by its path relative to the workspace root, so the base's
    /// and the head's would overwrite each other in one folder, and a head
    /// file older than the base's build would be taken as built.
    fn base_target_directory(&self) -> PathBuf {
        self.target_directory.join(BASE_TARGET)
    }
}

/// The reports `run` wrote, relative to the workspace.
pub(crate) struct Reports {
    pub(crate) base: PathBuf,
    pub(crate) head: PathBuf,
    pub(crate) admission: Option<PathBuf>,
    pub(crate) size_base: Option<PathBuf>,
    pub(crate) size_head: Option<PathBuf>,
    pub(crate) protocol_base: Option<PathBuf>,
    pub(crate) protocol_head: Option<PathBuf>,
    pub(crate) reference: Option<PathBuf>,
    pub(crate) size_reference: Option<PathBuf>,
    pub(crate) protocol_reference: Option<PathBuf>,
}

fn out(root: &Path) -> PathBuf {
    root.join(OUT)
}

/// The base's worktree, kept from one build to the next outside the output
/// folder each build clears.
fn base_tree(root: &Path) -> PathBuf {
    root.join(BASE_TREE)
}

fn reference_tree(root: &Path) -> PathBuf {
    out(root).join("reference")
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PerfJobsBudget {
    cores: usize,
    explicit: bool,
}

/// Core/token budget for `xtask perf`: `GOODFETCH_PERF_JOBS` when set, else
/// `available_parallelism()`.
fn perf_jobs_budget() -> Result<PerfJobsBudget> {
    match std::env::var(PERF_JOBS_ENV) {
        Ok(raw) if !raw.trim().is_empty() => {
            let parsed: usize = raw.trim().parse().with_context(|| {
                format!("{PERF_JOBS_ENV} must be a positive integer, got `{raw}`")
            })?;
            if parsed == 0 {
                bail!("{PERF_JOBS_ENV} must be at least 1, got 0");
            }
            Ok(PerfJobsBudget {
                cores: parsed,
                explicit: true,
            })
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(PerfJobsBudget {
            cores: std::thread::available_parallelism().map_or(1, NonZeroUsize::get),
            explicit: false,
        }),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{PERF_JOBS_ENV} is not valid UTF-8")
        }
    }
}

fn parse_bool_env_value(name: &str, value: Option<&str>) -> Result<bool> {
    match value.map(str::trim) {
        None | Some("" | "0" | "false" | "no") => Ok(false),
        Some("1" | "true" | "yes") => Ok(true),
        Some(other) => bail!("{name} must be 0 or 1, got `{other}`"),
    }
}

fn parse_bool_env(name: &str) -> Result<bool> {
    match std::env::var(name) {
        Ok(raw) => parse_bool_env_value(name, Some(&raw)),
        Err(std::env::VarError::NotPresent) => Ok(false),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{name} is not valid UTF-8")
        }
    }
}

/// Whether `GOODFETCH_PERF_CACHE_SHADOW=1` shadow verification is enabled.
fn cache_shadow_enabled() -> Result<bool> {
    parse_bool_env(CACHE_SHADOW_ENV)
}

/// Whether `GOODFETCH_PERF_SKIP_AUX=1` skips auxiliary (`size-limit` and
/// `protocol`) preparation and measurement.
fn skip_aux_enabled() -> Result<bool> {
    parse_bool_env(SKIP_AUX_ENV)
}

/// Resolves `base` against optional gate `records`, walking back to `perf.base`
/// (the last green full/T3 `perf` checkpoint verified with ADR 0135's
/// HMAC-SHA256 gate key) when earlier quick merges landed between the last
/// green `perf` run and `base` (amended ADR 0071, #4161).
pub(crate) fn resolve_perf_base(root: &Path, base: &str, records: Option<&Path>) -> Result<String> {
    let base_commit = git::commit(root, base)?;
    let Some(records) = records else {
        return Ok(base_commit);
    };
    Ok(gate_key::resolve_signed_perf_base(root, &base_commit, records)?.unwrap_or(base_commit))
}

/// Checks out `base` (walked back to `perf.base` when `options.records` is
/// given), and the reference build when one is pinned and not cached locally,
/// and builds their and the head's `targets`.
pub(crate) fn build(cargo: &OsStr, root: &Path, options: &BuildOptions<'_>) -> Result<()> {
    let budget = perf_jobs_budget()?;
    let granted_cores = budget.cores;
    let shadow = cache_shadow_enabled()?;
    let skip_aux = skip_aux_enabled()?;
    let commit = resolve_perf_base(root, options.base, options.records)?;
    let head_commit = git::commit(root, "HEAD").context("resolving HEAD commit for perf plan")?;
    let targets = options.targets;
    let ref_commit = reference::pinned(root)?
        .map(|revision| {
            git::commit(root, &revision)
                .with_context(|| format!("resolving the revision {} pins", reference::PIN_FILE))
        })
        .transpose()?;
    remove_reference_tree(root)?;
    let out = out(root);
    if out.exists() {
        std::fs::remove_dir_all(&out).with_context(|| format!("removing {}", out.display()))?;
    }
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let tree = base_tree(root);
    move_tree(root, &tree, &commit)?;
    let (head_packages, target_directory) = metadata::packages_and_target_directory(cargo, root)?;
    let cache_path = options.reference_cache.map_or_else(
        || reference_cache::default_path(&target_directory),
        Path::to_path_buf,
    );
    let fingerprint = options
        .fingerprint
        .clone()
        .unwrap_or_else(|| HostFingerprint::detect(root));
    let base_targets =
        resolve_base_targets(cargo, &tree, targets, options.all_head_targets.as_deref())?;
    let (base_cached_targets, base_build_targets) =
        partition_cached_base_targets(&cache_path, &commit, &base_targets, &fingerprint, shadow);

    let mem_available_gib = resolve_mem_available_gib(options.mem_available_gib);
    let (reference, head_stdout) = if granted_cores >= PARALLEL_BUILD_MIN_CORES {
        build_trees_parallel(
            cargo,
            root,
            &tree,
            &target_directory,
            targets,
            &base_build_targets,
            ref_commit.as_deref(),
            &cache_path,
            &fingerprint,
            budget,
            mem_available_gib,
            shadow,
            skip_aux,
        )?
    } else {
        build_trees_serial(
            cargo,
            root,
            &tree,
            &target_directory,
            targets,
            &base_build_targets,
            ref_commit.as_deref(),
            &cache_path,
            &fingerprint,
            budget,
            shadow,
            skip_aux,
        )?
    };

    if !skip_aux {
        let head_xtask = std::env::var_os("GOODFETCH_XTASK_BIN")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::current_exe().ok());
        prepare_size_limit_trees_with(
            OsStr::new("pnpm"),
            root,
            &tree,
            reference.as_ref(),
            &target_directory,
            head_xtask.as_deref(),
        )?;
    }

    let head_executable_hashes =
        hash_head_executables_from_messages(&head_packages, root, targets, &head_stdout)?;

    let plan = Plan {
        base: commit,
        head_commit: Some(head_commit),
        head_targets: targets.to_vec(),
        base_targets,
        base_cached_targets,
        head_executable_hashes,
        target_directory,
        reference,
        reference_cache: Some(cache_path),
        fingerprint: Some(fingerprint),
    };
    std::fs::write(out.join("plan.json"), serde_json::to_vec_pretty(&plan)?)
        .context("writing the plan")?;
    Ok(())
}

/// Every bench target the base has in a selected crate, so a target the change
/// renamed or removed is still measured on the base (ADR 0134). When
/// `all_head_targets` is provided (sharded runs that may split one crate across
/// shards), each shard includes its own targets plus any base target missing
/// from `all_head_targets` iff this shard owns the crate's lexicographically
/// first target in `all_head_targets`.
fn resolve_base_targets(
    cargo: &OsStr,
    tree: &Path,
    targets: &[String],
    all_head_targets: Option<&[String]>,
) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let base_catalog = bench_targets(cargo, tree)?;
    select_base_targets(base_catalog, targets, all_head_targets)
}

fn select_base_targets(
    base_catalog: BTreeSet<String>,
    targets: &[String],
    all_head_targets: Option<&[String]>,
) -> Result<Vec<String>> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let shard_crates: BTreeSet<&str> = targets
        .iter()
        .filter_map(|target| target.split_once('/').map(|(package, _)| package))
        .collect();
    let Some(all_head) = all_head_targets else {
        return Ok(base_catalog
            .into_iter()
            .filter(|target| {
                target
                    .split_once('/')
                    .is_some_and(|(package, _)| shard_crates.contains(package))
            })
            .collect());
    };
    let shard_targets: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
    let all_head_set: BTreeSet<&str> = all_head.iter().map(String::as_str).collect();
    for target in targets {
        anyhow::ensure!(
            all_head_set.contains(target.as_str()),
            "selected bench target `{target}` is missing from --all-head-targets"
        );
    }
    let mut crate_first_head: BTreeMap<&str, &str> = BTreeMap::new();
    for target in all_head {
        if let Some((package, _)) = target.split_once('/')
            && shard_crates.contains(package)
        {
            crate_first_head
                .entry(package)
                .and_modify(|first| {
                    if target.as_str() < *first {
                        *first = target.as_str();
                    }
                })
                .or_insert(target.as_str());
        }
    }
    let removed_owner_crates: BTreeSet<&str> = crate_first_head
        .into_iter()
        .filter_map(|(package, first)| shard_targets.contains(first).then_some(package))
        .collect();
    Ok(base_catalog
        .into_iter()
        .filter(|target| {
            let Some((package, _)) = target.split_once('/') else {
                return false;
            };
            if !shard_crates.contains(package) {
                return false;
            }
            shard_targets.contains(target.as_str())
                || (!all_head_set.contains(target.as_str())
                    && removed_owner_crates.contains(package))
        })
        .collect())
}

fn partition_cached_base_targets(
    cache_path: &Path,
    commit: &str,
    base_targets: &[String],
    fingerprint: &HostFingerprint,
    shadow: bool,
) -> (BTreeSet<String>, Vec<String>) {
    let mut cached = BTreeSet::new();
    let mut to_build = Vec::new();
    for target in base_targets {
        let hit = !shadow
            && reference_cache::lookup_commit_target(
                cache_path,
                commit,
                target,
                TreePosition::Base,
                fingerprint,
            )
            .is_some();
        if hit {
            cached.insert(target.clone());
        } else {
            to_build.push(target.clone());
        }
    }
    (cached, to_build)
}

fn read_mem_available_gib() -> Option<u64> {
    crate::environment::read_mem_available_gib()
}

fn resolve_mem_available_gib(override_gib: Option<u64>) -> Option<u64> {
    resolve_mem_available_gib_with(override_gib, read_mem_available_gib)
}

fn resolve_mem_available_gib_with(
    override_gib: Option<u64>,
    read_live: impl FnOnce() -> Option<u64>,
) -> Option<u64> {
    override_gib.or_else(read_live)
}

/// Maximum number of perf build trees (`[head]`, `[base]`, `[reference]`)
/// allowed to compile concurrently given `active_trees`, `granted_cores`, and
/// currently available host RAM (`mem_available_gib`).
///
/// Requires `>= 24` cores plus `40 GiB` headroom + `30 GiB` per concurrent
/// tree (`>= 130 GiB` -> 3, `>= 100 GiB` -> 2, `< 100 GiB` or unknown -> 1).
fn max_parallel_perf_trees(
    active_trees: usize,
    granted_cores: usize,
    mem_available_gib: Option<u64>,
) -> usize {
    if active_trees <= 1 {
        return active_trees;
    }
    if granted_cores < PARALLEL_BUILD_MIN_CORES {
        return 1;
    }
    let Some(avail_gib) = mem_available_gib else {
        return 1;
    };
    let budget_gib = avail_gib.saturating_sub(PARALLEL_BUILD_MEM_HEADROOM_GIB);
    let mem_cap =
        usize::try_from(budget_gib / PARALLEL_BUILD_MEM_PER_TREE_GIB).unwrap_or(usize::MAX);
    mem_cap.clamp(1, active_trees)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum BuildTree {
    Head,
    Base,
    Reference,
}

/// Resolves the `CARGO_BUILD_JOBS` override for sequential (`< 24` cores) perf
/// tree builds.
///
/// - When `GOODFETCH_PERF_JOBS` is explicitly set (`explicit_perf_jobs`),
///   enforces `Some(granted_cores.max(1))`.
/// - When `GOODFETCH_PERF_JOBS` is unset and the caller explicitly set
///   `CARGO_BUILD_JOBS`, preserves it (`None`) unless it exceeds
///   `granted_cores` (e.g. an outer value larger than the current cgroup CPU
///   grant), in which case it clamps to `Some(granted_cores.max(1))`.
/// - When neither is set, returns `Some(granted_cores.max(1))`.
fn serial_tree_cargo_build_jobs(
    granted_cores: usize,
    explicit_perf_jobs: bool,
    caller_cargo_build_jobs: Option<&str>,
) -> Option<usize> {
    let cap = granted_cores.max(1);
    if explicit_perf_jobs {
        return Some(cap);
    }
    let Some(raw) = caller_cargo_build_jobs
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Some(cap);
    };
    match raw.parse::<usize>() {
        Ok(jobs) if jobs > cap => Some(cap),
        _ => None,
    }
}

/// Builds `[head]`, then `[base]`, then `[reference]` sequentially (`< 24`
/// cores) so each batched `cargo bench --no-run` gets all granted cores
/// uncontended and a failing head or base aborts before starting later trees.
#[expect(
    clippy::too_many_arguments,
    reason = "build orchestrator coordinates three trees and cache inputs without hidden state"
)]
fn build_trees_serial(
    cargo: &OsStr,
    root: &Path,
    base_tree: &Path,
    target_directory: &Path,
    head_targets: &[String],
    base_build_targets: &[String],
    ref_commit: Option<&str>,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    budget: PerfJobsBudget,
    shadow: bool,
    skip_aux: bool,
) -> Result<(Option<Reference>, Vec<u8>)> {
    let never_cancel = AtomicBool::new(false);
    let caller_cargo_build_jobs = std::env::var("CARGO_BUILD_JOBS").ok();
    let per_tree_jobs = serial_tree_cargo_build_jobs(
        budget.cores,
        budget.explicit,
        caller_cargo_build_jobs.as_deref(),
    );
    let head_stdout = build_batches(
        "head",
        cargo,
        root,
        target_directory,
        head_targets,
        per_tree_jobs,
        &never_cancel,
        true,
    )?;
    build_side(
        cargo,
        &Side {
            name: "base",
            tree: base_tree,
            target_directory: &target_directory.join(BASE_TARGET),
        },
        base_build_targets,
        per_tree_jobs,
        &never_cancel,
    )?;
    let Some(ref_commit) = ref_commit else {
        return Ok((None, head_stdout));
    };
    let prepared = check_reference_cache(
        cargo,
        root,
        ref_commit,
        head_targets,
        cache_path,
        fingerprint,
        shadow,
        skip_aux,
    )?;
    if !prepared.cached {
        build_side(
            cargo,
            &Side {
                name: "reference",
                tree: &reference_tree(root),
                target_directory: &target_directory.join(REFERENCE_TARGET),
            },
            &prepared.targets,
            per_tree_jobs,
            &never_cancel,
        )?;
    }
    Ok((Some(prepared), head_stdout))
}

/// Builds active `[head]`, `[base]`, and uncached `[reference]` trees in
/// memory-bounded concurrent waves when granted `>= 24` cores, splitting
/// `CARGO_BUILD_JOBS` statically across each wave (always capped at
/// `granted_cores`) and fail-fast killing sibling builds on first error.
#[expect(
    clippy::too_many_arguments,
    reason = "build orchestrator coordinates three trees and cache inputs without hidden state"
)]
fn build_trees_parallel(
    cargo: &OsStr,
    root: &Path,
    base_tree: &Path,
    target_directory: &Path,
    head_targets: &[String],
    base_build_targets: &[String],
    ref_commit: Option<&str>,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    budget: PerfJobsBudget,
    mem_available_gib: Option<u64>,
    shadow: bool,
    skip_aux: bool,
) -> Result<(Option<Reference>, Vec<u8>)> {
    let prepared_ref = ref_commit
        .map(|commit| {
            check_reference_cache(
                cargo,
                root,
                commit,
                head_targets,
                cache_path,
                fingerprint,
                shadow,
                skip_aux,
            )
        })
        .transpose()?;

    let build_head = !head_targets.is_empty();
    let build_base = !base_build_targets.is_empty();
    let build_ref = prepared_ref
        .as_ref()
        .is_some_and(|reference| !reference.cached && !reference.targets.is_empty());
    let mut active = Vec::with_capacity(3);
    if build_head {
        active.push(BuildTree::Head);
    }
    if build_base {
        active.push(BuildTree::Base);
    }
    if build_ref {
        active.push(BuildTree::Reference);
    }
    if active.is_empty() {
        return Ok((prepared_ref, Vec::new()));
    }

    let max_concurrent = max_parallel_perf_trees(active.len(), budget.cores, mem_available_gib);
    if active.len() > 1 && max_concurrent < active.len() {
        output::error(&format!(
            "perf build: limiting concurrent build trees to {max_concurrent}/{} (mem_available_gib={mem_available_gib:?})",
            active.len()
        ));
    }

    let base_target_dir = target_directory.join(BASE_TARGET);
    let ref_target_dir = target_directory.join(REFERENCE_TARGET);
    let ref_tree = reference_tree(root);
    let ref_targets: &[String] = prepared_ref
        .as_ref()
        .map_or(&[], |reference| reference.targets.as_slice());
    let mut head_stdout = Vec::new();

    for wave in active.chunks(max_concurrent) {
        if let Some(stdout) = run_build_wave(
            wave,
            cargo,
            root,
            base_tree,
            target_directory,
            &base_target_dir,
            &ref_tree,
            &ref_target_dir,
            head_targets,
            base_build_targets,
            ref_targets,
            budget,
        )? {
            head_stdout = stdout;
        }
    }

    Ok((prepared_ref, head_stdout))
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs one memory-bounded concurrent build wave across up to three trees"
)]
fn run_build_wave(
    wave: &[BuildTree],
    cargo: &OsStr,
    root: &Path,
    base_tree: &Path,
    target_directory: &Path,
    base_target_dir: &Path,
    ref_tree: &Path,
    ref_target_dir: &Path,
    head_targets: &[String],
    base_build_targets: &[String],
    ref_targets: &[String],
    budget: PerfJobsBudget,
) -> Result<Option<Vec<u8>>> {
    let per_tree_jobs = if wave.len() == 1 {
        let caller_cargo_build_jobs = std::env::var("CARGO_BUILD_JOBS").ok();
        serial_tree_cargo_build_jobs(
            budget.cores,
            budget.explicit,
            caller_cargo_build_jobs.as_deref(),
        )
    } else {
        Some((budget.cores / wave.len()).max(1))
    };
    let cancel = AtomicBool::new(false);
    let (head_res, other_results) = std::thread::scope(|scope| {
        let cancel_ref = &cancel;
        let mut head_handle = None;
        let mut handles = Vec::with_capacity(wave.len());
        for &tree in wave {
            match tree {
                BuildTree::Head => {
                    head_handle = Some(scope.spawn(move || {
                        child_cargo::record_cancel_on_err(
                            cancel_ref,
                            build_batches(
                                "head",
                                cargo,
                                root,
                                target_directory,
                                head_targets,
                                per_tree_jobs,
                                cancel_ref,
                                true,
                            ),
                        )
                    }));
                }
                BuildTree::Base => {
                    let base_side = Side {
                        name: "base",
                        tree: base_tree,
                        target_directory: base_target_dir,
                    };
                    handles.push(scope.spawn(move || {
                        child_cargo::record_cancel_on_err(
                            cancel_ref,
                            build_side(
                                cargo,
                                &base_side,
                                base_build_targets,
                                per_tree_jobs,
                                cancel_ref,
                            ),
                        )
                    }));
                }
                BuildTree::Reference => {
                    let ref_side = Side {
                        name: "reference",
                        tree: ref_tree,
                        target_directory: ref_target_dir,
                    };
                    handles.push(scope.spawn(move || {
                        child_cargo::record_cancel_on_err(
                            cancel_ref,
                            build_side(cargo, &ref_side, ref_targets, per_tree_jobs, cancel_ref),
                        )
                    }));
                }
            }
        }
        (
            head_handle.map(join_scoped),
            handles.into_iter().map(join_scoped).collect::<Vec<_>>(),
        )
    });
    let (head_stdout, head_err) = match head_res {
        Some(Ok(stdout)) => (Some(stdout), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let mut results = Vec::with_capacity(other_results.len() + usize::from(head_err.is_some()));
    if let Some(err) = head_err {
        results.push(Err(err));
    }
    results.extend(other_results);
    first_root_build_error(results)?;
    Ok(head_stdout)
}

fn join_scoped<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn first_root_build_error(results: Vec<Result<()>>) -> Result<()> {
    let mut first_cancel_err = None;
    for res in results {
        if let Err(err) = res {
            if child_cargo::is_cancelled_error(&err) {
                if first_cancel_err.is_none() {
                    first_cancel_err = Some(err);
                }
            } else {
                return Err(err);
            }
        }
    }
    if let Some(err) = first_cancel_err {
        return Err(err);
    }
    Ok(())
}

/// Returns `true` when auxiliary reports (`size-limit` / `protocol`) are
/// enabled (`!skip_aux`), HEAD expects at least one of them, and the cached
/// `TreePosition::Reference` entry omits it (for example because an earlier
/// shard ran with `GOODFETCH_PERF_SKIP_AUX=1`).
fn reference_cache_missing_aux(root: &Path, entry: &CacheEntry, skip_aux: bool) -> bool {
    if skip_aux {
        return false;
    }
    (root.join(SIZE_LIMIT_CONFIG).is_file() && entry.size_json.is_none())
        || (protocol::has_snapshots(root) && entry.protocol_json.is_none())
}

/// Checks the host-local reference cache and, on miss (or in shadow mode),
/// checks out `reference_tree` and resolves its present/absent targets.
#[expect(
    clippy::too_many_arguments,
    reason = "checks reference cache against host fingerprint, shadow, and auxiliary report flags"
)]
fn check_reference_cache(
    cargo: &OsStr,
    root: &Path,
    ref_commit: &str,
    targets: &[String],
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    shadow: bool,
    skip_aux: bool,
) -> Result<Reference> {
    let short = &ref_commit[..ref_commit.len().min(9)];
    match reference_cache::lookup(cache_path, ref_commit, targets, fingerprint) {
        Lookup::Hit(entry) if !shadow && !reference_cache_missing_aux(root, &entry, skip_aux) => {
            output::error(&format!(
                "drift.reference: reusing host-local cache {} for {short} ({})",
                cache_path.display(),
                fingerprint.cpu_model
            ));
            return Ok(Reference {
                commit: ref_commit.to_owned(),
                targets: entry.present_targets(targets),
                absent_targets: BTreeSet::new(),
                cached: true,
            });
        }
        Lookup::Hit(_) if !shadow => {
            output::error(&format!(
                "drift.reference: cached entry for {short} is missing auxiliary reports (size-limit/protocol); building reference {short}"
            ));
        }
        Lookup::Hit(_) => {
            output::error(&format!(
                "drift.reference: shadow mode active; building reference {short} to verify cache"
            ));
        }
        Lookup::Miss(reason) => {
            output::error(&format!(
                "drift.reference: cache miss ({reason}); building reference {short}"
            ));
        }
    }
    let tree = reference_tree(root);
    check_out(root, &tree, ref_commit)?;
    let has = bench_targets(cargo, &tree)?;
    let mut ref_targets = Vec::new();
    let mut absent_targets = BTreeSet::new();
    for target in targets {
        if has.contains(target) {
            ref_targets.push(target.clone());
        } else {
            absent_targets.insert(target.clone());
        }
    }
    Ok(Reference {
        commit: ref_commit.to_owned(),
        targets: ref_targets,
        absent_targets,
        cached: false,
    })
}

/// Parses Cargo `--message-format=json-render-diagnostics` output from head
/// bench builds and hashes each selected compiled bench executable.
fn hash_head_executables_from_messages(
    packages: &[metadata::Package],
    root: &Path,
    targets: &[String],
    stdout: &[u8],
) -> Result<BTreeMap<String, String>> {
    if targets.is_empty() || stdout.is_empty() {
        return Ok(BTreeMap::new());
    }
    let selected: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
    let (src_to_target, unique_name_to_target) = build_head_target_index(packages, root);
    let mut hashes = BTreeMap::new();
    for message in child_cargo::messages(stdout)? {
        if message.reason != "compiler-artifact" {
            continue;
        }
        let Some(executable) = message.executable.as_deref() else {
            continue;
        };
        let Some(target) = message.target.as_ref() else {
            continue;
        };
        if !target.kind.iter().any(|kind| kind == "bench") {
            continue;
        }
        let Some(resolved) = resolve_head_target(
            target.src_path.as_deref(),
            &target.name,
            root,
            &src_to_target,
            &unique_name_to_target,
        ) else {
            continue;
        };
        if !selected.contains(resolved.as_str()) {
            continue;
        }
        if !reference_cache::allows_head_executable_cache(&resolved) {
            continue;
        }
        let digest = reference_cache::sha256_file(executable)?;
        hashes.insert(resolved, digest);
    }
    Ok(hashes)
}

fn build_head_target_index(
    packages: &[metadata::Package],
    root: &Path,
) -> (BTreeMap<PathBuf, String>, BTreeMap<String, Option<String>>) {
    let root_canon = std::fs::canonicalize(root).ok();
    let mut src_to_target = BTreeMap::new();
    let mut unique_name_to_target: BTreeMap<String, Option<String>> = BTreeMap::new();
    for package in packages {
        for target in &package.targets {
            if !target.kind.iter().any(|kind| kind == "bench") {
                continue;
            }
            let full = format!("{}/{}", package.name, target.name);
            src_to_target.insert(target.src_path.clone(), full.clone());
            if let Ok(rel) = target.src_path.strip_prefix(root) {
                src_to_target.insert(rel.to_path_buf(), full.clone());
            }
            if let Ok(canon) = std::fs::canonicalize(&target.src_path) {
                src_to_target.insert(canon.clone(), full.clone());
                if let Some(ref root_c) = root_canon
                    && let Ok(rel) = canon.strip_prefix(root_c)
                {
                    src_to_target.insert(rel.to_path_buf(), full.clone());
                }
            }
            unique_name_to_target
                .entry(target.name.clone())
                .and_modify(|slot| *slot = None)
                .or_insert_with(|| Some(full));
        }
    }
    (src_to_target, unique_name_to_target)
}

fn resolve_head_target(
    src_path: Option<&Path>,
    bench_name: &str,
    root: &Path,
    src_to_target: &BTreeMap<PathBuf, String>,
    unique_name_to_target: &BTreeMap<String, Option<String>>,
) -> Option<String> {
    if let Some(path) = src_path {
        if let Some(target) = src_to_target.get(path) {
            return Some(target.clone());
        }
        let joined = if path.is_relative() {
            root.join(path)
        } else {
            path.to_path_buf()
        };
        if let Some(target) = src_to_target.get(&joined) {
            return Some(target.clone());
        }
        if let Ok(canon) = std::fs::canonicalize(&joined)
            && let Some(target) = src_to_target.get(&canon)
        {
            return Some(target.clone());
        }
        return None;
    }
    unique_name_to_target.get(bench_name).and_then(Clone::clone)
}

/// Returns `true` when `tree` is a valid linked Git worktree whose `.git`
/// file resolves cleanly to `tree` itself (never walking up to a parent repo).
fn has_valid_worktree(tree: &Path) -> bool {
    if !tree.join(".git").is_file() {
        return false;
    }
    let Ok(expected) = std::fs::canonicalize(tree) else {
        return false;
    };
    let Ok(toplevel) = git::text(tree, &["rev-parse", "--show-toplevel"]) else {
        return false;
    };
    std::fs::canonicalize(toplevel.trim()).is_ok_and(|actual| actual == expected)
}

/// Removes a stale non-worktree directory, file, or symlink under `root/target`.
fn remove_stale_tree(root: &Path, tree: &Path, label: &str) -> Result<()> {
    let target_root = root.join("target");
    ensure!(
        tree.starts_with(&target_root),
        "refusing to remove stale {label} `{}` outside `{}`",
        tree.display(),
        target_root.display()
    );
    match std::fs::symlink_metadata(tree) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                std::fs::remove_dir_all(tree)
                    .with_context(|| format!("removing stale {label} `{}`", tree.display()))?;
            } else {
                std::fs::remove_file(tree)
                    .with_context(|| format!("removing stale {label} `{}`", tree.display()))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            Err(err).with_context(|| format!("inspecting stale {label} `{}`", tree.display()))
        }
    }
}

/// Moves the kept worktree at `tree` to `commit`, leaving none of an
/// earlier build's files in it, or checks `commit` out there when no
/// worktree is (a first build, a folder deleted without Git, or a parked
/// worktree whose `.git/worktrees/<name>` metadata was pruned).
fn move_tree(root: &Path, tree: &Path, commit: &str) -> Result<()> {
    if !has_valid_worktree(tree) {
        remove_stale_tree(root, tree, "perf worktree")?;
        return check_out(root, tree, commit);
    }
    git::text(
        tree,
        &["checkout", "--force", "--detach", "--quiet", commit],
    )?;
    git::text(tree, &["clean", "-ffdxq"])?;
    Ok(())
}

/// Checks `commit` out at `tree`.
fn check_out(root: &Path, tree: &Path, commit: &str) -> Result<()> {
    // `--force`: a tree whose folder went without Git (a cleared `target/`)
    // leaves its record, which a plain `add` refuses to reuse.
    git::text(
        root,
        &[
            "worktree",
            "add",
            "--force",
            "--detach",
            "--quiet",
            &tree.to_string_lossy(),
            commit,
        ],
    )?;
    Ok(())
}

/// Returns `true` only when `tree` is a clean Git working tree checked out at
/// `expected_commit` (zero modified, staged, or untracked files). Uses
/// `--no-optional-locks` so read-only cleanliness checks never refresh
/// `.git/index` and dirty watched build scripts between `perf build` and
/// `perf run`.
fn is_clean_tree_at(tree: &Path, expected_commit: &str) -> bool {
    if !tree.exists() {
        return false;
    }
    let Ok(head) = git::commit(tree, "HEAD") else {
        return false;
    };
    if head != expected_commit {
        return false;
    }
    git::text(tree, &["--no-optional-locks", "status", "--porcelain"])
        .is_ok_and(|status| status.trim().is_empty())
}

/// Returns `Some(head_sha)` only when `root` is a clean Git working tree.
/// Uses `--no-optional-locks` so calling this before `run_pool` never
/// refreshes `.git/index` and invalidates build-script fingerprints.
fn clean_head_commit(root: &Path) -> Option<String> {
    let status = git::text(root, &["--no-optional-locks", "status", "--porcelain"]).ok()?;
    if !status.trim().is_empty() {
        return None;
    }
    git::commit(root, "HEAD").ok()
}

/// A build measured beside the head: the base, or the reference.
struct Side<'a> {
    name: &'static str,
    tree: &'a Path,
    target_directory: &'a Path,
}

/// Builds `side`'s `targets`.
fn build_side(
    cargo: &OsStr,
    side: &Side<'_>,
    targets: &[String],
    cargo_build_jobs: Option<usize>,
    cancel: &AtomicBool,
) -> Result<()> {
    if !targets.is_empty() {
        let mut fetch = cargo_command(cargo, side.tree, side.target_directory);
        fetch.args(["fetch", "--locked"]);
        if let Some(jobs) = cargo_build_jobs {
            fetch.env("CARGO_BUILD_JOBS", jobs.to_string());
        }
        run_side_command(
            side.name,
            &mut fetch,
            &format!("cargo fetch in the {}", side.name),
            cancel,
            false,
        )?;
    }
    let _ = build_batches(
        side.name,
        cargo,
        side.tree,
        side.target_directory,
        targets,
        cargo_build_jobs,
        cancel,
        false,
    )?;
    Ok(())
}

/// Runs batched `cargo bench --no-run` commands for `side` so all selected
/// bench targets compile and thin-LTO-link in parallel. When `capture_json`
/// is `true`, passes `--message-format=json-render-diagnostics` and returns
/// the concatenated JSON lines from stdout.
#[expect(
    clippy::too_many_arguments,
    reason = "batched bench builder forwards cargo, side paths, job cap, cancel flag, and json capture"
)]
fn build_batches(
    side: &str,
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    targets: &[String],
    cargo_build_jobs: Option<usize>,
    cancel: &AtomicBool,
    capture_json: bool,
) -> Result<Vec<u8>> {
    // Build production-only startup executables FIRST in the shared
    // `target_directory` (Cargo resolver 3 guarantees zero `[dev-dependencies]`
    // unification on `cargo build --bin`) and snapshot each binary into
    // `<target_directory>/perf-startup-isolated/release/<bin>` before
    // `cargo bench --no-run` runs so all compiled dependencies are reused while
    // keeping #4437's isolation contract intact.
    for (spec, label, mut command) in
        cargo_startup_binary_builds(cargo, folder, target_directory, targets)
    {
        if let Some(jobs) = cargo_build_jobs {
            command.env("CARGO_BUILD_JOBS", jobs.to_string());
        }
        let _ = run_side_command(
            side,
            &mut command,
            &format!("building the {side}'s {label}"),
            cancel,
            false,
        )?;
        spec.copy_to_isolated(target_directory)?;
    }
    let mut captured = Vec::new();
    for (label, mut command) in
        cargo_bench_batches(cargo, folder, target_directory, targets, capture_json)
    {
        if let Some(jobs) = cargo_build_jobs {
            command.env("CARGO_BUILD_JOBS", jobs.to_string());
        }
        let chunk = run_side_command(
            side,
            &mut command,
            &format!("building the {side}'s {label}"),
            cancel,
            capture_json,
        )?;
        captured.extend_from_slice(&chunk);
    }
    Ok(captured)
}

/// Runs `command` for `side`, writing each line of its stdout and stderr as
/// `[side] <line>` to the same stream (capturing JSON lines starting with `{`
/// when `capture_json` is `true`), aborting and killing its process group
/// immediately when `cancel` is signalled by a failing sibling build.
fn run_side_command(
    side: &str,
    command: &mut Command,
    what: &str,
    cancel: &AtomicBool,
    capture_json: bool,
) -> Result<Vec<u8>> {
    if cancel.load(Ordering::Acquire) {
        return Err(anyhow::Error::new(child_cargo::CancelledError(
            what.to_owned(),
        )));
    }
    child_cargo::set_own_process_group(command);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{what}: starting"))?;
    let stdout = child.stdout.take().expect("invariant: stdout is piped");
    let stderr = child.stderr.take().expect("invariant: stderr is piped");
    let stdout_side = side.to_owned();
    let stderr_side = side.to_owned();
    let stdout_reader =
        std::thread::spawn(move || relay_stdout(stdout, &stdout_side, capture_json));
    let stderr_reader = std::thread::spawn(move || relay(stderr, &stderr_side, output::error));
    let status = match child_cargo::wait_cancellable(&mut child, cancel, what) {
        Ok(status) => status,
        Err(err) => {
            // On Unix, `wait_cancellable` already sent `SIGKILL` to the child's
            // entire process group so stdout/stderr hit EOF immediately. On
            // non-Unix, a grandchild may still hold the pipes open, so detach
            // the reader threads to keep fail-fast cancellation non-blocking.
            #[cfg(unix)]
            {
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
            }
            #[cfg(not(unix))]
            {
                drop(stdout_reader);
                drop(stderr_reader);
            }
            return Err(err);
        }
    };
    let captured = stdout_reader
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .with_context(|| format!("{what}: reading its stdout"))?;
    stderr_reader
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .with_context(|| format!("{what}: reading its stderr"))?;
    if !status.success() {
        bail!("{what} failed with {status}");
    }
    Ok(captured)
}

/// Streams `from`, capturing JSON lines (starting with `{`) when
/// `capture_json` is `true` and relaying non-JSON lines as `[side] <line>`.
fn relay_stdout(from: impl Read, side: &str, capture_json: bool) -> std::io::Result<Vec<u8>> {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    let mut captured = Vec::new();
    while from.read_until(b'\n', &mut line)? > 0 {
        if capture_json && line.first() == Some(&b'{') {
            captured.extend_from_slice(&line);
        } else {
            let text = String::from_utf8_lossy(&line);
            output::line(&format!("[{side}] {}", text.trim_end_matches(['\n', '\r'])));
        }
        line.clear();
    }
    Ok(captured)
}

/// Writes each line `from` gives as `[side] <line>` through `write`, until
/// `from` ends.
fn relay(from: impl Read, side: &str, write: fn(&str)) -> std::io::Result<()> {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    while from.read_until(b'\n', &mut line)? > 0 {
        let text = String::from_utf8_lossy(&line);
        write(&format!("[{side}] {}", text.trim_end_matches(['\n', '\r'])));
        line.clear();
    }
    Ok(())
}

/// Prepared pool inputs and cache hits assembled before launching the merged
/// measurement pool.
struct PreparedRun {
    base_chunks: BTreeMap<String, String>,
    head_chunks: BTreeMap<String, String>,
    ref_chunks: BTreeMap<String, String>,
    /// Head target chunks reused from `head_executables` on `!shadow` hits so
    /// clean-commit `TreePosition::Head` persistence stays complete without
    /// re-saving `head_executables` (#4483).
    exe_reused_head: BTreeMap<String, String>,
    shadow_expected: Vec<(PoolSide, String, String)>,
    jobs: Vec<PoolJob>,
    cached_reference_entry: Option<Box<CacheEntry>>,
    head_clean_commit: Option<String>,
    cache_hits: CacheHits,
}

fn load_run_plan(
    root: &Path,
    out: &Path,
    options: &RunOptions<'_>,
) -> Result<(Plan, PathBuf, HostFingerprint)> {
    let plan: Plan = serde_json::from_slice(
        &std::fs::read(out.join("plan.json"))
            .context("reading target/perf/plan.json: run `xtask perf build` first")?,
    )
    .context("parsing target/perf/plan.json")?;
    let cache_path = options
        .reference_cache
        .map(Path::to_path_buf)
        .or_else(|| plan.reference_cache.clone())
        .unwrap_or_else(|| reference_cache::default_path(&plan.target_directory));
    let fingerprint = options
        .fingerprint
        .clone()
        .or_else(|| plan.fingerprint.clone())
        .unwrap_or_else(|| HostFingerprint::detect(root));
    Ok((plan, cache_path, fingerprint))
}

fn verify_plan_head_commit(root: &Path, plan: &Plan) -> Result<()> {
    let Some(expected) = plan.head_commit.as_deref() else {
        return Ok(());
    };
    let current = git::commit(root, "HEAD")
        .context("resolving current HEAD commit before `xtask perf run`")?;
    ensure!(
        current == expected,
        "working tree HEAD changed between `xtask perf build` ({expected}) and `xtask perf run` ({current}); rerun `xtask perf build`"
    );
    Ok(())
}

fn resolve_run_pool_policy() -> Result<PoolPolicy> {
    let jobs_budget = perf_jobs_budget()?;
    let mem_available_gib = read_mem_available_gib();
    let serialize_heavy = should_serialize_heavy_perf_jobs(jobs_budget.explicit, mem_available_gib);
    if serialize_heavy {
        let avail = mem_available_gib.unwrap_or(0);
        output::error(&format!(
            "perf pool: available RAM {avail} GiB <= {LOW_MEM_POOL_THRESHOLD_GIB} GiB; serializing heavy goodfetch-foxhound/* and */heap jobs to 1 at a time"
        ));
    }
    Ok(PoolPolicy::new(jobs_budget.cores, serialize_heavy))
}

/// Measures all uncached base, head, and pinned reference targets in ONE
/// bounded wait-any token pool (longest-first, `GUNGRAUN_PARALLEL` inside the
/// global token budget, isolated per-target `GUNGRAUN_HOME`, zero `--baseline`
/// coupling), verifies shadow-mode hits when enabled, updates host-local cache
/// entries (clean Git trees only for commit entries), and runs admission.
pub(crate) fn run(cargo: &OsStr, root: &Path, options: &RunOptions<'_>) -> Result<Reports> {
    let policy = resolve_run_pool_policy()?;
    let shadow = cache_shadow_enabled()?;
    let skip_aux = skip_aux_enabled()?;
    let out = out(root);
    let (plan, cache_path, fingerprint) = load_run_plan(root, &out, options)?;
    verify_plan_head_commit(root, &plan)?;
    reference_cache::purge_excluded_head_executables(&cache_path)?;
    let tree = base_tree(root);

    validate_shadow_build_state(&plan, shadow)?;
    let gungraun_root =
        std::path::absolute(out.join("gungraun")).context("resolving gungraun's folder")?;
    let parts_dir = reset_parts_dir(&out)?;

    let mut prepared = prepare_pool_run(
        cargo,
        root,
        &tree,
        &plan,
        &cache_path,
        &fingerprint,
        policy,
        shadow,
        skip_aux,
        &gungraun_root,
        &parts_dir,
    )?;

    let has_new_targets = plan
        .head_targets
        .iter()
        .any(|target| !plan.base_targets.contains(target));
    let main_had_jobs = !prepared.jobs.is_empty();
    let measured_parts = run_pool(
        std::mem::take(&mut prepared.jobs),
        policy.budget,
        !has_new_targets,
        None,
    )?;
    let (newly_measured_base, newly_measured_head, newly_measured_ref) =
        merge_measured_parts(measured_parts, &mut prepared);
    remove_dir_if_exists(&gungraun_root)?;
    std::fs::remove_dir_all(&parts_dir)
        .with_context(|| format!("removing {}", parts_dir.display()))?;

    if shadow {
        verify_all_shadow_diffs(
            &prepared.shadow_expected,
            &newly_measured_base,
            &newly_measured_head,
            &newly_measured_ref,
        )?;
    }

    let (base_report, head_report, reference_report) = write_side_reports(&out, &plan, &prepared)?;
    let (base_is_clean, ref_is_clean) = side_tree_cleanliness(root, &tree, &plan);

    let admission = admit(
        cargo,
        root,
        &plan,
        &base_report,
        &head_report,
        policy,
        has_new_targets,
    )?;
    if has_new_targets && admission.is_none() && main_had_jobs {
        output::error(&format!("{TAIL_ACTIVE_MARKER} (active=0)"));
    }
    let ref_aux = resolve_reference_aux_reports(
        root,
        &out,
        &plan,
        prepared.cached_reference_entry.as_deref(),
        options.size_limit,
        skip_aux,
    )?;
    persist_cache_entries(
        &cache_path,
        &fingerprint,
        &plan,
        &prepared,
        base_is_clean,
        ref_is_clean,
        newly_measured_base,
        newly_measured_head,
        newly_measured_ref,
        ref_aux.size.as_deref(),
        ref_aux.protocol.as_deref(),
    )?;
    let head_base_aux =
        measure_head_base_aux_reports_if_enabled(root, &tree, &out, options.size_limit, skip_aux)?;
    copy_reports(root)?;
    remove_reference_tree(root)?;
    Ok(build_reports(
        root,
        GungraunReportPaths {
            base: &base_report,
            head: &head_report,
            reference: reference_report.as_deref(),
        },
        admission.as_deref(),
        head_base_aux,
        ref_aux,
    ))
}

#[derive(Clone, Copy)]
struct GungraunReportPaths<'a> {
    base: &'a Path,
    head: &'a Path,
    reference: Option<&'a Path>,
}

#[derive(Default)]
struct ReferenceAuxReports {
    size: Option<PathBuf>,
    protocol: Option<PathBuf>,
}

fn side_tree_cleanliness(root: &Path, tree: &Path, plan: &Plan) -> (bool, bool) {
    let base_is_clean = is_clean_tree_at(tree, &plan.base);
    let ref_is_clean = plan
        .reference
        .as_ref()
        .is_some_and(|r| !r.cached && is_clean_tree_at(&reference_tree(root), &r.commit));
    (base_is_clean, ref_is_clean)
}

fn build_reports(
    root: &Path,
    gungraun_paths: GungraunReportPaths<'_>,
    admission: Option<&Path>,
    head_base_aux: AuxReports,
    ref_aux: ReferenceAuxReports,
) -> Reports {
    let relative = |path: &Path| path.strip_prefix(root).unwrap_or(path).to_path_buf();
    let GungraunReportPaths {
        base,
        head,
        reference,
    } = gungraun_paths;
    let (size_base, size_head, protocol_base, protocol_head) = head_base_aux;
    let ReferenceAuxReports {
        size: size_reference,
        protocol: protocol_reference,
    } = ref_aux;
    Reports {
        base: relative(base),
        head: relative(head),
        admission: admission.map(relative),
        size_base: size_base.as_deref().map(relative),
        size_head: size_head.as_deref().map(relative),
        protocol_base: protocol_base.as_deref().map(relative),
        protocol_head: protocol_head.as_deref().map(relative),
        reference: reference.map(relative),
        size_reference: size_reference.as_deref().map(relative),
        protocol_reference: protocol_reference.as_deref().map(relative),
    }
}

fn write_side_reports(
    out: &Path,
    plan: &Plan,
    prepared: &PreparedRun,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>)> {
    let base_report = out.join("base.jsonl");
    let head_report = out.join("head.jsonl");
    write_ordered_report(&base_report, &plan.base_targets, &prepared.base_chunks)?;
    write_ordered_report(&head_report, &plan.head_targets, &prepared.head_chunks)?;
    let reference_report = plan
        .reference
        .as_ref()
        .map(|reference| -> Result<PathBuf> {
            let report = out.join("reference.jsonl");
            write_ordered_report(&report, &reference.targets, &prepared.ref_chunks)?;
            Ok(report)
        })
        .transpose()?;
    Ok((base_report, head_report, reference_report))
}

fn validate_shadow_build_state(plan: &Plan, shadow: bool) -> Result<()> {
    if !shadow {
        return Ok(());
    }
    if !plan.base_cached_targets.is_empty() {
        bail!(
            "{CACHE_SHADOW_ENV}=1 requires `xtask perf build` to run with {CACHE_SHADOW_ENV}=1 so cached base targets are compiled"
        );
    }
    if plan.reference.as_ref().is_some_and(|r| r.cached) {
        bail!(
            "{CACHE_SHADOW_ENV}=1 requires `xtask perf build` to run with {CACHE_SHADOW_ENV}=1 so the cached reference is compiled"
        );
    }
    Ok(())
}

fn reset_parts_dir(out: &Path) -> Result<PathBuf> {
    let parts_dir = out.join("parts");
    if parts_dir.exists() {
        std::fs::remove_dir_all(&parts_dir)
            .with_context(|| format!("removing {}", parts_dir.display()))?;
    }
    std::fs::create_dir_all(&parts_dir)
        .with_context(|| format!("creating {}", parts_dir.display()))?;
    Ok(parts_dir)
}

#[expect(
    clippy::too_many_arguments,
    reason = "plans cached hits and uncached pool jobs across base, head, and reference"
)]
fn prepare_pool_run(
    cargo: &OsStr,
    root: &Path,
    tree: &Path,
    plan: &Plan,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    policy: PoolPolicy,
    shadow: bool,
    skip_aux: bool,
    gungraun_root: &Path,
    parts_dir: &Path,
) -> Result<PreparedRun> {
    let mut prepared = PreparedRun {
        base_chunks: BTreeMap::new(),
        head_chunks: BTreeMap::new(),
        ref_chunks: BTreeMap::new(),
        exe_reused_head: BTreeMap::new(),
        shadow_expected: Vec::new(),
        jobs: Vec::new(),
        cached_reference_entry: None,
        head_clean_commit: clean_head_commit(root),
        cache_hits: CacheHits::default(),
    };
    plan_base_jobs(
        cargo,
        tree,
        plan,
        cache_path,
        fingerprint,
        policy,
        shadow,
        gungraun_root,
        parts_dir,
        &mut prepared,
    )?;
    plan_head_jobs(
        cargo,
        root,
        plan,
        cache_path,
        fingerprint,
        policy,
        shadow,
        gungraun_root,
        parts_dir,
        &mut prepared,
    );
    plan_reference_jobs(
        cargo,
        root,
        plan,
        cache_path,
        fingerprint,
        policy,
        shadow,
        skip_aux,
        gungraun_root,
        parts_dir,
        &mut prepared,
    )?;
    Ok(prepared)
}

#[expect(
    clippy::too_many_arguments,
    reason = "plans base side pool jobs against host-local commit cache"
)]
fn plan_base_jobs(
    cargo: &OsStr,
    tree: &Path,
    plan: &Plan,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    policy: PoolPolicy,
    shadow: bool,
    gungraun_root: &Path,
    parts_dir: &Path,
    prepared: &mut PreparedRun,
) -> Result<()> {
    for (index, target) in plan.base_targets.iter().enumerate() {
        let cached = reference_cache::lookup_commit_target(
            cache_path,
            &plan.base,
            target,
            TreePosition::Base,
            fingerprint,
        );
        match cached {
            Some(chunk) if !shadow => {
                prepared.base_chunks.insert(target.clone(), chunk);
                prepared.cache_hits.commit_targets.push((
                    plan.base.clone(),
                    target.clone(),
                    TreePosition::Base,
                ));
            }
            Some(chunk) => {
                prepared
                    .shadow_expected
                    .push((PoolSide::Base, target.clone(), chunk));
                prepared.jobs.push(make_bench_job(
                    PoolSide::Base,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    tree,
                    &plan.base_target_directory(),
                ));
            }
            None => {
                if plan.base_cached_targets.contains(target) {
                    bail!(
                        "perf base cache invalidated between `xtask perf build` and `xtask perf run` for {target}; rerun `xtask perf build`"
                    );
                }
                prepared.jobs.push(make_bench_job(
                    PoolSide::Base,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    tree,
                    &plan.base_target_directory(),
                ));
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "plans head side pool jobs against executable SHA-256 and clean commit caches"
)]
fn plan_head_jobs(
    cargo: &OsStr,
    root: &Path,
    plan: &Plan,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    policy: PoolPolicy,
    shadow: bool,
    gungraun_root: &Path,
    parts_dir: &Path,
    prepared: &mut PreparedRun,
) {
    for (index, target) in plan.head_targets.iter().enumerate() {
        let exe_hit = if reference_cache::allows_head_executable_cache(target) {
            plan.head_executable_hashes.get(target).and_then(|sha| {
                reference_cache::lookup_head_executable(cache_path, target, sha, fingerprint)
                    .map(|chunk| (sha.clone(), chunk))
            })
        } else {
            None
        };
        let commit_hit = if exe_hit.is_none() {
            prepared.head_clean_commit.as_deref().and_then(|sha| {
                reference_cache::lookup_commit_target(
                    cache_path,
                    sha,
                    target,
                    TreePosition::Head,
                    fingerprint,
                )
                .map(|chunk| (sha.to_owned(), chunk))
            })
        } else {
            None
        };
        let cached = match (exe_hit, commit_hit) {
            (Some((sha, chunk)), _) => {
                if !shadow {
                    prepared
                        .cache_hits
                        .head_executables
                        .push((target.clone(), sha));
                    prepared
                        .exe_reused_head
                        .insert(target.clone(), chunk.clone());
                }
                Some(chunk)
            }
            (None, Some((commit, chunk))) => {
                if !shadow {
                    prepared.cache_hits.commit_targets.push((
                        commit,
                        target.clone(),
                        TreePosition::Head,
                    ));
                }
                Some(chunk)
            }
            (None, None) => None,
        };
        match cached {
            Some(chunk) if !shadow => {
                prepared.head_chunks.insert(target.clone(), chunk);
            }
            Some(chunk) => {
                prepared
                    .shadow_expected
                    .push((PoolSide::Head, target.clone(), chunk));
                prepared.jobs.push(make_bench_job(
                    PoolSide::Head,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    root,
                    &plan.target_directory,
                ));
            }
            None => {
                prepared.jobs.push(make_bench_job(
                    PoolSide::Head,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    root,
                    &plan.target_directory,
                ));
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "plans pinned reference side pool jobs against host-local commit cache"
)]
fn plan_reference_jobs(
    cargo: &OsStr,
    root: &Path,
    plan: &Plan,
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    policy: PoolPolicy,
    shadow: bool,
    skip_aux: bool,
    gungraun_root: &Path,
    parts_dir: &Path,
    prepared: &mut PreparedRun,
) -> Result<()> {
    let Some(reference) = plan.reference.as_ref() else {
        return Ok(());
    };
    if reference.cached {
        let entry = match reference_cache::lookup(
            cache_path,
            &reference.commit,
            &reference.targets,
            fingerprint,
        ) {
            Lookup::Hit(entry) if !reference_cache_missing_aux(root, &entry, skip_aux) => entry,
            Lookup::Hit(_) => bail!(
                "drift.reference cache is missing auxiliary reports (size-limit/protocol) for `xtask perf run` with auxiliary checks enabled; rerun `xtask perf build` without `GOODFETCH_PERF_SKIP_AUX=1`"
            ),
            Lookup::Miss(reason) => bail!(
                "drift.reference cache invalidated between `xtask perf build` and `xtask perf run` ({reason}); rerun `xtask perf build`"
            ),
        };
        prepared
            .cache_hits
            .commit_sides
            .push((reference.commit.clone(), TreePosition::Reference));
        for target in &reference.targets {
            if let Some(chunk) = entry.gungraun_by_target.get(target) {
                prepared.ref_chunks.insert(target.clone(), chunk.clone());
                prepared.cache_hits.commit_targets.push((
                    reference.commit.clone(),
                    target.clone(),
                    TreePosition::Reference,
                ));
            }
        }
        prepared.cached_reference_entry = Some(entry);
        return Ok(());
    }
    let ref_target_dir = plan.target_directory.join(REFERENCE_TARGET);
    let ref_tree = reference_tree(root);
    for (index, target) in reference.targets.iter().enumerate() {
        let cached = reference_cache::lookup_commit_target(
            cache_path,
            &reference.commit,
            target,
            TreePosition::Reference,
            fingerprint,
        );
        match cached {
            Some(chunk) if !shadow => {
                prepared.ref_chunks.insert(target.clone(), chunk);
                prepared.cache_hits.commit_targets.push((
                    reference.commit.clone(),
                    target.clone(),
                    TreePosition::Reference,
                ));
            }
            Some(chunk) => {
                prepared
                    .shadow_expected
                    .push((PoolSide::Reference, target.clone(), chunk));
                prepared.jobs.push(make_bench_job(
                    PoolSide::Reference,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    &ref_tree,
                    &ref_target_dir,
                ));
            }
            None => {
                prepared.jobs.push(make_bench_job(
                    PoolSide::Reference,
                    index,
                    target,
                    policy,
                    gungraun_root,
                    parts_dir,
                    cargo,
                    &ref_tree,
                    &ref_target_dir,
                ));
            }
        }
    }
    Ok(())
}

type SideMeasured = (
    BTreeMap<String, String>,
    BTreeMap<String, String>,
    BTreeMap<String, String>,
);

fn merge_measured_parts(
    measured_parts: Vec<(PoolSide, String, String)>,
    prepared: &mut PreparedRun,
) -> SideMeasured {
    let mut newly_measured_base = BTreeMap::new();
    let mut newly_measured_head = BTreeMap::new();
    let mut newly_measured_ref = BTreeMap::new();
    for (side, target, chunk) in measured_parts {
        match side {
            PoolSide::Base => {
                prepared.base_chunks.insert(target.clone(), chunk.clone());
                newly_measured_base.insert(target, chunk);
            }
            PoolSide::Head => {
                prepared.head_chunks.insert(target.clone(), chunk.clone());
                newly_measured_head.insert(target, chunk);
            }
            PoolSide::Reference => {
                prepared.ref_chunks.insert(target.clone(), chunk.clone());
                newly_measured_ref.insert(target, chunk);
            }
            PoolSide::Admission => {}
        }
    }
    (newly_measured_base, newly_measured_head, newly_measured_ref)
}

fn verify_all_shadow_diffs(
    shadow_expected: &[(PoolSide, String, String)],
    newly_measured_base: &BTreeMap<String, String>,
    newly_measured_head: &BTreeMap<String, String>,
    newly_measured_ref: &BTreeMap<String, String>,
) -> Result<()> {
    for (side, target, cached_chunk) in shadow_expected {
        let measured_chunk = match side {
            PoolSide::Base => newly_measured_base.get(target),
            PoolSide::Head => newly_measured_head.get(target),
            PoolSide::Reference => newly_measured_ref.get(target),
            PoolSide::Admission => None,
        }
        .with_context(|| {
            format!(
                "shadow mode expected fresh measurement for {} target {target}",
                side.label()
            )
        })?;
        verify_shadow_diff(side.label(), target, cached_chunk, measured_chunk)?;
    }
    Ok(())
}

fn resolve_reference_aux_reports(
    root: &Path,
    out: &Path,
    plan: &Plan,
    cached_entry: Option<&CacheEntry>,
    size_limit: BundleRunner,
    skip_aux: bool,
) -> Result<ReferenceAuxReports> {
    if skip_aux {
        return Ok(ReferenceAuxReports::default());
    }
    if let Some(entry) = cached_entry {
        let size_ref = entry
            .size_json
            .as_deref()
            .map(|json| -> Result<PathBuf> {
                let path = out.join("size-reference.json");
                std::fs::write(&path, json).context("writing cached size-reference.json")?;
                Ok(path)
            })
            .transpose()?;
        let protocol_ref = entry
            .protocol_json
            .as_deref()
            .map(|json| -> Result<PathBuf> {
                let path = out.join("protocol-reference.json");
                std::fs::write(&path, json).context("writing cached protocol-reference.json")?;
                Ok(path)
            })
            .transpose()?;
        return Ok(ReferenceAuxReports {
            size: size_ref,
            protocol: protocol_ref,
        });
    }
    if plan.reference.is_none() {
        return Ok(ReferenceAuxReports {
            size: None,
            protocol: None,
        });
    }
    let ref_tree = reference_tree(root);
    let size_ref =
        if root.join(SIZE_LIMIT_CONFIG).is_file() && ref_tree.join(SIZE_LIMIT_CONFIG).is_file() {
            Some(size_limit(
                root,
                &ref_tree,
                &out.join("size-reference.json"),
            )?)
        } else {
            None
        };
    let protocol_ref = if protocol::has_snapshots(root) && protocol::has_snapshots(&ref_tree) {
        Some(protocol::extract_tree(
            &ref_tree,
            &out.join("protocol-reference.json"),
        )?)
    } else {
        None
    };
    Ok(ReferenceAuxReports {
        size: size_ref,
        protocol: protocol_ref,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "persists newly measured commit and executable SHA-256 entries after pool completion"
)]
fn persist_cache_entries(
    cache_path: &Path,
    fingerprint: &HostFingerprint,
    plan: &Plan,
    prepared: &PreparedRun,
    base_is_clean: bool,
    ref_is_clean: bool,
    newly_measured_base: BTreeMap<String, String>,
    newly_measured_head: BTreeMap<String, String>,
    newly_measured_ref: BTreeMap<String, String>,
    size_reference: Option<&Path>,
    protocol_reference: Option<&Path>,
) -> Result<()> {
    reference_cache::touch_used(cache_path, fingerprint, &prepared.cache_hits)?;
    if !newly_measured_base.is_empty() && base_is_clean {
        reference_cache::merge_and_save_commit_side(
            cache_path,
            &plan.base,
            TreePosition::Base,
            fingerprint,
            newly_measured_base,
            BTreeSet::new(),
            None,
            None,
        )?;
    }
    if let Some(reference) = plan.reference.as_ref()
        && !reference.cached
        && ref_is_clean
    {
        let size_json = size_reference
            .map(std::fs::read_to_string)
            .transpose()
            .context("reading size-reference.json for cache")?;
        let protocol_json = protocol_reference
            .map(std::fs::read_to_string)
            .transpose()
            .context("reading protocol-reference.json for cache")?;
        reference_cache::merge_and_save_commit_side(
            cache_path,
            &reference.commit,
            TreePosition::Reference,
            fingerprint,
            newly_measured_ref,
            reference.absent_targets.clone(),
            size_json,
            protocol_json,
        )?;
    }
    if !newly_measured_head.is_empty() {
        let exe_entries: Vec<(String, String, String)> = newly_measured_head
            .iter()
            .filter(|(target, _)| reference_cache::allows_head_executable_cache(target))
            .filter_map(|(target, chunk)| {
                let sha = plan.head_executable_hashes.get(target)?;
                Some((target.clone(), sha.clone(), chunk.clone()))
            })
            .collect();
        reference_cache::save_head_executables(cache_path, fingerprint, &exe_entries)?;
    }
    if let Some(head_sha) = prepared.head_clean_commit.as_deref() {
        let mut head_commit_measured = newly_measured_head;
        for (target, chunk) in &prepared.exe_reused_head {
            head_commit_measured
                .entry(target.clone())
                .or_insert_with(|| chunk.clone());
        }
        if !head_commit_measured.is_empty() {
            reference_cache::merge_and_save_commit_side(
                cache_path,
                head_sha,
                TreePosition::Head,
                fingerprint,
                head_commit_measured,
                BTreeSet::new(),
                None,
                None,
            )?;
        }
    }
    Ok(())
}

type AuxReports = (
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
    Option<PathBuf>,
);

/// One checked-out tree whose gitignored `size-limit` inputs must be prepared
/// during `xtask perf build` (before egress deny).
#[derive(Clone, Debug, Eq, PartialEq)]
struct SizeLimitPrepTarget {
    side: &'static str,
    tree: PathBuf,
    target_directory: PathBuf,
    is_temp_worktree: bool,
}

/// Returns `true` when `tree` configures `.size-limit.json` and declares a
/// `size-limit:prepare` script in `package.json`.
fn needs_size_limit_prepare(tree: &Path) -> Result<bool> {
    if !tree.join(SIZE_LIMIT_CONFIG).is_file() {
        return Ok(false);
    }
    let manifest = tree.join("package.json");
    if !manifest.is_file() {
        return Ok(false);
    }
    let text = std::fs::read_to_string(&manifest)
        .with_context(|| format!("reading {}", manifest.display()))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", manifest.display()))?;
    Ok(json
        .get("scripts")
        .and_then(|scripts| scripts.get(SIZE_LIMIT_PREPARE_SCRIPT))
        .and_then(serde_json::Value::as_str)
        .is_some())
}

/// Lists the trees (`head`, `base`, and uncached `reference`) whose gitignored
/// `size-limit` artifacts must be built during `xtask perf build` before egress
/// deny.
fn size_limit_prep_targets(
    root: &Path,
    base_tree: &Path,
    reference: Option<&Reference>,
    target_directory: &Path,
) -> Result<Vec<SizeLimitPrepTarget>> {
    if !root.join(SIZE_LIMIT_CONFIG).is_file() {
        return Ok(Vec::new());
    }
    let mut candidates = vec![
        SizeLimitPrepTarget {
            side: "head",
            tree: root.to_path_buf(),
            target_directory: target_directory.to_path_buf(),
            is_temp_worktree: false,
        },
        SizeLimitPrepTarget {
            side: "base",
            tree: base_tree.to_path_buf(),
            target_directory: target_directory.join(BASE_TARGET),
            is_temp_worktree: true,
        },
    ];
    if reference.is_some_and(|r| !r.cached) {
        candidates.push(SizeLimitPrepTarget {
            side: "reference",
            tree: reference_tree(root),
            target_directory: target_directory.join(REFERENCE_TARGET),
            is_temp_worktree: true,
        });
    }
    let mut targets = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        if needs_size_limit_prepare(&candidate.tree)? {
            targets.push(candidate);
        }
    }
    Ok(targets)
}

fn pnpm_install_command(pnpm: &OsStr, tree: &Path, offline: bool) -> Command {
    let mut command = Command::new(pnpm);
    command
        .current_dir(tree)
        .args(["install", "--frozen-lockfile"]);
    if offline {
        command.arg("--offline");
    } else {
        command.arg("--prefer-offline");
    }
    command
}

fn pnpm_size_limit_prepare_command(
    pnpm: &OsStr,
    target: &SizeLimitPrepTarget,
    head_xtask_bin: Option<&Path>,
) -> Command {
    let mut command = Command::new(pnpm);
    command
        .current_dir(&target.tree)
        .args(["run", SIZE_LIMIT_PREPARE_SCRIPT]);
    if target.is_temp_worktree {
        // Temp worktrees must render docs with their own commit's xtask
        // compiled into their isolated target directory, never HEAD's xtask.
        let abs_target = std::path::absolute(&target.target_directory)
            .unwrap_or_else(|_| target.target_directory.clone());
        command
            .env_remove("GOODFETCH_XTASK_BIN")
            .env("CARGO_TARGET_DIR", abs_target);
    } else if let Some(exe) = head_xtask_bin {
        command.env("GOODFETCH_XTASK_BIN", exe);
    }
    command
}

/// Prepares gitignored `size-limit` inputs in `root`, `base_tree`, and (on
/// cache miss) `reference_tree` before egress deny: installs workspace
/// `node_modules` in temp worktrees (or when absent in `root`) via
/// `pnpm install --frozen-lockfile --offline` (falling back to
/// `--prefer-offline` if an older commit's lockfile needs packages absent from
/// HEAD's warm store), then runs `pnpm run size-limit:prepare`.
fn prepare_size_limit_trees_with(
    pnpm: &OsStr,
    root: &Path,
    base_tree: &Path,
    reference: Option<&Reference>,
    target_directory: &Path,
    head_xtask_bin: Option<&Path>,
) -> Result<()> {
    let never_cancel = AtomicBool::new(false);
    for target in size_limit_prep_targets(root, base_tree, reference, target_directory)? {
        if target.is_temp_worktree || !target.tree.join("node_modules").is_dir() {
            let mut offline_install = pnpm_install_command(pnpm, &target.tree, true);
            let offline_what = format!("pnpm install --offline in the {}", target.side);
            if let Err(offline_err) = run_side_command(
                target.side,
                &mut offline_install,
                &offline_what,
                &never_cancel,
                false,
            ) {
                output::error(&format!(
                    "[{}] {offline_err}; retrying pnpm install with --prefer-offline before egress deny",
                    target.side
                ));
                let mut online_install = pnpm_install_command(pnpm, &target.tree, false);
                run_side_command(
                    target.side,
                    &mut online_install,
                    &format!("pnpm install --prefer-offline in the {}", target.side),
                    &never_cancel,
                    false,
                )?;
            }
        }
        let mut prepare = pnpm_size_limit_prepare_command(pnpm, &target, head_xtask_bin);
        run_side_command(
            target.side,
            &mut prepare,
            &format!("running {SIZE_LIMIT_PREPARE_SCRIPT} in the {}", target.side),
            &never_cancel,
            false,
        )?;
    }
    Ok(())
}

fn measure_head_base_aux_reports_if_enabled(
    root: &Path,
    tree: &Path,
    out: &Path,
    size_limit: BundleRunner,
    skip_aux: bool,
) -> Result<AuxReports> {
    if skip_aux {
        return Ok(AuxReports::default());
    }
    measure_head_base_aux_reports(root, tree, out, size_limit)
}

fn measure_head_base_aux_reports(
    root: &Path,
    tree: &Path,
    out: &Path,
    size_limit: BundleRunner,
) -> Result<AuxReports> {
    let (size_base, size_head) = if root.join(SIZE_LIMIT_CONFIG).is_file() {
        let size_base = tree
            .join(SIZE_LIMIT_CONFIG)
            .is_file()
            .then(|| size_limit(root, tree, &out.join("size-base.json")))
            .transpose()?;
        let size_head = size_limit(root, root, &out.join("size-head.json"))?;
        (size_base, Some(size_head))
    } else {
        (None, None)
    };
    let (protocol_base, protocol_head) = if protocol::has_snapshots(root) {
        let protocol_base = protocol::has_snapshots(tree)
            .then(|| protocol::extract_tree(tree, &out.join("protocol-base.json")))
            .transpose()?;
        let protocol_head = protocol::extract_tree(root, &out.join("protocol-head.json"))?;
        (protocol_base, Some(protocol_head))
    } else {
        (None, None)
    };
    Ok((size_base, size_head, protocol_base, protocol_head))
}

fn write_ordered_report(
    report: &Path,
    targets: &[String],
    chunks: &BTreeMap<String, String>,
) -> Result<()> {
    let mut out = File::create(report).with_context(|| format!("creating {}", report.display()))?;
    for target in targets {
        if let Some(chunk) = chunks.get(target) {
            out.write_all(chunk.as_bytes())
                .with_context(|| format!("writing {target} to {}", report.display()))?;
            if !chunk.is_empty() && !chunk.ends_with('\n') {
                out.write_all(b"\n")
                    .with_context(|| format!("writing newline to {}", report.display()))?;
            }
        }
    }
    Ok(())
}

/// Verifies that every figure in `measured_jsonl` matches `cached_jsonl` within
/// [`SHADOW_TOLERANCE_BASIS_POINTS`] (`0.5%`), failing loudly on any drift or
/// missing/extra figure.
fn verify_shadow_diff(
    side: &str,
    target: &str,
    cached_jsonl: &str,
    measured_jsonl: &str,
) -> Result<()> {
    let dir = tempfile::tempdir().context("creating shadow-diff scratch directory")?;
    let cached_path = dir.path().join("cached.jsonl");
    let measured_path = dir.path().join("measured.jsonl");
    std::fs::write(&cached_path, cached_jsonl).context("writing cached shadow JSONL")?;
    std::fs::write(&measured_path, measured_jsonl).context("writing measured shadow JSONL")?;

    let cached_map: BTreeMap<String, u64> = gungraun::read(&[&cached_path])?
        .into_iter()
        .filter_map(|m| m.head_value().map(|v| (m.id(), v)))
        .collect();
    let measured_map: BTreeMap<String, u64> = gungraun::read(&[&measured_path])?
        .into_iter()
        .filter_map(|m| m.head_value().map(|v| (m.id(), v)))
        .collect();

    for (id, &cached_val) in &cached_map {
        let Some(&measured_val) = measured_map.get(id) else {
            bail!(
                "perf cache shadow mismatch on {side} {target}: cached figure `{id}` missing from fresh measurement",
            );
        };
        if exceeds_shadow_tolerance(cached_val, measured_val) {
            bail!(
                "perf cache shadow mismatch on {side} {target}: `{id}` cached={cached_val} vs measured={measured_val} (exceeds 0.50% tolerance)",
            );
        }
    }
    for id in measured_map.keys() {
        if !cached_map.contains_key(id) {
            bail!(
                "perf cache shadow mismatch on {side} {target}: fresh measurement figure `{id}` missing from cache",
            );
        }
    }
    Ok(())
}

fn exceeds_shadow_tolerance(cached: u64, measured: u64) -> bool {
    if cached == measured {
        return false;
    }
    if cached == 0 || measured == 0 {
        return true;
    }
    let diff = u128::from(cached.abs_diff(measured));
    diff * 10_000 > u128::from(cached) * u128::from(SHADOW_TOLERANCE_BASIS_POINTS)
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum PoolSide {
    Base,
    Head,
    Reference,
    Admission,
}

impl PoolSide {
    const fn label(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Head => "head",
            Self::Reference => "reference",
            Self::Admission => "admission",
        }
    }
}

/// Pool concurrency policy derived from `GOODFETCH_PERF_JOBS` and available RAM.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct PoolPolicy {
    budget: usize,
    serialize_heavy: bool,
}

impl PoolPolicy {
    fn new(budget: usize, serialize_heavy: bool) -> Self {
        Self {
            budget: budget.max(1),
            serialize_heavy,
        }
    }

    fn target_parallelism(self, target: &str) -> TargetParallelism {
        target_parallelism(target, self.budget, self.serialize_heavy)
    }

    fn admission_tokens(self, target: &str) -> usize {
        if self.serialize_heavy && is_heavy_memory_target(target) {
            self.budget
        } else {
            1
        }
    }
}

/// Pool token reservation and inner `GUNGRAUN_PARALLEL` concurrency for one
/// benchmark job.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct TargetParallelism {
    /// Tokens reserved in the global [`TokenPool`] (`budget` forces exclusive
    /// 1-at-a-time execution alongside zero sibling jobs).
    pool_tokens: usize,
    /// Value passed to `GUNGRAUN_PARALLEL` inside the job process.
    gungraun_parallel: usize,
}

/// Returns `true` when `GOODFETCH_PERF_JOBS` is unset and available host RAM
/// is at or below [`LOW_MEM_POOL_THRESHOLD_GIB`] (`<= 24 GiB`), requiring
/// exclusive serialization of heavy memory targets.
fn should_serialize_heavy_perf_jobs(
    explicit_perf_jobs: bool,
    mem_available_gib: Option<u64>,
) -> bool {
    !explicit_perf_jobs && mem_available_gib.is_some_and(|gib| gib <= LOW_MEM_POOL_THRESHOLD_GIB)
}

/// Returns `true` for high-RSS Valgrind DHAT/Callgrind targets
/// (`goodfetch-foxhound/*` and `*/heap` / `*_heap`) that can OOM a `<= 24 GiB`
/// runner when executed concurrently.
fn is_heavy_memory_target(target: &str) -> bool {
    target.starts_with("goodfetch-foxhound/")
        || target.ends_with("/heap")
        || target.ends_with("_heap")
}

struct PoolJob {
    side: PoolSide,
    target: String,
    priority: u8,
    tokens: usize,
    part: PathBuf,
    gungraun_home: Option<PathBuf>,
    what: String,
    command: Command,
}

struct RunningJob {
    side: PoolSide,
    target: String,
    tokens: usize,
    part: PathBuf,
    gungraun_home: Option<PathBuf>,
    what: String,
    child: Child,
}

struct FinishedJob {
    side: PoolSide,
    target: String,
    part: PathBuf,
    gungraun_home: Option<PathBuf>,
}

/// Priority tier for longest-first measurement scheduling:
/// `goodfetch-frontier/heap` first, then other `*/heap`, then remaining targets.
fn target_priority(target: &str) -> u8 {
    if target == FRONTIER_HEAP_TARGET {
        0
    } else if target.ends_with("/heap") {
        1
    } else {
        2
    }
}

/// Token reservation inside the global pool budget (`GUNGRAUN_PARALLEL=P`).
fn target_tokens(target: &str, budget: usize) -> usize {
    let budget = budget.max(1);
    if target == FRONTIER_HEAP_TARGET {
        FRONTIER_HEAP_MAX_PARALLEL.min(budget)
    } else {
        1
    }
}

/// Computes both [`TokenPool`] token reservation and `GUNGRAUN_PARALLEL` for
/// `target`. On low-memory hosts (`serialize_heavy == true`), heavy targets
/// reserve the full pool `budget` so only one runs at a time while pinning
/// `GUNGRAUN_PARALLEL=1` so Valgrind never fans out inside the job.
fn target_parallelism(target: &str, budget: usize, serialize_heavy: bool) -> TargetParallelism {
    let budget = budget.max(1);
    if serialize_heavy && is_heavy_memory_target(target) {
        return TargetParallelism {
            pool_tokens: budget,
            gungraun_parallel: 1,
        };
    }
    let tokens = target_tokens(target, budget);
    TargetParallelism {
        pool_tokens: tokens,
        gungraun_parallel: tokens,
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing {}", path.display())),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "constructs one isolated pool job for a side/target with explicit directories"
)]
fn make_bench_job(
    side: PoolSide,
    plan_index: usize,
    target: &str,
    policy: PoolPolicy,
    gungraun_root: &Path,
    parts_dir: &Path,
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
) -> PoolJob {
    let parallelism = policy.target_parallelism(target);
    let gungraun_home = gungraun_root.join(format!("{}-{plan_index}", side.label()));
    let part = parts_dir.join(format!("{}-{plan_index}.jsonl", side.label()));
    let mut command = cargo_bench(cargo, folder, target_directory, target);
    apply_startup_binary_env(&mut command, target, target_directory);
    command
        .env("GUNGRAUN_HOME", &gungraun_home)
        .env(
            "GUNGRAUN_PARALLEL",
            parallelism.gungraun_parallel.to_string(),
        )
        .arg("--");
    PoolJob {
        side,
        target: target.to_owned(),
        priority: target_priority(target),
        tokens: parallelism.pool_tokens,
        part,
        gungraun_home: Some(gungraun_home),
        what: format!("measuring the {}'s {target}", side.label()),
        command,
    }
}

/// Bounded wait-any token pool. Dropping before all jobs complete kills every
/// active sibling process group.
#[derive(Default)]
struct TokenPool {
    running: Vec<RunningJob>,
    used_tokens: usize,
}

impl TokenPool {
    fn next_runnable_index(&self, pending: &VecDeque<PoolJob>, budget: usize) -> Option<usize> {
        let head = pending.front()?;
        if self.used_tokens + head.tokens <= budget {
            return Some(0);
        }
        // Backfill smaller jobs only while blocked by a running large job so
        // waiting large jobs are never starved once active large jobs drain.
        let blocked_by_large = self.running.iter().any(|job| job.tokens > 1);
        if !blocked_by_large {
            return None;
        }
        pending
            .iter()
            .position(|job| self.used_tokens + job.tokens <= budget)
    }

    fn spawn(&mut self, mut job: PoolJob) -> Result<()> {
        File::create(&job.part).with_context(|| format!("creating {}", job.part.display()))?;
        child_cargo::set_own_process_group(&mut job.command);
        let child = spawn_measured(&mut job.command, &job.part, &job.what)?;
        self.used_tokens += job.tokens;
        self.running.push(RunningJob {
            side: job.side,
            target: job.target,
            tokens: job.tokens,
            part: job.part,
            gungraun_home: job.gungraun_home,
            what: job.what,
            child,
        });
        Ok(())
    }

    fn wait_any(&mut self) -> Result<Option<FinishedJob>> {
        if self.running.is_empty() {
            return Ok(None);
        }
        loop {
            for index in 0..self.running.len() {
                let job = &mut self.running[index];
                if let Some(status) = job
                    .child
                    .try_wait()
                    .with_context(|| format!("{}: waiting", job.what))?
                {
                    let finished = self.running.swap_remove(index);
                    self.used_tokens = self.used_tokens.saturating_sub(finished.tokens);
                    if !status.success() {
                        bail!("{} failed with {status}", finished.what);
                    }
                    return Ok(Some(FinishedJob {
                        side: finished.side,
                        target: finished.target,
                        part: finished.part,
                        gungraun_home: finished.gungraun_home,
                    }));
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for TokenPool {
    fn drop(&mut self) {
        for job in &mut self.running {
            child_cargo::kill_process_group(&mut job.child);
            let _ = job.child.wait();
        }
    }
}

/// Runs `jobs` in a single bounded wait-any token pool ordered longest-first.
/// Deletes each job's isolated `gungraun_home` immediately after reading its
/// JSONL `part` to keep peak disk usage bounded.
/// When `emit_tail` is `true`, emits [`TAIL_ACTIVE_MARKER`] (and calls
/// `on_tail`) once when `pending.is_empty() && used_tokens <= 2`, or once at
/// loop drain (`active=0`) if the final running job held more than 2 tokens.
fn run_pool(
    mut jobs: Vec<PoolJob>,
    budget: usize,
    emit_tail: bool,
    mut on_tail: Option<&mut dyn FnMut(usize)>,
) -> Result<Vec<(PoolSide, String, String)>> {
    let budget = budget.max(1);
    jobs.sort_by_key(|job| job.priority);
    let mut pending: VecDeque<PoolJob> = jobs.into();
    let had_jobs = !pending.is_empty();
    let mut pool = TokenPool::default();
    let mut completed = Vec::with_capacity(pending.len());
    let mut tail_emitted = false;

    while !pending.is_empty() || !pool.running.is_empty() {
        while let Some(index) = pool.next_runnable_index(&pending, budget) {
            let job = pending
                .remove(index)
                .expect("invariant: runnable index is within pending");
            pool.spawn(job)?;
        }
        if emit_tail
            && !tail_emitted
            && pending.is_empty()
            && !pool.running.is_empty()
            && pool.used_tokens <= TAIL_ACTIVE_THRESHOLD
        {
            tail_emitted = true;
            let active = pool.used_tokens;
            output::error(&format!("{TAIL_ACTIVE_MARKER} (active={active})"));
            if let Some(callback) = on_tail.as_deref_mut() {
                callback(active);
            }
        }
        if let Some(finished) = pool.wait_any()? {
            let chunk = std::fs::read_to_string(&finished.part)
                .with_context(|| format!("reading {}", finished.part.display()))?;
            if let Some(home) = finished.gungraun_home.as_deref() {
                remove_dir_if_exists(home)?;
            }
            completed.push((finished.side, finished.target, chunk));
        }
    }
    if emit_tail && had_jobs && !tail_emitted {
        output::error(&format!("{TAIL_ACTIVE_MARKER} (active=0)"));
        if let Some(callback) = on_tail {
            callback(0);
        }
    }
    Ok(completed)
}

/// Measures one `side`'s `targets` through the bounded wait-any token pool,
/// writing `report` in `targets` order and returning per-target raw JSONL
/// chunks.
#[cfg(test)]
fn measure_at_once_with_workers(
    side: &str,
    targets: &[String],
    report: &Path,
    workers: usize,
    command: impl Fn(&str, usize) -> Command,
) -> Result<BTreeMap<String, String>> {
    let folder = report.with_extension("parts");
    if folder.exists() {
        std::fs::remove_dir_all(&folder)
            .with_context(|| format!("removing {}", folder.display()))?;
    }
    std::fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let budget = workers.max(1);
    let jobs: Vec<PoolJob> = targets
        .iter()
        .enumerate()
        .map(|(index, target)| {
            let tokens = target_tokens(target, budget);
            let mut cmd = command(target, tokens);
            cmd.env("GUNGRAUN_PARALLEL", tokens.to_string());
            PoolJob {
                side: PoolSide::Reference,
                target: target.clone(),
                priority: target_priority(target),
                tokens,
                part: folder.join(format!("{index}.jsonl")),
                gungraun_home: None,
                what: format!("measuring the {side}'s {target}"),
                command: cmd,
            }
        })
        .collect();
    let completed = run_pool(jobs, budget, false, None)?;
    let by_target: BTreeMap<String, String> = completed
        .into_iter()
        .map(|(_, target, chunk)| (target, chunk))
        .collect();
    write_ordered_report(report, targets, &by_target)?;
    std::fs::remove_dir_all(&folder).with_context(|| format!("removing {}", folder.display()))?;
    Ok(by_target)
}

/// Derives `(package/bench_target, gungraun_filter)` from a benchmark subject
/// (`<package>/<file>::<group>::<function>[/<id>]`).
fn admission_filter(subject: &str) -> Option<(String, String)> {
    let (package, rest) = subject.split_once('/')?;
    let (module_path, filter) = match rest.split_once('/') {
        Some((module_path, id)) => (module_path, format!("{module_path}::{id}")),
        None => (rest, rest.to_owned()),
    };
    let file = module_path.split("::").next()?;
    if package.is_empty() || file.is_empty() || filter.is_empty() {
        return None;
    }
    Some((format!("{package}/{file}"), filter))
}

fn admission_command(
    cargo: &OsStr,
    root: &Path,
    target_directory: &Path,
    target: &str,
    filter: &str,
    gungraun_home: &Path,
) -> Command {
    let mut command = cargo_bench(cargo, root, target_directory, target);
    apply_startup_binary_env(&mut command, target, target_directory);
    command
        .env("GUNGRAUN_HOME", gungraun_home)
        .env("GUNGRAUN_PARALLEL", "1")
        .args(["--", filter]);
    command
}

/// Runs each new benchmark (present in `head_report`, absent from `base_report`)
/// 20 more times through the wait-any pool, filtered by exact benchmark module
/// path (`--bench <name> -- <filter>`), returning the admission reports folder
/// or `None` when no benchmark is new.
fn admit(
    cargo: &OsStr,
    root: &Path,
    plan: &Plan,
    base_report: &Path,
    head_report: &Path,
    policy: PoolPolicy,
    emit_tail: bool,
) -> Result<Option<PathBuf>> {
    let new_benchmarks: BTreeSet<(String, String)> =
        gungraun::read_joined(&[base_report], &[head_report])?
            .into_iter()
            .filter(|measured| measured.base.is_none() && measured.head_value().is_some())
            .filter_map(|measured| admission_filter(&measured.subject))
            .filter(|(target, _)| plan.head_targets.contains(target))
            .collect();
    if new_benchmarks.is_empty() {
        return Ok(None);
    }
    let folder = out(root).join("admission");
    std::fs::create_dir_all(&folder).context("creating the admission folder")?;
    let gungraun_homes = std::path::absolute(out(root).join("admission-gungraun"))
        .context("resolving gungraun's admission folder")?;
    let mut jobs = Vec::with_capacity(budget::ADMISSION_RUNS * new_benchmarks.len());
    for run in 1..=budget::ADMISSION_RUNS {
        for (index, (target, filter)) in new_benchmarks.iter().enumerate() {
            let name = format!("run-{run:02}-{index}");
            let report = folder.join(format!("{name}.jsonl"));
            let gungraun_home = gungraun_homes.join(&name);
            let command = admission_command(
                cargo,
                root,
                &plan.target_directory,
                target,
                filter,
                &gungraun_home,
            );
            jobs.push(PoolJob {
                side: PoolSide::Admission,
                target: target.clone(),
                priority: 0,
                tokens: policy.admission_tokens(target),
                part: report,
                gungraun_home: Some(gungraun_home),
                what: format!("admission run {run} of {target} ({filter})"),
                command,
            });
        }
    }
    let _ = run_pool(jobs, policy.budget, emit_tail, None)?;
    remove_dir_if_exists(&gungraun_homes)?;
    Ok(Some(folder))
}

/// Copies every report into the JUnit folder the job uploads.
fn copy_reports(root: &Path) -> Result<()> {
    let out = out(root);
    let junit = root.join(JUNIT).join("perf");
    std::fs::create_dir_all(&junit).context("creating target/junit/perf")?;
    for name in [
        "base.jsonl",
        "head.jsonl",
        "size-base.json",
        "size-head.json",
        "protocol-base.json",
        "protocol-head.json",
        "reference.jsonl",
        "size-reference.json",
        "protocol-reference.json",
    ] {
        let from = out.join(name);
        if from.is_file() {
            std::fs::copy(&from, junit.join(name))
                .with_context(|| format!("copying {}", from.display()))?;
        }
    }
    let admission = out.join("admission");
    if admission.is_dir() {
        let to = junit.join("admission");
        std::fs::create_dir_all(&to).context("creating target/junit/perf/admission")?;
        for entry in std::fs::read_dir(&admission).context("reading the admission folder")? {
            let entry = entry?;
            std::fs::copy(entry.path(), to.join(entry.file_name()))
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// The workspace's `<crate>/<bench target>`s at `root`.
fn bench_targets(cargo: &OsStr, root: &Path) -> Result<BTreeSet<String>> {
    // A base from before the workspace existed has no bench target.
    if !root.join("Cargo.toml").is_file() {
        return Ok(BTreeSet::new());
    }
    Ok(metadata::packages(cargo, root)?
        .into_iter()
        .flat_map(|package| {
            package
                .targets
                .into_iter()
                .filter(|target| target.kind.iter().any(|kind| kind == "bench"))
                .map(move |target| format!("{}/{}", package.name, target.name))
        })
        .collect())
}

/// Removes the reference build's worktree, which each build checks out
/// afresh, and its record, and nothing else: the base's stays for the next
/// build, and never a repository-wide `git worktree prune`, which in the
/// container (where only this worktree is mounted) would drop the record of
/// every other unlocked worktree, whose folders it cannot see.
fn remove_reference_tree(root: &Path) -> Result<()> {
    let tree = reference_tree(root);
    if has_valid_worktree(&tree) {
        git::text(
            root,
            &["worktree", "remove", "--force", &tree.to_string_lossy()],
        )?;
        return Ok(());
    }
    remove_stale_tree(root, &tree, "perf reference worktree")
}

fn cargo_command(cargo: &OsStr, folder: &Path, target_directory: &Path) -> Command {
    let mut command = crate::child_cargo::command(cargo);
    command
        .current_dir(folder)
        .env("CARGO_TARGET_DIR", target_directory)
        // Older `base`/`reference` worktrees run unpatched `build.rs` `git status`;
        // `GIT_OPTIONAL_LOCKS=0` keeps them from rewriting `.git/worktrees/*/index`.
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env_remove(CALLGRIND_NAMES_ENV);
    for spec in STARTUP_BINARIES {
        command.env_remove(spec.env_var);
    }
    command
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct StartupBinarySpec {
    target: &'static str,
    package: &'static str,
    env_var: &'static str,
}

const STARTUP_BINARIES: [StartupBinarySpec; 2] = [
    StartupBinarySpec {
        target: "goodfetch-collie/startup",
        package: COLLIE_PACKAGE,
        env_var: STARTUP_COLLIE_BIN_ENV,
    },
    StartupBinarySpec {
        target: "goodfetch-foxhound/startup",
        package: FOXHOUND_PACKAGE,
        env_var: STARTUP_FOXHOUND_BIN_ENV,
    },
];

impl StartupBinarySpec {
    fn binary_file_name(self) -> String {
        format!("{}{}", self.package, std::env::consts::EXE_SUFFIX)
    }

    fn shared_binary_path(self, side_target_directory: &Path) -> PathBuf {
        side_target_directory
            .join("release")
            .join(self.binary_file_name())
    }

    fn isolated_target_directory(side_target_directory: &Path) -> PathBuf {
        side_target_directory.join(STARTUP_ISOLATED_TARGET)
    }

    fn isolated_binary_path(self, side_target_directory: &Path) -> PathBuf {
        let path = Self::isolated_target_directory(side_target_directory)
            .join("release")
            .join(self.binary_file_name());
        std::path::absolute(&path).unwrap_or(path)
    }

    /// Snapshots the freshly built production-only startup executable from
    /// `<side_target>/release/<bin>` into
    /// `<side_target>/perf-startup-isolated/release/<bin>` before
    /// `cargo bench --no-run` can overwrite it with a `[dev-dependencies]`-
    /// unified build (#4437).
    fn copy_to_isolated(self, side_target_directory: &Path) -> Result<()> {
        let src = self.shared_binary_path(side_target_directory);
        let dst = self.isolated_binary_path(side_target_directory);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        match std::fs::remove_file(&dst) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| format!("removing {}", dst.display()));
            }
        }
        std::fs::copy(&src, &dst).with_context(|| {
            format!(
                "copying isolated {} binary from {} to {}",
                self.package,
                src.display(),
                dst.display()
            )
        })?;
        Ok(())
    }
}

fn startup_binary_for_target(target: &str) -> Option<StartupBinarySpec> {
    STARTUP_BINARIES
        .into_iter()
        .find(|spec| spec.target == target)
}

fn apply_startup_binary_env(command: &mut Command, target: &str, side_target_directory: &Path) {
    if let Some(spec) = startup_binary_for_target(target) {
        command.env(
            spec.env_var,
            spec.isolated_binary_path(side_target_directory),
        );
    }
}

/// Builds isolated production-only `--profile bench` startup executables for
/// any selected startup bench targets (`goodfetch-collie/startup`,
/// `goodfetch-foxhound/startup`) using the shared `side_target_directory`,
/// one separate `cargo build --bin` per binary without
/// [`BENCH_FEATURE_UNIFIER_PACKAGE`] or `[dev-dependencies]` feature
/// unification (#4437). Callers run these before [`cargo_bench_batches`] and
/// copy `<side_target>/release/<bin>` into
/// `<side_target>/perf-startup-isolated/release/<bin>` via
/// [`StartupBinarySpec::copy_to_isolated`].
fn cargo_startup_binary_builds(
    cargo: &OsStr,
    folder: &Path,
    side_target_directory: &Path,
    targets: &[String],
) -> Vec<(StartupBinarySpec, String, Command)> {
    let mut builds = Vec::new();
    for spec in STARTUP_BINARIES {
        if !targets.iter().any(|target| target == spec.target) {
            continue;
        }
        let mut command = cargo_command(cargo, folder, side_target_directory);
        command.args([
            "build",
            "--locked",
            "--profile",
            "bench",
            "--package",
            spec.package,
            "--bin",
            spec.package,
            "--features",
            "executable",
        ]);
        builds.push((spec, format!("isolated {} binary", spec.package), command));
    }
    builds
}

/// Packages whose feature sets diverge from the workspace's library bench
/// crates (and from each other): `goodfetch-collie`'s `[dev-dependencies]`
/// activates `opentelemetry` and `test-util` on itself, and
/// `goodfetch-foxhound/executable` enables `reqwest/json` (absent from
/// `goodfetch-dev-workspace-hack` and `goodfetch-fetch-tier`) and, on older
/// reference commits without `goodfetch-dev-workspace-hack`, pulls
/// `tokio/{rt-multi-thread,signal}` and `opentelemetry/logs` into library
/// crates. Always partitioning `goodfetch-foxhound` and `goodfetch-collie`
/// away from library bench crates (up to 3 feature-isolated partitions) keeps
/// every batched `--no-run` build's feature set identical to per-target
/// `perf run` invocations.
const COLLIE_PACKAGE: &str = "goodfetch-collie";
const FOXHOUND_PACKAGE: &str = "goodfetch-foxhound";

/// Groups `targets` (`<crate>/<bench>`) into batched `cargo bench --no-run`
/// commands so all targets of a tree compile and thin-LTO-link in parallel
/// without building unused lib bench harnesses (as `--benches` would),
/// without cross-contaminating features between library crates,
/// `goodfetch-foxhound`, and `goodfetch-collie`, and without compiling
/// unselected Cartesian-product benches on asymmetric target lists.
fn cargo_bench_batches(
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    targets: &[String],
    json_messages: bool,
) -> Vec<(String, Command)> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut lib_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut foxhound_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut collie_by_pkg: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for target in targets {
        let (package, bench) = target.split_once('/').unwrap_or((target, target));
        let partition = match package {
            FOXHOUND_PACKAGE => &mut foxhound_by_pkg,
            COLLIE_PACKAGE => &mut collie_by_pkg,
            _ => &mut lib_by_pkg,
        };
        partition.entry(package).or_default().insert(bench);
    }
    let mut batches = Vec::new();
    for partition in [lib_by_pkg, foxhound_by_pkg, collie_by_pkg] {
        let mut by_benches: BTreeMap<BTreeSet<&str>, BTreeSet<&str>> = BTreeMap::new();
        for (package, benches) in partition {
            by_benches.entry(benches).or_default().insert(package);
        }
        for (benches, packages) in by_benches {
            batches.push(cargo_bench_batch(
                cargo,
                folder,
                target_directory,
                &packages,
                &benches,
                json_messages,
            ));
        }
    }
    batches
}

fn cargo_bench_batch(
    cargo: &OsStr,
    folder: &Path,
    target_directory: &Path,
    packages: &BTreeSet<&str>,
    benches: &BTreeSet<&str>,
    json_messages: bool,
) -> (String, Command) {
    let mut command = cargo_command(cargo, folder, target_directory);
    command.args(["bench", "--locked"]);
    for package in packages {
        command.args(["--package", package]);
    }
    if !packages.contains(BENCH_FEATURE_UNIFIER_PACKAGE)
        && folder.join(BENCH_FEATURE_UNIFIER_MANIFEST).is_file()
    {
        command.args(["--package", BENCH_FEATURE_UNIFIER_PACKAGE]);
    }
    for bench in benches {
        command.args(["--bench", bench]);
    }
    command.arg("--no-run");
    if json_messages {
        command.arg("--message-format=json-render-diagnostics");
    }
    let count = packages.len() * benches.len();
    let label = if count == 1 {
        let package = packages.iter().next().copied().unwrap_or_default();
        let bench = benches.iter().next().copied().unwrap_or_default();
        format!("{package}/{bench}")
    } else {
        format!(
            "{count} targets ({})",
            packages.iter().copied().collect::<Vec<_>>().join(", ")
        )
    };
    (label, command)
}

/// `cargo bench` of one `<crate>/<bench target>`, with the `bench` profile.
///
/// When the workspace at `folder` includes [`BENCH_FEATURE_UNIFIER_PACKAGE`],
/// selects it alongside `package` so Cargo resolver 3 unifies features identically
/// with `xtask counts --deep` and `[head]` reuses its warm `--profile bench`
/// artifacts.
fn cargo_bench(cargo: &OsStr, folder: &Path, target_directory: &Path, target: &str) -> Command {
    let (package, bench) = target.split_once('/').unwrap_or((target, target));
    let mut command = cargo_command(cargo, folder, target_directory);
    command.args(["bench", "--locked", "--package", package]);
    if package != BENCH_FEATURE_UNIFIER_PACKAGE
        && folder.join(BENCH_FEATURE_UNIFIER_MANIFEST).is_file()
    {
        command.args(["--package", BENCH_FEATURE_UNIFIER_PACKAGE]);
    }
    command.args(["--bench", bench]);
    command
}

/// Starts `command` with gungraun's JSON output, appending its stdout to
/// `report`.
fn spawn_measured(command: &mut Command, report: &Path, what: &str) -> Result<Child> {
    gungraun_output(command, report)?
        .spawn()
        .with_context(|| format!("{what}: starting"))
}

/// `command` set up to write gungraun's JSON summaries to the end of
/// `report`.
pub(crate) fn gungraun_output<'command>(
    command: &'command mut Command,
    report: &Path,
) -> Result<&'command mut Command> {
    let file = std::fs::OpenOptions::new()
        .append(true)
        .open(report)
        .with_context(|| format!("opening {}", report.display()))?;
    Ok(command
        .env("GUNGRAUN_OUTPUT_FORMAT", "json")
        .env("GUNGRAUN_NOSUMMARY", "true")
        // A container's default seccomp profile refuses the personality
        // call that turns ASLR off, which only Callgrind's cache simulation
        // is sensitive to; no gated figure uses it, and admission catches
        // any spread.
        .env("GUNGRAUN_ALLOW_ASLR", "yes")
        .stdout(file))
}

#[cfg(test)]
#[cfg(unix)]
mod tests;
