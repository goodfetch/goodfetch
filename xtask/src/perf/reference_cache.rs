//! Host-local fingerprinted multi-entry results cache for `xtask perf`
//! (amended ADR 0071, Spec #4141 / #4161 / W2-C).
//!
//! Stores strictly host-local benchmark results outside Git (by default
//! `<target_directory>/perf-reference-cache.json`) in a bounded multi-entry
//! store (`SCHEMA_VERSION = 4`):
//! - **Commit-keyed entries** keyed by `(commit, target, tree_position,
//!   host_fingerprint)`, written ONLY from clean Git trees, plus per-side
//!   metadata (`absent_targets`, `size_json`, `protocol_json`).
//! - **Head executable SHA-256 entries** keyed by `(target, sha256(exe),
//!   host_fingerprint)` so unchanged head bench binaries reuse earlier counts
//!   even on dirty working trees.
//!
//! Any change to any [`HostFingerprint`] field (`cpu_model`, `kernel`,
//! `rustc_version`, `ci_image_digest`, `valgrind_version`,
//! `gungraun_runner_version`, `glibc_version`, `tmpdir`, `rustflags`,
//! `cargo_profile_bench`, `callgrind_names`) invalidates lookup automatically.
//!
//! Size: one concern, the host-local fingerprinted perf results cache store
//! (schema versioning, host fingerprinting, advisory-locked RMW persistence,
//! LRU eviction, and quarantine).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI tool outside loom-tested async crates (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Current schema version of the host-local multi-entry perf results cache JSON file.
pub(crate) const SCHEMA_VERSION: u32 = 4;

/// Default filename inside Cargo's `target_directory` (git-ignored, host-local).
pub(crate) const DEFAULT_CACHE_FILE: &str = "perf-reference-cache.json";

/// Bounded capacity for commit-keyed per-target entries (LRU-evicted).
pub(crate) const MAX_COMMIT_TARGET_ENTRIES: usize = 512;

/// Bounded capacity for commit-keyed per-side metadata records (LRU-evicted).
pub(crate) const MAX_COMMIT_SIDE_RECORDS: usize = 64;

/// Bounded capacity for head executable SHA-256 entries (LRU-evicted).
pub(crate) const MAX_HEAD_EXE_ENTRIES: usize = 256;

/// Environment variable that alters Callgrind symbol naming and invalidates cache.
const CALLGRIND_NAMES_ENV: &str = "GOODFETCH_CALLGRIND_NAMES";

/// Binary-benchmark targets whose compiled bench driver only spawns an external
/// `CARGO_BIN_EXE_*` executable and reads runtime fixtures (e.g. `hello.jsonl`),
/// so hashing the bench driver executable alone can produce false cache hits
/// when the tested binary or fixture changes (`#4474` N-01). Excluded from
/// `head_executables` reuse (clean-commit `commit_targets` caching remains valid).
pub(crate) const HEAD_EXECUTABLE_EXCLUDED_TARGETS: &[&str] =
    &["goodfetch-collie/startup", "goodfetch-foxhound/startup"];

/// Returns `true` when `target` is safe to reuse from the `head_executables`
/// SHA-256 cache (i.e. not a binary-benchmark wrapper whose measured payload
/// lives outside the bench driver executable).
pub(crate) fn allows_head_executable_cache(target: &str) -> bool {
    !HEAD_EXECUTABLE_EXCLUDED_TARGETS.contains(&target)
}

/// Monotonic counter for unique atomic temp filenames within one process.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Which tree position a commit-keyed cache entry came from.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TreePosition {
    Base,
    Head,
    Reference,
}

/// Strictly host-local fingerprint keying perf results cache entries.
/// Changing any single field invalidates cache hits automatically.
///
/// Newer fields carry `#[serde(default)]` so legacy 4-field `--host-fingerprint`
/// overrides in deterministic tests keep deserializing.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostFingerprint {
    pub(crate) cpu_model: String,
    pub(crate) kernel: String,
    pub(crate) rustc_version: String,
    pub(crate) ci_image_digest: String,
    #[serde(default)]
    pub(crate) valgrind_version: String,
    #[serde(default)]
    pub(crate) gungraun_runner_version: String,
    #[serde(default)]
    pub(crate) glibc_version: String,
    #[serde(default)]
    pub(crate) tmpdir: String,
    #[serde(default)]
    pub(crate) rustflags: String,
    #[serde(default)]
    pub(crate) cargo_profile_bench: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) callgrind_names: String,
}

impl HostFingerprint {
    /// Detects the current host's full fingerprint, including toolchain,
    /// Valgrind, `gungraun-runner`, glibc, `TMPDIR`, `RUSTFLAGS`,
    /// `CARGO_ENCODED_RUSTFLAGS`, `CARGO_TARGET_*_RUSTFLAGS`,
    /// `CARGO_PROFILE_BENCH_*`, and `GOODFETCH_CALLGRIND_NAMES`.
    pub(crate) fn detect(root: &Path) -> Self {
        Self {
            cpu_model: detect_cpu_model(),
            kernel: detect_kernel(),
            rustc_version: detect_rustc_version(),
            ci_image_digest: detect_ci_image_digest(root),
            valgrind_version: detect_valgrind_version(),
            gungraun_runner_version: detect_gungraun_runner_version(),
            glibc_version: detect_glibc_version(),
            tmpdir: std::env::var("TMPDIR").unwrap_or_default(),
            rustflags: detect_rustflags(),
            cargo_profile_bench: detect_cargo_profile_bench(),
            callgrind_names: std::env::var(CALLGRIND_NAMES_ENV).unwrap_or_default(),
        }
    }

    /// Deterministic fallback key (`sha256:<64-hex>`) derived from legacy
    /// `HostFingerprint` fields when a checkpoint predates `HostIdentityHard`.
    pub(crate) fn legacy_hard_hash(&self) -> String {
        let mut feed = HardHashFeed::new(b"goodfetch-perf.legacy-host-fingerprint.v1\0");
        feed.str("cpu_model", &self.cpu_model);
        feed.str("kernel", &self.kernel);
        feed.str("rustc_version", &self.rustc_version);
        feed.str("ci_image_digest", &self.ci_image_digest);
        feed.str("valgrind_version", &self.valgrind_version);
        feed.str("gungraun_runner_version", &self.gungraun_runner_version);
        feed.str("glibc_version", &self.glibc_version);
        feed.str("rustflags", &self.rustflags);
        feed.str("callgrind_names", &self.callgrind_names);
        for (k, v) in &self.cargo_profile_bench {
            feed.str(k, v);
        }
        feed.finish()
    }

    /// Short deterministic cache-key hash (16 lowercase hex chars of SHA-256)
    /// over all 11 `HostFingerprint` fields (including `tmpdir`), used to key
    /// CI `perf-ref-*` caches so hosts with matching fingerprints restore each
    /// other's measurements.
    pub(crate) fn cache_key_hash(&self) -> String {
        let Self {
            cpu_model,
            kernel,
            rustc_version,
            ci_image_digest,
            valgrind_version,
            gungraun_runner_version,
            glibc_version,
            tmpdir,
            rustflags,
            cargo_profile_bench,
            callgrind_names,
        } = self;
        let mut feed = HardHashFeed::new(b"goodfetch-perf.host-fingerprint-cache-key.v1\0");
        feed.str("cpu_model", cpu_model);
        feed.str("kernel", kernel);
        feed.str("rustc_version", rustc_version);
        feed.str("ci_image_digest", ci_image_digest);
        feed.str("valgrind_version", valgrind_version);
        feed.str("gungraun_runner_version", gungraun_runner_version);
        feed.str("glibc_version", glibc_version);
        feed.str("tmpdir", tmpdir);
        feed.str("rustflags", rustflags);
        feed.str("callgrind_names", callgrind_names);
        for (k, v) in cargo_profile_bench {
            feed.str(k, v);
        }
        let digest = feed.finish();
        digest
            .strip_prefix("sha256:")
            .unwrap_or(&digest)
            .chars()
            .take(16)
            .collect()
    }
}

/// Domain separator shared byte-for-byte with `goodfetch-bench` and `xtask pgo matrix`.
const HOST_HARD_HASH_DOMAIN: &[u8] = b"goodfetch-bench.host-identity-hard.v1\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransparentHugePagesState {
    Always,
    Madvise,
    Never,
    Unsupported,
    Unknown,
}

impl TransparentHugePagesState {
    const fn label(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Madvise => "madvise",
            Self::Never => "never",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OptimizationFlag {
    Enabled,
    Disabled,
}

impl OptimizationFlag {
    const fn label(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PgoDisclosure {
    Enabled { training_workloads: String },
    Disabled,
}

/// Immutable hardware, kernel, frequency/THP policy, and build equivalence tier
/// hashed deterministically into `host_hard_hash` (Spec #4659 / #4666).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HostIdentityHard {
    pub(crate) arch: String,
    pub(crate) os: String,
    pub(crate) kernel: String,
    pub(crate) cpu_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_stepping: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_microcode: Option<String>,
    pub(crate) logical_cpus: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) smt_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) numa_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) physical_memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cpu_governor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) turbo_enabled: Option<bool>,
    pub(crate) thp_state: TransparentHugePagesState,
    pub(crate) allocator: String,
    pub(crate) build_profile: String,
    pub(crate) pgo: PgoDisclosure,
    pub(crate) symbol_ordering: OptimizationFlag,
}

impl HostIdentityHard {
    /// Detects the current host's immutable hardware & OS identity for
    /// longitudinal `Performance series` partitioning.
    pub(crate) fn detect() -> Self {
        let logical_cpus =
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok();
        let cpu_stepping = cpuinfo
            .as_deref()
            .and_then(|s| cpuinfo_field(s, "stepping"));
        let cpu_microcode = cpuinfo
            .as_deref()
            .and_then(|s| cpuinfo_field(s, "microcode"));
        let smt_enabled = std::fs::read_to_string("/sys/devices/system/cpu/smt/active")
            .ok()
            .and_then(|s| match s.trim() {
                "1" => Some(true),
                "0" => Some(false),
                _ => None,
            });
        let numa_nodes = std::fs::read_dir("/sys/devices/system/node")
            .ok()
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| {
                        e.file_name()
                            .to_str()
                            .and_then(|n| n.strip_prefix("node"))
                            .is_some_and(|rest| {
                                !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
                            })
                    })
                    .count()
            })
            .and_then(|count| u32::try_from(count).ok())
            .filter(|&n| n > 0);
        let physical_memory_bytes = detect_physical_memory_bytes();
        let cpu_governor =
            std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
        let turbo_enabled = detect_turbo_enabled();
        let thp_state = detect_thp_state();
        Self {
            arch: std::env::consts::ARCH.to_owned(),
            os: std::env::consts::OS.to_owned(),
            kernel: detect_kernel(),
            cpu_model: detect_cpu_model(),
            cpu_stepping,
            cpu_microcode,
            logical_cpus,
            smt_enabled,
            numa_nodes,
            physical_memory_bytes,
            cpu_governor,
            turbo_enabled,
            thp_state,
            allocator: "mimalloc".to_owned(),
            build_profile: "bench".to_owned(),
            pgo: PgoDisclosure::Disabled,
            symbol_ordering: OptimizationFlag::Disabled,
        }
    }

    /// Computes the deterministic SHA-256 (`sha256:<64-hex>`) matching
    /// `goodfetch-bench` and `xtask pgo matrix` byte-for-byte.
    pub(crate) fn host_hard_hash(&self) -> String {
        let mut feed = HardHashFeed::new(HOST_HARD_HASH_DOMAIN);
        feed.str("arch", &self.arch);
        feed.str("os", &self.os);
        feed.str("kernel", &self.kernel);
        feed.str("cpu_model", &self.cpu_model);
        feed.opt_str("cpu_stepping", self.cpu_stepping.as_deref());
        feed.opt_str("cpu_microcode", self.cpu_microcode.as_deref());
        feed.u64(
            "logical_cpus",
            u64::try_from(self.logical_cpus).unwrap_or(u64::MAX),
        );
        feed.opt_bool("smt_enabled", self.smt_enabled);
        feed.opt_u64("numa_nodes", self.numa_nodes.map(u64::from));
        feed.opt_u64("physical_memory_bytes", self.physical_memory_bytes);
        feed.opt_str("cpu_governor", self.cpu_governor.as_deref());
        feed.opt_bool("turbo_enabled", self.turbo_enabled);
        feed.str("thp_state", self.thp_state.label());
        feed.str("allocator", &self.allocator);
        feed.str("build_profile", &self.build_profile);
        match &self.pgo {
            PgoDisclosure::Disabled => {
                feed.str("pgo", "disabled");
                feed.opt_str("pgo_training", None);
            }
            PgoDisclosure::Enabled { training_workloads } => {
                feed.str("pgo", "enabled");
                feed.opt_str("pgo_training", Some(training_workloads));
            }
        }
        feed.str("symbol_ordering", self.symbol_ordering.label());
        feed.finish()
    }
}

struct HardHashFeed(Sha256);

impl HardHashFeed {
    fn new(domain: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(domain);
        Self(hasher)
    }

    fn str(&mut self, field: &str, value: &str) {
        self.0.update(field.as_bytes());
        self.0.update(b"=");
        self.0
            .update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_le_bytes());
        self.0.update(value.as_bytes());
        self.0.update(b"\0");
    }

    fn opt_str(&mut self, field: &str, value: Option<&str>) {
        self.0.update(field.as_bytes());
        if let Some(v) = value {
            self.0.update(b"=1:");
            self.0
                .update(u64::try_from(v.len()).unwrap_or(u64::MAX).to_le_bytes());
            self.0.update(v.as_bytes());
        } else {
            self.0.update(b"=0");
        }
        self.0.update(b"\0");
    }

    fn u64(&mut self, field: &str, value: u64) {
        self.0.update(field.as_bytes());
        self.0.update(b"=");
        self.0.update(value.to_le_bytes());
        self.0.update(b"\0");
    }

    fn opt_u64(&mut self, field: &str, value: Option<u64>) {
        self.0.update(field.as_bytes());
        if let Some(v) = value {
            self.0.update(b"=1:");
            self.0.update(v.to_le_bytes());
        } else {
            self.0.update(b"=0");
        }
        self.0.update(b"\0");
    }

    fn opt_bool(&mut self, field: &str, value: Option<bool>) {
        self.0.update(field.as_bytes());
        match value {
            Some(true) => self.0.update(b"=1:1"),
            Some(false) => self.0.update(b"=1:0"),
            None => self.0.update(b"=0"),
        }
        self.0.update(b"\0");
    }

    fn finish(self) -> String {
        let digest = self.0.finalize();
        let mut out = String::with_capacity("sha256:".len() + digest.len() * 2);
        out.push_str("sha256:");
        for byte in digest {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }
}

fn cpuinfo_field(cpuinfo: &str, key: &str) -> Option<String> {
    cpuinfo.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key)
            .then(|| v.trim().to_owned())
            .filter(|s| !s.is_empty())
    })
}

fn detect_physical_memory_bytes() -> Option<u64> {
    if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
        for line in meminfo.lines() {
            if let Some(rest) = line.strip_prefix("MemTotal:") {
                let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return kib.checked_mul(1024);
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(raw) = command_stdout("sysctl", &["-n", "hw.memsize"]) {
        return raw.parse::<u64>().ok();
    }
    None
}

fn detect_turbo_enabled() -> Option<bool> {
    if let Ok(raw) = std::fs::read_to_string("/sys/devices/system/cpu/cpufreq/boost") {
        return match raw.trim() {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        };
    }
    if let Ok(raw) = std::fs::read_to_string("/sys/devices/system/cpu/intel_pstate/no_turbo") {
        return match raw.trim() {
            "0" => Some(true),
            "1" => Some(false),
            _ => None,
        };
    }
    None
}

fn detect_thp_state() -> TransparentHugePagesState {
    if !cfg!(target_os = "linux") {
        return TransparentHugePagesState::Unsupported;
    }
    let Ok(raw) = std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled") else {
        return TransparentHugePagesState::Unknown;
    };
    if raw.contains("[always]") {
        TransparentHugePagesState::Always
    } else if raw.contains("[madvise]") {
        TransparentHugePagesState::Madvise
    } else if raw.contains("[never]") {
        TransparentHugePagesState::Never
    } else {
        TransparentHugePagesState::Unknown
    }
}

/// Projected view of one `(commit, tree_position, fingerprint)` entry returned
/// on a full side cache hit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct CacheEntry {
    pub(crate) commit: String,
    pub(crate) tree_position: TreePosition,
    pub(crate) fingerprint: HostFingerprint,
    /// Per-target raw gungraun JSONL lines for targets present at `commit`.
    pub(crate) gungraun_by_target: BTreeMap<String, String>,
    /// Targets checked against `commit` that do not exist in the tree.
    pub(crate) absent_targets: BTreeSet<String>,
    /// Optional raw size-limit JSON report for the cached build.
    pub(crate) size_json: Option<String>,
    /// Optional raw protocol wire-byte JSON report for the cached build.
    pub(crate) protocol_json: Option<String>,
}

impl CacheEntry {
    /// Subset of `targets` known to exist at `commit` in this cache entry.
    pub(crate) fn present_targets(&self, targets: &[String]) -> Vec<String> {
        targets
            .iter()
            .filter(|target| self.gungraun_by_target.contains_key(*target))
            .cloned()
            .collect()
    }
}

/// One commit-keyed per-target measurement record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitTargetRecord {
    commit: String,
    target: String,
    tree_position: TreePosition,
    fingerprint: HostFingerprint,
    gungraun_jsonl: String,
    #[serde(default)]
    last_used_seq: u64,
}

/// Per-`(commit, tree_position, fingerprint)` side metadata (`absent_targets`,
/// `size_json`, `protocol_json`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommitSideRecord {
    commit: String,
    tree_position: TreePosition,
    fingerprint: HostFingerprint,
    #[serde(default)]
    absent_targets: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol_json: Option<String>,
    #[serde(default)]
    last_used_seq: u64,
}

/// One head executable SHA-256 cache record keyed by
/// `(target, exe_sha256, fingerprint)`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeadExecutableRecord {
    target: String,
    exe_sha256: String,
    fingerprint: HostFingerprint,
    gungraun_jsonl: String,
    #[serde(default)]
    last_used_seq: u64,
}

/// Bounded host-local multi-entry perf results cache store.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheStore {
    schema_version: u32,
    #[serde(default)]
    next_seq: u64,
    #[serde(default)]
    commit_targets: Vec<CommitTargetRecord>,
    #[serde(default)]
    commit_sides: Vec<CommitSideRecord>,
    #[serde(default)]
    head_executables: Vec<HeadExecutableRecord>,
}

impl CacheStore {
    fn empty() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            next_seq: 0,
            commit_targets: Vec::new(),
            commit_sides: Vec::new(),
            head_executables: Vec::new(),
        }
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    /// Removes any legacy `head_executables` entries for targets excluded by
    /// [`allows_head_executable_cache`], returning how many entries were purged.
    fn purge_excluded_head_executables(&mut self) -> usize {
        let before = self.head_executables.len();
        self.head_executables
            .retain(|record| allows_head_executable_cache(&record.target));
        before.saturating_sub(self.head_executables.len())
    }

    fn enforce_bounds(
        &mut self,
        max_commit_targets: usize,
        max_sides: usize,
        max_head_exes: usize,
    ) {
        if self.commit_targets.len() > max_commit_targets {
            self.commit_targets
                .sort_by_key(|record| std::cmp::Reverse(record.last_used_seq));
            self.commit_targets.truncate(max_commit_targets);
        }
        if self.commit_sides.len() > max_sides {
            self.commit_sides
                .sort_by_key(|record| std::cmp::Reverse(record.last_used_seq));
            self.commit_sides.truncate(max_sides);
        }
        if self.head_executables.len() > max_head_exes {
            self.head_executables
                .sort_by_key(|record| std::cmp::Reverse(record.last_used_seq));
            self.head_executables.truncate(max_head_exes);
        }
    }
}

/// Why a cache lookup missed or invalidated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Lookup {
    Hit(Box<CacheEntry>),
    Miss(&'static str),
}

/// Cache keys hit during a run whose `last_used_seq` should be bumped in one
/// atomic write so LRU eviction never drops actively reused entries.
#[derive(Clone, Debug, Default)]
pub(crate) struct CacheHits {
    pub(crate) commit_targets: Vec<(String, String, TreePosition)>,
    pub(crate) commit_sides: Vec<(String, TreePosition)>,
    pub(crate) head_executables: Vec<(String, String)>,
}

impl CacheHits {
    pub(crate) fn is_empty(&self) -> bool {
        self.commit_targets.is_empty()
            && self.commit_sides.is_empty()
            && self.head_executables.is_empty()
    }
}

enum StoreLoad {
    Loaded(CacheStore),
    Missing,
    SchemaMismatch { found: u64 },
    Corrupt,
    IoError(std::io::Error),
}

/// Companion advisory lock filename for `perf-reference-cache.json` RMW
/// serialization (`#4491` / `D1`).
fn cache_lock_path(cache_path: &Path) -> PathBuf {
    let mut lock_os = cache_path.as_os_str().to_os_string();
    lock_os.push(".lock");
    PathBuf::from(lock_os)
}

/// Runs `op` while holding an exclusive advisory `flock` on
/// `<cache_path>.lock` (`#4491` / `D1`).
fn with_cache_lock<T>(cache_path: &Path, op: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(parent) = cache_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating perf cache folder `{}`", parent.display()))?;
    }
    let lock_path = cache_lock_path(cache_path);
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("opening perf cache lock `{}`", lock_path.display()))?;
    lock_file
        .lock()
        .with_context(|| format!("acquiring perf cache lock `{}`", lock_path.display()))?;
    let outcome = op();
    let _ = lock_file.unlock();
    outcome
}

fn quarantine_bad_store(path: &Path, suffix: &str, detail: &str) -> Result<PathBuf> {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let pid = std::process::id();
    let mut dest_os = path.as_os_str().to_os_string();
    dest_os.push(format!(".{suffix}-{unix}-{pid}"));
    let mut dest = PathBuf::from(dest_os);
    while dest.exists() {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut alt_os = path.as_os_str().to_os_string();
        alt_os.push(format!(".{suffix}-{unix}-{pid}-{seq}"));
        dest = PathBuf::from(alt_os);
    }
    std::fs::rename(path, &dest).with_context(|| {
        format!(
            "quarantining {detail} perf cache `{}` to `{}`",
            path.display(),
            dest.display()
        )
    })?;
    crate::output::error(&format!(
        "perf cache: quarantined {detail} store `{}` to `{}` before writing fresh v{SCHEMA_VERSION} store",
        path.display(),
        dest.display()
    ));
    Ok(dest)
}

fn load_store_for_write(path: &Path) -> Result<CacheStore> {
    match load_store(path) {
        StoreLoad::Loaded(store) => Ok(store),
        StoreLoad::Missing => Ok(CacheStore::empty()),
        StoreLoad::SchemaMismatch { found } => {
            quarantine_bad_store(
                path,
                &format!("schema-v{found}"),
                &format!("schema v{found} (expected v{SCHEMA_VERSION})"),
            )?;
            Ok(CacheStore::empty())
        }
        StoreLoad::Corrupt => {
            quarantine_bad_store(path, "corrupt", "corrupt JSON")?;
            Ok(CacheStore::empty())
        }
        StoreLoad::IoError(err) => Err(anyhow::Error::new(err).context(format!(
            "reading perf cache `{}` before write",
            path.display()
        ))),
    }
}

/// Default strictly host-local path inside Cargo's `target_directory`.
pub(crate) fn default_path(target_directory: &Path) -> PathBuf {
    target_directory.join(DEFAULT_CACHE_FILE)
}

/// Computes the lowercase 64-hex-char SHA-256 digest of the file at `path`.
pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("opening {} to hash", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 8 * 1024];
    loop {
        let read = file
            .read(&mut buf)
            .with_context(|| format!("reading {} to hash", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Minimal probe used only when full [`CacheStore`] deserialization fails, so
/// an older or future schema with unknown/incompatible fields is distinguished
/// from corrupt JSON without double-parsing valid cache files (`R-9d`).
#[derive(Deserialize)]
struct SchemaVersionProbe {
    schema_version: Option<u64>,
}

fn load_store(path: &Path) -> StoreLoad {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return StoreLoad::Missing,
        Err(err) => return StoreLoad::IoError(err),
    };
    match serde_json::from_slice::<CacheStore>(&bytes) {
        Ok(store) if store.schema_version == SCHEMA_VERSION => StoreLoad::Loaded(store),
        Ok(store) => StoreLoad::SchemaMismatch {
            found: u64::from(store.schema_version),
        },
        Err(_) => match serde_json::from_slice::<SchemaVersionProbe>(&bytes) {
            Ok(SchemaVersionProbe {
                schema_version: Some(version),
            }) if version != u64::from(SCHEMA_VERSION) => {
                StoreLoad::SchemaMismatch { found: version }
            }
            _ => StoreLoad::Corrupt,
        },
    }
}

/// Convenience wrapper looking up a pinned drift reference entry
/// (`TreePosition::Reference`).
pub(crate) fn lookup(
    path: &Path,
    commit: &str,
    targets: &[String],
    fingerprint: &HostFingerprint,
) -> Lookup {
    lookup_commit_side(path, commit, TreePosition::Reference, targets, fingerprint)
}

/// Loads `path` and returns [`Lookup::Hit`] only when schema version,
/// `commit`, `tree_position`, every [`HostFingerprint`] field match, and every
/// target in `targets` is either cached or recorded absent.
pub(crate) fn lookup_commit_side(
    path: &Path,
    commit: &str,
    tree_position: TreePosition,
    targets: &[String],
    fingerprint: &HostFingerprint,
) -> Lookup {
    let store = match load_store(path) {
        StoreLoad::Loaded(store) => store,
        StoreLoad::Missing => return Lookup::Miss("no host-local cache file"),
        StoreLoad::SchemaMismatch { .. } => return Lookup::Miss("cache schema version mismatch"),
        StoreLoad::Corrupt => return Lookup::Miss("cache file invalid JSON"),
        StoreLoad::IoError(_) => return Lookup::Miss("cache file unreadable"),
    };
    let mut gungraun_by_target = BTreeMap::new();
    for record in &store.commit_targets {
        if record.commit == commit
            && record.tree_position == tree_position
            && record.fingerprint == *fingerprint
        {
            gungraun_by_target.insert(record.target.clone(), record.gungraun_jsonl.clone());
        }
    }
    let side = store.commit_sides.iter().find(|record| {
        record.commit == commit
            && record.tree_position == tree_position
            && record.fingerprint == *fingerprint
    });
    let absent_targets = side
        .map(|record| record.absent_targets.clone())
        .unwrap_or_default();
    let has_exact_records = !gungraun_by_target.is_empty() || side.is_some();
    let all_covered = if targets.is_empty() {
        side.is_some()
    } else {
        targets.iter().all(|target| {
            gungraun_by_target.contains_key(target) || absent_targets.contains(target)
        })
    };
    if all_covered {
        return Lookup::Hit(Box::new(CacheEntry {
            commit: commit.to_owned(),
            tree_position,
            fingerprint: fingerprint.clone(),
            gungraun_by_target,
            absent_targets,
            size_json: side.and_then(|record| record.size_json.clone()),
            protocol_json: side.and_then(|record| record.protocol_json.clone()),
        }));
    }
    if has_exact_records {
        return Lookup::Miss("requested targets not all present in cache");
    }
    let has_same_commit_other_fp = store
        .commit_targets
        .iter()
        .any(|r| r.commit == commit && r.tree_position == tree_position)
        || store
            .commit_sides
            .iter()
            .any(|r| r.commit == commit && r.tree_position == tree_position);
    if has_same_commit_other_fp {
        return Lookup::Miss("host fingerprint mismatch");
    }
    let has_same_fp_other_commit = store
        .commit_targets
        .iter()
        .any(|r| r.tree_position == tree_position && r.fingerprint == *fingerprint)
        || store
            .commit_sides
            .iter()
            .any(|r| r.tree_position == tree_position && r.fingerprint == *fingerprint);
    if has_same_fp_other_commit {
        return Lookup::Miss(match tree_position {
            TreePosition::Reference => "pinned reference commit changed",
            TreePosition::Base => "base commit changed",
            TreePosition::Head => "head commit changed",
        });
    }
    let has_position_other_fp = store
        .commit_targets
        .iter()
        .any(|r| r.tree_position == tree_position)
        || store
            .commit_sides
            .iter()
            .any(|r| r.tree_position == tree_position);
    if has_position_other_fp {
        return Lookup::Miss("host fingerprint mismatch");
    }
    Lookup::Miss("no matching cache entry")
}

/// Looks up one commit-keyed target entry `(commit, target, tree_position,
/// fingerprint)`.
pub(crate) fn lookup_commit_target(
    path: &Path,
    commit: &str,
    target: &str,
    tree_position: TreePosition,
    fingerprint: &HostFingerprint,
) -> Option<String> {
    let StoreLoad::Loaded(store) = load_store(path) else {
        return None;
    };
    store
        .commit_targets
        .into_iter()
        .find(|record| {
            record.commit == commit
                && record.target == target
                && record.tree_position == tree_position
                && record.fingerprint == *fingerprint
        })
        .map(|record| record.gungraun_jsonl)
}

/// Looks up one head executable SHA-256 cache entry `(target, exe_sha256,
/// fingerprint)`. Returns `None` for targets excluded by
/// [`allows_head_executable_cache`] even if a legacy cache file still contains
/// an entry for them.
pub(crate) fn lookup_head_executable(
    path: &Path,
    target: &str,
    exe_sha256: &str,
    fingerprint: &HostFingerprint,
) -> Option<String> {
    if !allows_head_executable_cache(target) {
        return None;
    }
    let StoreLoad::Loaded(store) = load_store(path) else {
        return None;
    };
    store
        .head_executables
        .into_iter()
        .find(|record| {
            record.target == target
                && record.exe_sha256 == exe_sha256
                && record.fingerprint == *fingerprint
        })
        .map(|record| record.gungraun_jsonl)
}

/// Purges any legacy `head_executables` entries for targets excluded by
/// [`allows_head_executable_cache`] from the cache store at `path`, rewriting
/// the file atomically only when at least one legacy entry was removed.
pub(crate) fn purge_excluded_head_executables(path: &Path) -> Result<usize> {
    with_cache_lock(path, || {
        let StoreLoad::Loaded(mut store) = load_store(path) else {
            return Ok(0);
        };
        let purged = store.purge_excluded_head_executables();
        if purged > 0 {
            save_store(path, &store)?;
        }
        Ok(purged)
    })
}

/// Convenience wrapper merging and saving a pinned drift reference entry
/// (`TreePosition::Reference`).
#[cfg(test)]
pub(crate) fn merge_and_save(
    path: &Path,
    commit: &str,
    fingerprint: &HostFingerprint,
    measured_by_target: BTreeMap<String, String>,
    absent_targets: BTreeSet<String>,
    size_json: Option<String>,
    protocol_json: Option<String>,
) -> Result<()> {
    merge_and_save_commit_side(
        path,
        commit,
        TreePosition::Reference,
        fingerprint,
        measured_by_target,
        absent_targets,
        size_json,
        protocol_json,
    )
}

/// Merges `measured_by_target` and `absent_targets` additively into the
/// bounded multi-entry store at `path` under `(commit, tree_position,
/// fingerprint)`, preserving unrelated entries across commits, tree positions,
/// and fingerprints, then writes atomically.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit key components plus side payload fields avoid hidden global state"
)]
pub(crate) fn merge_and_save_commit_side(
    path: &Path,
    commit: &str,
    tree_position: TreePosition,
    fingerprint: &HostFingerprint,
    measured_by_target: BTreeMap<String, String>,
    absent_targets: BTreeSet<String>,
    size_json: Option<String>,
    protocol_json: Option<String>,
) -> Result<()> {
    merge_and_save_commit_side_bounded(
        path,
        commit,
        tree_position,
        fingerprint,
        measured_by_target,
        absent_targets,
        size_json,
        protocol_json,
        MAX_COMMIT_TARGET_ENTRIES,
        MAX_COMMIT_SIDE_RECORDS,
        MAX_HEAD_EXE_ENTRIES,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper parameterized with bounds for deterministic eviction tests"
)]
fn merge_and_save_commit_side_bounded(
    path: &Path,
    commit: &str,
    tree_position: TreePosition,
    fingerprint: &HostFingerprint,
    measured_by_target: BTreeMap<String, String>,
    absent_targets: BTreeSet<String>,
    size_json: Option<String>,
    protocol_json: Option<String>,
    max_commit_targets: usize,
    max_sides: usize,
    max_head_exes: usize,
) -> Result<()> {
    with_cache_lock(path, || {
        let mut store = load_store_for_write(path)?;
        let seq = store.bump_seq();
        let measured_keys: BTreeSet<String> = measured_by_target.keys().cloned().collect();
        for (target, gungraun_jsonl) in measured_by_target {
            if let Some(existing) = store.commit_targets.iter_mut().find(|record| {
                record.commit == commit
                    && record.target == target
                    && record.tree_position == tree_position
                    && record.fingerprint == *fingerprint
            }) {
                existing.gungraun_jsonl = gungraun_jsonl;
                existing.last_used_seq = seq;
            } else {
                store.commit_targets.push(CommitTargetRecord {
                    commit: commit.to_owned(),
                    target,
                    tree_position,
                    fingerprint: fingerprint.clone(),
                    gungraun_jsonl,
                    last_used_seq: seq,
                });
            }
        }
        let present_targets: BTreeSet<String> = store
            .commit_targets
            .iter()
            .filter(|r| {
                r.commit == commit
                    && r.tree_position == tree_position
                    && r.fingerprint == *fingerprint
            })
            .map(|r| r.target.clone())
            .collect();
        if let Some(side) = store.commit_sides.iter_mut().find(|record| {
            record.commit == commit
                && record.tree_position == tree_position
                && record.fingerprint == *fingerprint
        }) {
            for target in &measured_keys {
                side.absent_targets.remove(target);
            }
            for target in absent_targets {
                if !present_targets.contains(&target) {
                    side.absent_targets.insert(target);
                }
            }
            if size_json.is_some() {
                side.size_json = size_json;
            }
            if protocol_json.is_some() {
                side.protocol_json = protocol_json;
            }
            side.last_used_seq = seq;
        } else {
            let filtered_absent: BTreeSet<String> = absent_targets
                .into_iter()
                .filter(|target| !present_targets.contains(target))
                .collect();
            store.commit_sides.push(CommitSideRecord {
                commit: commit.to_owned(),
                tree_position,
                fingerprint: fingerprint.clone(),
                absent_targets: filtered_absent,
                size_json,
                protocol_json,
                last_used_seq: seq,
            });
        }
        store.purge_excluded_head_executables();
        store.enforce_bounds(max_commit_targets, max_sides, max_head_exes);
        save_store(path, &store)
    })
}

/// Saves head executable SHA-256 entries `(target, exe_sha256, gungraun_jsonl)`
/// into the bounded multi-entry store at `path`, skipping targets excluded by
/// [`allows_head_executable_cache`] and purging any legacy entries for them.
pub(crate) fn save_head_executables(
    path: &Path,
    fingerprint: &HostFingerprint,
    entries: &[(String, String, String)],
) -> Result<()> {
    save_head_executables_bounded(
        path,
        fingerprint,
        entries,
        MAX_COMMIT_TARGET_ENTRIES,
        MAX_COMMIT_SIDE_RECORDS,
        MAX_HEAD_EXE_ENTRIES,
    )
}

fn save_head_executables_bounded(
    path: &Path,
    fingerprint: &HostFingerprint,
    entries: &[(String, String, String)],
    max_commit_targets: usize,
    max_sides: usize,
    max_head_exes: usize,
) -> Result<()> {
    let cacheable: Vec<&(String, String, String)> = entries
        .iter()
        .filter(|(target, _, _)| allows_head_executable_cache(target))
        .collect();
    with_cache_lock(path, || {
        let mut store = match load_store(path) {
            StoreLoad::Loaded(store) => store,
            StoreLoad::IoError(err) => {
                return Err(anyhow::Error::new(err).context(format!(
                    "reading perf cache `{}` before write",
                    path.display()
                )));
            }
            _ if cacheable.is_empty() => return Ok(()),
            StoreLoad::Missing => CacheStore::empty(),
            StoreLoad::SchemaMismatch { found } => {
                quarantine_bad_store(
                    path,
                    &format!("schema-v{found}"),
                    &format!("schema v{found} (expected v{SCHEMA_VERSION})"),
                )?;
                CacheStore::empty()
            }
            StoreLoad::Corrupt => {
                quarantine_bad_store(path, "corrupt", "corrupt JSON")?;
                CacheStore::empty()
            }
        };
        let purged = store.purge_excluded_head_executables();
        if cacheable.is_empty() {
            if purged > 0 {
                save_store(path, &store)?;
            }
            return Ok(());
        }
        let seq = store.bump_seq();
        for (target, exe_sha256, gungraun_jsonl) in cacheable {
            if let Some(existing) = store.head_executables.iter_mut().find(|record| {
                record.target == *target
                    && record.exe_sha256 == *exe_sha256
                    && record.fingerprint == *fingerprint
            }) {
                existing.gungraun_jsonl.clone_from(gungraun_jsonl);
                existing.last_used_seq = seq;
            } else {
                store.head_executables.push(HeadExecutableRecord {
                    target: target.clone(),
                    exe_sha256: exe_sha256.clone(),
                    fingerprint: fingerprint.clone(),
                    gungraun_jsonl: gungraun_jsonl.clone(),
                    last_used_seq: seq,
                });
            }
        }
        store.enforce_bounds(max_commit_targets, max_sides, max_head_exes);
        save_store(path, &store)
    })
}

/// Bumps `last_used_seq` for every matching hit key in `hits` under
/// `fingerprint` in one atomic save, keeping actively reused entries ahead of
/// LRU eviction.
pub(crate) fn touch_used(
    path: &Path,
    fingerprint: &HostFingerprint,
    hits: &CacheHits,
) -> Result<()> {
    if hits.is_empty() {
        return Ok(());
    }
    with_cache_lock(path, || {
        let StoreLoad::Loaded(mut store) = load_store(path) else {
            return Ok(());
        };
        let seq = store.bump_seq();
        let mut touched = false;
        for record in &mut store.commit_targets {
            if record.fingerprint == *fingerprint
                && hits.commit_targets.iter().any(|(commit, target, pos)| {
                    record.commit == *commit
                        && record.target == *target
                        && record.tree_position == *pos
                })
            {
                record.last_used_seq = seq;
                touched = true;
            }
        }
        for record in &mut store.commit_sides {
            if record.fingerprint == *fingerprint
                && hits
                    .commit_sides
                    .iter()
                    .any(|(commit, pos)| record.commit == *commit && record.tree_position == *pos)
            {
                record.last_used_seq = seq;
                touched = true;
            }
        }
        for record in &mut store.head_executables {
            if record.fingerprint == *fingerprint
                && hits
                    .head_executables
                    .iter()
                    .any(|(target, sha)| record.target == *target && record.exe_sha256 == *sha)
            {
                record.last_used_seq = seq;
                touched = true;
            }
        }
        if store.purge_excluded_head_executables() > 0 {
            touched = true;
        }
        if touched {
            save_store(path, &store)?;
        }
        Ok(())
    })
}

/// Writes `store` atomically to `path` via an RAII temporary file, `sync_all`,
/// and rename in the same directory (`R-9d`) so concurrent or interrupted runs
/// never observe partial JSON and failed saves never leak `.tmp` files.
fn save_store(path: &Path, store: &CacheStore) -> Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
            parent
        }
        _ => Path::new("."),
    };
    let bytes = serde_json::to_vec_pretty(store).context("serializing perf cache store")?;
    let mut temp = tempfile::Builder::new()
        .prefix(".perf-reference-cache.")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| format!("creating temp file in {}", parent.display()))?;
    temp.write_all(&bytes)
        .with_context(|| format!("writing {}", temp.path().display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("syncing {}", temp.path().display()))?;
    temp.persist(path).map_err(|err| {
        let temp_path = err.file.path().to_path_buf();
        anyhow::Error::new(err.error).context(format!(
            "moving {} to {}",
            temp_path.display(),
            path.display()
        ))
    })?;
    Ok(())
}

fn detect_cpu_model() -> String {
    #[cfg(target_os = "linux")]
    if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo")
        && let Some(model) = cpuinfo.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        })
        && !model.is_empty()
    {
        return model;
    }
    #[cfg(target_os = "macos")]
    if let Some(brand) = command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"]) {
        return brand;
    }
    std::env::consts::ARCH.to_owned()
}

fn detect_kernel() -> String {
    #[cfg(unix)]
    if let Some(kernel) = command_stdout("uname", &["-sr"]) {
        return kernel;
    }
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn detect_rustc_version() -> String {
    command_stdout("rustc", &["--version"]).unwrap_or_else(|| "unknown".to_owned())
}

fn detect_valgrind_version() -> String {
    command_stdout("valgrind", &["--version"]).unwrap_or_else(|| "unknown".to_owned())
}

fn detect_gungraun_runner_version() -> String {
    command_stdout("gungraun-runner", &["--version"]).unwrap_or_else(|| "unknown".to_owned())
}

fn detect_glibc_version() -> String {
    command_stdout("ldd", &["--version"])
        .and_then(|text| text.lines().next().map(str::trim).map(str::to_owned))
        .filter(|line| !line.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

fn detect_rustflags() -> String {
    detect_rustflags_from_vars(std::env::vars())
}

fn is_cargo_target_rustflags(key: &str) -> bool {
    key.strip_prefix("CARGO_TARGET_")
        .and_then(|rest| rest.strip_suffix("_RUSTFLAGS"))
        .is_some_and(|triple| !triple.is_empty())
}

fn detect_rustflags_from_vars<I>(vars: I) -> String
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut rustflags = String::new();
    let mut encoded = String::new();
    let mut target_rustflags = BTreeMap::new();
    for (key, value) in vars {
        if value.is_empty() {
            continue;
        }
        if key == "RUSTFLAGS" {
            rustflags = value;
        } else if key == "CARGO_ENCODED_RUSTFLAGS" {
            encoded = value;
        } else if is_cargo_target_rustflags(&key) {
            target_rustflags.insert(key, value);
        }
    }
    let mut parts = Vec::with_capacity(target_rustflags.len() + 2);
    if !rustflags.is_empty() {
        parts.push(rustflags);
    }
    if !encoded.is_empty() {
        parts.push(format!("encoded:{encoded}"));
    }
    for (key, value) in target_rustflags {
        parts.push(format!("{key}={value}"));
    }
    parts.join("|")
}

fn detect_cargo_profile_bench() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| key.starts_with("CARGO_PROFILE_BENCH_"))
        .collect()
}

/// Computes the same 16-hex-char SHA-256 tag of `ci/image/Containerfile` that
/// `ci/vm/common.sh` uses for `CI_IMAGE`, natively across all OSes.
pub(crate) fn detect_ci_image_digest(root: &Path) -> String {
    let containerfile = root.join("ci/image/Containerfile");
    let Ok(bytes) = std::fs::read(&containerfile) else {
        return "none".to_owned();
    };
    let digest = Sha256::digest(&bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(hex, "{byte:02x}");
    }
    format!("goodfetch-ci:{hex}")
}

fn command_stdout(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fingerprint() -> HostFingerprint {
        HostFingerprint {
            cpu_model: "AMD EPYC 7763".to_owned(),
            kernel: "Linux 6.8.0".to_owned(),
            rustc_version: "rustc 1.99.0".to_owned(),
            ci_image_digest: "goodfetch-ci:0123456789abcdef".to_owned(),
            valgrind_version: "valgrind-3.26.0".to_owned(),
            gungraun_runner_version: "gungraun-runner 0.20.0".to_owned(),
            glibc_version: "ldd (Ubuntu GLIBC 2.43) 2.43".to_owned(),
            tmpdir: "/tmp".to_owned(),
            rustflags: String::new(),
            cargo_profile_bench: BTreeMap::new(),
            callgrind_names: String::new(),
        }
    }

    #[test]
    fn legacy_four_field_host_fingerprint_json_deserializes_with_defaults() {
        let raw = r#"{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:aaaa1111bbbb2222"}"#;
        let parsed: HostFingerprint =
            serde_json::from_str(raw).expect("4-field legacy fingerprint must deserialize");
        assert_eq!(parsed.cpu_model, "AMD EPYC 7763");
        assert_eq!(parsed.valgrind_version, "");
        assert_eq!(parsed.gungraun_runner_version, "");
        assert_eq!(parsed.glibc_version, "");
        assert_eq!(parsed.tmpdir, "");
        assert_eq!(parsed.rustflags, "");
        assert!(parsed.cargo_profile_bench.is_empty());
        assert_eq!(parsed.callgrind_names, "");
    }

    #[rstest::rstest]
    #[case::cpu_model(|fp: &mut HostFingerprint| fp.cpu_model = "Intel Xeon".to_owned())]
    #[case::kernel(|fp: &mut HostFingerprint| fp.kernel = "Linux 6.12.0".to_owned())]
    #[case::rustc_version(|fp: &mut HostFingerprint| fp.rustc_version = "rustc 2.0.0".to_owned())]
    #[case::ci_image_digest(|fp: &mut HostFingerprint| fp.ci_image_digest = "goodfetch-ci:fedcba9876543210".to_owned())]
    #[case::valgrind_version(|fp: &mut HostFingerprint| fp.valgrind_version = "valgrind-3.27.0".to_owned())]
    #[case::gungraun_runner_version(|fp: &mut HostFingerprint| fp.gungraun_runner_version = "gungraun-runner 0.21.0".to_owned())]
    #[case::glibc_version(|fp: &mut HostFingerprint| fp.glibc_version = "ldd (Ubuntu GLIBC 2.44) 2.44".to_owned())]
    #[case::tmpdir(|fp: &mut HostFingerprint| fp.tmpdir = "/var/tmp/custom".to_owned())]
    #[case::rustflags(|fp: &mut HostFingerprint| fp.rustflags = "-C target-cpu=native".to_owned())]
    #[case::cargo_profile_bench(|fp: &mut HostFingerprint| {
        fp.cargo_profile_bench
            .insert("CARGO_PROFILE_BENCH_LTO".to_owned(), "fat".to_owned());
    })]
    #[case::callgrind_names(|fp: &mut HostFingerprint| fp.callgrind_names = "1".to_owned())]
    fn cache_invalidates_on_changed_fingerprint_field(#[case] mutate: fn(&mut HostFingerprint)) {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let fp = sample_fingerprint();
        merge_and_save(
            &cache_path,
            "abc123",
            &fp,
            BTreeMap::from([(
                "goodfetch-engine/instructions".to_owned(),
                "{\"id\":\"bench\"}\n".to_owned(),
            )]),
            BTreeSet::new(),
            None,
            None,
        )
        .unwrap();

        let mut changed = fp;
        mutate(&mut changed);
        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &["goodfetch-engine/instructions".to_owned()],
                &changed,
            ),
            Lookup::Miss("host fingerprint mismatch"),
            "must invalidate on changed fingerprint {changed:?}"
        );
    }

    #[test]
    fn cache_hits_on_exact_match_and_invalidates_on_any_fingerprint_field() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let fp = sample_fingerprint();
        merge_and_save(
            &cache_path,
            "abc123",
            &fp,
            BTreeMap::from([(
                "goodfetch-engine/instructions".to_owned(),
                "{\"id\":\"bench\"}\n".to_owned(),
            )]),
            BTreeSet::from(["goodfetch-new/bench".to_owned()]),
            None,
            None,
        )
        .unwrap();

        let hit = lookup(
            &cache_path,
            "abc123",
            &[
                "goodfetch-engine/instructions".to_owned(),
                "goodfetch-new/bench".to_owned(),
            ],
            &fp,
        );
        assert!(matches!(hit, Lookup::Hit(_)), "{hit:?}");

        merge_and_save(
            &cache_path,
            "abc123",
            &fp,
            BTreeMap::from([(
                "goodfetch-frontier/heap".to_owned(),
                "{\"id\":\"heap\"}\n".to_owned(),
            )]),
            BTreeSet::new(),
            None,
            None,
        )
        .unwrap();
        assert!(matches!(
            lookup(
                &cache_path,
                "abc123",
                &[
                    "goodfetch-engine/instructions".to_owned(),
                    "goodfetch-frontier/heap".to_owned(),
                ],
                &fp,
            ),
            Lookup::Hit(_)
        ));

        assert_eq!(
            lookup(
                &cache_path,
                "def456",
                &["goodfetch-engine/instructions".to_owned()],
                &fp,
            ),
            Lookup::Miss("pinned reference commit changed")
        );
        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &["goodfetch-engine/unmeasured".to_owned()],
                &fp,
            ),
            Lookup::Miss("requested targets not all present in cache")
        );
    }

    #[test]
    fn multi_entry_store_isolates_positions_and_commits() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let fp = sample_fingerprint();

        for (commit, pos, payload) in [
            (
                "commit-a",
                TreePosition::Reference,
                "{\"side\":\"ref-a\"}\n",
            ),
            ("commit-a", TreePosition::Base, "{\"side\":\"base-a\"}\n"),
            ("commit-b", TreePosition::Base, "{\"side\":\"base-b\"}\n"),
        ] {
            merge_and_save_commit_side(
                &cache_path,
                commit,
                pos,
                &fp,
                BTreeMap::from([(
                    "goodfetch-engine/instructions".to_owned(),
                    payload.to_owned(),
                )]),
                BTreeSet::new(),
                None,
                None,
            )
            .unwrap();
        }

        assert_eq!(
            lookup_commit_target(
                &cache_path,
                "commit-a",
                "goodfetch-engine/instructions",
                TreePosition::Reference,
                &fp,
            )
            .as_deref(),
            Some("{\"side\":\"ref-a\"}\n")
        );
        assert_eq!(
            lookup_commit_target(
                &cache_path,
                "commit-a",
                "goodfetch-engine/instructions",
                TreePosition::Base,
                &fp,
            )
            .as_deref(),
            Some("{\"side\":\"base-a\"}\n")
        );
        assert_eq!(
            lookup_commit_target(
                &cache_path,
                "commit-b",
                "goodfetch-engine/instructions",
                TreePosition::Base,
                &fp,
            )
            .as_deref(),
            Some("{\"side\":\"base-b\"}\n")
        );
        assert_eq!(
            lookup_commit_target(
                &cache_path,
                "commit-a",
                "goodfetch-engine/instructions",
                TreePosition::Head,
                &fp,
            ),
            None
        );
    }

    #[test]
    fn multi_entry_store_evicts_oldest_entries_past_bound() {
        let dir = tempfile::tempdir().unwrap();
        let bounded_path = dir.path().join("bounded.json");
        let fp = sample_fingerprint();
        for i in 0..4 {
            merge_and_save_commit_side_bounded(
                &bounded_path,
                &format!("commit-{i}"),
                TreePosition::Base,
                &fp,
                BTreeMap::from([(
                    "goodfetch-engine/instructions".to_owned(),
                    format!("{{\"i\":{i}}}\n"),
                )]),
                BTreeSet::new(),
                None,
                None,
                2,
                2,
                2,
            )
            .unwrap();
        }
        assert_eq!(
            lookup_commit_target(
                &bounded_path,
                "commit-0",
                "goodfetch-engine/instructions",
                TreePosition::Base,
                &fp,
            ),
            None,
            "oldest entry must be evicted"
        );
        assert_eq!(
            lookup_commit_target(
                &bounded_path,
                "commit-3",
                "goodfetch-engine/instructions",
                TreePosition::Base,
                &fp,
            )
            .as_deref(),
            Some("{\"i\":3}\n"),
            "newest entry must remain"
        );
    }

    #[test]
    fn touch_used_preserves_hit_entry_past_eviction_bound() {
        let dir = tempfile::tempdir().unwrap();
        let bounded_path = dir.path().join("bounded-lru.json");
        let fp = sample_fingerprint();
        let target = "goodfetch-engine/instructions";
        let seed = |commit: &str, pos: TreePosition, payload: &str| {
            merge_and_save_commit_side_bounded(
                &bounded_path,
                commit,
                pos,
                &fp,
                BTreeMap::from([(target.to_owned(), payload.to_owned())]),
                BTreeSet::new(),
                None,
                None,
                2,
                2,
                2,
            )
            .unwrap();
        };

        seed(
            "commit-ref",
            TreePosition::Reference,
            "{\"side\":\"ref\"}\n",
        );
        seed("commit-old", TreePosition::Base, "{\"side\":\"old\"}\n");

        // Touch commit-ref as a cache hit before inserting commit-new past the bound of 2.
        touch_used(
            &bounded_path,
            &fp,
            &CacheHits {
                commit_targets: vec![(
                    "commit-ref".to_owned(),
                    target.to_owned(),
                    TreePosition::Reference,
                )],
                commit_sides: vec![("commit-ref".to_owned(), TreePosition::Reference)],
                head_executables: Vec::new(),
            },
        )
        .unwrap();

        seed("commit-new", TreePosition::Base, "{\"side\":\"new\"}\n");

        assert!(
            matches!(
                lookup(&bounded_path, "commit-ref", &[target.to_owned()], &fp),
                Lookup::Hit(_)
            ),
            "touched pinned reference must survive LRU eviction"
        );
        assert_eq!(
            lookup_commit_target(&bounded_path, "commit-old", target, TreePosition::Base, &fp),
            None,
            "untouched older base entry must be evicted instead"
        );
        assert_eq!(
            lookup_commit_target(&bounded_path, "commit-new", target, TreePosition::Base, &fp)
                .as_deref(),
            Some("{\"side\":\"new\"}\n")
        );
    }

    #[test]
    fn head_executable_sha256_cache_hits_and_invalidates_on_hash_or_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let bin_a = dir.path().join("bench-a");
        let bin_b = dir.path().join("bench-b");
        std::fs::write(&bin_a, b"binary-bytes-v1").unwrap();
        std::fs::write(&bin_b, b"binary-bytes-v2").unwrap();
        let hash_a = sha256_file(&bin_a).unwrap();
        let hash_b = sha256_file(&bin_b).unwrap();
        assert_ne!(hash_a, hash_b);

        let fp = sample_fingerprint();
        save_head_executables(
            &cache_path,
            &fp,
            &[(
                "goodfetch-frontier/instructions".to_owned(),
                hash_a.clone(),
                "{\"id\":\"head-v1\"}\n".to_owned(),
            )],
        )
        .unwrap();

        assert_eq!(
            lookup_head_executable(&cache_path, "goodfetch-frontier/instructions", &hash_a, &fp)
                .as_deref(),
            Some("{\"id\":\"head-v1\"}\n")
        );
        assert_eq!(
            lookup_head_executable(&cache_path, "goodfetch-frontier/instructions", &hash_b, &fp),
            None
        );
        let changed_fp = HostFingerprint {
            callgrind_names: "1".to_owned(),
            ..fp
        };
        assert_eq!(
            lookup_head_executable(
                &cache_path,
                "goodfetch-frontier/instructions",
                &hash_a,
                &changed_fp,
            ),
            None
        );
    }

    #[test]
    fn schema_v2_file_upgrades_cleanly_as_schema_version_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let fp = sample_fingerprint();
        std::fs::write(
            &cache_path,
            r#"{"schema_version":2,"commit":"abc123","fingerprint":{"cpu_model":"AMD EPYC 7763","kernel":"Linux 6.8.0","rustc_version":"rustc 1.99.0","ci_image_digest":"goodfetch-ci:0123456789abcdef"},"gungraun_by_target":{}}"#,
        )
        .unwrap();

        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &["goodfetch-engine/instructions".to_owned()],
                &fp,
            ),
            Lookup::Miss("cache schema version mismatch")
        );
    }

    #[test]
    fn schema_v3_file_quarantines_cleanly_and_initializes_v4() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(DEFAULT_CACHE_FILE);
        let fp = sample_fingerprint();
        let v3_payload = serde_json::json!({
            "schema_version": 3,
            "next_seq": 1,
            "commit_targets": [
                {
                    "commit": "5d900125ec3eeaf15cbea22289cee3f3d9e283ef",
                    "target": "goodfetch-collie/startup",
                    "tree_position": "reference",
                    "fingerprint": fp,
                    "gungraun_jsonl": "{\"id\":\"dev-unified\"}\n",
                    "last_used_seq": 1
                }
            ],
            "commit_sides": [],
            "head_executables": []
        });
        let v3_text = serde_json::to_string_pretty(&v3_payload).unwrap();
        std::fs::write(&cache_path, &v3_text).unwrap();

        assert_eq!(
            lookup(
                &cache_path,
                "5d900125ec3eeaf15cbea22289cee3f3d9e283ef",
                &["goodfetch-collie/startup".to_owned()],
                &fp,
            ),
            Lookup::Miss("cache schema version mismatch")
        );
        assert_eq!(
            std::fs::read_to_string(&cache_path).unwrap(),
            v3_text,
            "read-only lookup must leave v3 file untouched"
        );

        merge_and_save_commit_side(
            &cache_path,
            "5d900125ec3eeaf15cbea22289cee3f3d9e283ef",
            TreePosition::Reference,
            &fp,
            BTreeMap::from([(
                "goodfetch-collie/startup".to_owned(),
                "{\"id\":\"isolated\"}\n".to_owned(),
            )]),
            BTreeSet::new(),
            None,
            None,
        )
        .unwrap();

        let quarantined: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("perf-reference-cache.json.schema-v3-"))
            })
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "expected quarantined schema-v3 backup"
        );
        assert_eq!(std::fs::read_to_string(&quarantined[0]).unwrap(), v3_text);

        let StoreLoad::Loaded(store) = load_store(&cache_path) else {
            panic!("expected initialized v4 store after quarantine");
        };
        assert_eq!(store.schema_version, 4);
        assert_eq!(SCHEMA_VERSION, 4);
    }

    fn legacy_startup_cache_store(
        driver_sha: &str,
        engine_sha: &str,
        fp: &HostFingerprint,
    ) -> CacheStore {
        CacheStore {
            schema_version: SCHEMA_VERSION,
            next_seq: 3,
            commit_targets: vec![CommitTargetRecord {
                commit: "1111111111111111111111111111111111111111".to_owned(),
                target: "goodfetch-collie/startup".to_owned(),
                tree_position: TreePosition::Head,
                fingerprint: fp.clone(),
                gungraun_jsonl: "{\"id\":\"clean-commit-startup\"}\n".to_owned(),
                last_used_seq: 1,
            }],
            commit_sides: Vec::new(),
            head_executables: vec![
                HeadExecutableRecord {
                    target: "goodfetch-collie/startup".to_owned(),
                    exe_sha256: driver_sha.to_owned(),
                    fingerprint: fp.clone(),
                    gungraun_jsonl: "{\"id\":\"stale-collie-startup\"}\n".to_owned(),
                    last_used_seq: 2,
                },
                HeadExecutableRecord {
                    target: "goodfetch-foxhound/startup".to_owned(),
                    exe_sha256: driver_sha.to_owned(),
                    fingerprint: fp.clone(),
                    gungraun_jsonl: "{\"id\":\"stale-foxhound-startup\"}\n".to_owned(),
                    last_used_seq: 2,
                },
                HeadExecutableRecord {
                    target: "goodfetch-engine/instructions".to_owned(),
                    exe_sha256: engine_sha.to_owned(),
                    fingerprint: fp.clone(),
                    gungraun_jsonl: "{\"id\":\"valid-engine\"}\n".to_owned(),
                    last_used_seq: 3,
                },
            ],
        }
    }

    /// Proof #1 (`#4474` N-01): startup binary-benchmark drivers invoke external
    /// `CARGO_BIN_EXE_*` binaries and `hello.jsonl` fixtures, so keeping the
    /// bench driver bytes identical while changing the tested binary or fixture
    /// must NEVER produce a `head_executables` cache hit, and legacy cached
    /// startup entries are purged while clean-commit and normal bench entries
    /// stay intact.
    #[test]
    fn startup_benches_excluded_from_head_executable_cache_and_legacy_entries_purged() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join("perf-reference-cache.json");
        let driver = dir.path().join("startup-driver");
        let bin_exe = dir.path().join("goodfetch-collie");
        let hello_fixture = dir.path().join("hello.jsonl");
        let engine_exe = dir.path().join("engine-instructions");
        std::fs::write(&driver, b"unchanged-startup-bench-driver").unwrap();
        std::fs::write(&bin_exe, b"goodfetch-collie-bin-v1").unwrap();
        std::fs::write(&hello_fixture, b"{\"method\":\"hello\"}\n").unwrap();
        std::fs::write(&engine_exe, b"engine-bench-v1").unwrap();

        let driver_sha = sha256_file(&driver).unwrap();
        let engine_sha = sha256_file(&engine_exe).unwrap();
        let fp = sample_fingerprint();

        // Seed a legacy v3 store containing startup head_executables entries
        // alongside a normal head_executables entry and a clean-commit startup entry.
        let legacy = legacy_startup_cache_store(&driver_sha, &engine_sha, &fp);
        save_store(&cache_path, &legacy).unwrap();

        // Mutate CARGO_BIN_EXE_* and hello.jsonl while leaving driver bytes unchanged.
        std::fs::write(&bin_exe, b"goodfetch-collie-bin-v2-regressed").unwrap();
        std::fs::write(&hello_fixture, b"{\"method\":\"hello\",\"v\":2}\n").unwrap();
        assert_eq!(sha256_file(&driver).unwrap(), driver_sha);

        // Lookup MUST MISS for both startup targets even with exact legacy driver hash.
        assert_eq!(
            lookup_head_executable(&cache_path, "goodfetch-collie/startup", &driver_sha, &fp),
            None
        );
        assert_eq!(
            lookup_head_executable(&cache_path, "goodfetch-foxhound/startup", &driver_sha, &fp),
            None
        );
        // Normal bench executable still hits.
        assert_eq!(
            lookup_head_executable(
                &cache_path,
                "goodfetch-engine/instructions",
                &engine_sha,
                &fp
            )
            .as_deref(),
            Some("{\"id\":\"valid-engine\"}\n")
        );

        // Purging removes both legacy startup head_executables entries from disk
        // while keeping the normal bench entry and clean-commit startup entry.
        assert_eq!(purge_excluded_head_executables(&cache_path).unwrap(), 2);
        assert_eq!(purge_excluded_head_executables(&cache_path).unwrap(), 0);

        let StoreLoad::Loaded(reloaded) = load_store(&cache_path) else {
            panic!("expected reloaded store");
        };
        assert_eq!(reloaded.head_executables.len(), 1);
        assert_eq!(
            reloaded.head_executables[0].target,
            "goodfetch-engine/instructions"
        );
        assert_eq!(
            lookup_commit_target(
                &cache_path,
                "1111111111111111111111111111111111111111",
                "goodfetch-collie/startup",
                TreePosition::Head,
                &fp,
            )
            .as_deref(),
            Some("{\"id\":\"clean-commit-startup\"}\n")
        );

        // Attempting to re-save startup entries into head_executables is a no-op.
        save_head_executables(
            &cache_path,
            &fp,
            &[(
                "goodfetch-collie/startup".to_owned(),
                driver_sha,
                "{\"id\":\"must-not-save\"}\n".to_owned(),
            )],
        )
        .unwrap();
        let StoreLoad::Loaded(after_save) = load_store(&cache_path) else {
            panic!("expected store after save");
        };
        assert_eq!(after_save.head_executables.len(), 1);
    }

    #[test]
    fn concurrent_rmw_writers_preserve_all_entries() {
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(DEFAULT_CACHE_FILE);
        let fp = sample_fingerprint();

        std::thread::scope(|scope| {
            for worker in 0..8_u32 {
                let path = cache_path.clone();
                let fp_clone = fp.clone();
                scope.spawn(move || {
                    for iter in 0..4_u32 {
                        let target = format!("goodfetch-engine/w{worker}-i{iter}");
                        let sha = format!("{worker:032x}{iter:032x}");
                        let mut measured = BTreeMap::new();
                        measured
                            .insert(target.clone(), format!("{{\"w\":{worker},\"i\":{iter}}}\n"));
                        merge_and_save_commit_side(
                            &path,
                            &format!("{worker:040x}"),
                            TreePosition::Head,
                            &fp_clone,
                            measured,
                            BTreeSet::new(),
                            None,
                            None,
                        )
                        .unwrap();
                        save_head_executables(
                            &path,
                            &fp_clone,
                            &[(target, sha, format!("{{\"exe\":{worker}}}\n"))],
                        )
                        .unwrap();
                    }
                });
            }
        });

        let StoreLoad::Loaded(store) = load_store(&cache_path) else {
            panic!("expected valid store after concurrent writes");
        };
        assert_eq!(store.commit_targets.len(), 32);
        assert_eq!(store.head_executables.len(), 32);
        assert!(cache_lock_path(&cache_path).exists());
    }

    #[test]
    fn schema_mismatch_and_corrupt_stores_are_quarantined_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let fp = sample_fingerprint();

        // Schema mismatch (future v99) must be preserved via quarantine, not silently overwritten.
        let future_path = dir.path().join("future.json");
        let future_payload = r#"{"schema_version":99,"future_field":"preserve-me"}"#;
        std::fs::write(&future_path, future_payload).unwrap();
        assert_eq!(
            lookup(
                &future_path,
                "1111111111111111111111111111111111111111",
                &["goodfetch-engine/instructions".to_owned()],
                &fp,
            ),
            Lookup::Miss("cache schema version mismatch")
        );
        // Read-only lookup must NOT quarantine.
        assert_eq!(
            std::fs::read_to_string(&future_path).unwrap(),
            future_payload
        );

        let mut measured = BTreeMap::new();
        measured.insert(
            "goodfetch-engine/instructions".to_owned(),
            "{\"id\":\"new\"}\n".to_owned(),
        );
        merge_and_save_commit_side(
            &future_path,
            "1111111111111111111111111111111111111111",
            TreePosition::Head,
            &fp,
            measured.clone(),
            BTreeSet::new(),
            None,
            None,
        )
        .unwrap();

        let quarantined_schema: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("future.json.schema-v99-"))
            })
            .collect();
        assert_eq!(
            quarantined_schema.len(),
            1,
            "expected quarantined schema-v99 backup"
        );
        assert_eq!(
            std::fs::read_to_string(&quarantined_schema[0]).unwrap(),
            future_payload
        );
        assert!(matches!(load_store(&future_path), StoreLoad::Loaded(_)));

        // Corrupt JSON must also be quarantined before writing fresh store.
        let corrupt_path = dir.path().join("corrupt.json");
        std::fs::write(&corrupt_path, "{not valid json").unwrap();
        save_head_executables(
            &corrupt_path,
            &fp,
            &[(
                "goodfetch-engine/instructions".to_owned(),
                "a".repeat(64),
                "{\"id\":\"recovered\"}\n".to_owned(),
            )],
        )
        .unwrap();
        let quarantined_corrupt: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("corrupt.json.corrupt-"))
            })
            .collect();
        assert_eq!(
            quarantined_corrupt.len(),
            1,
            "expected quarantined corrupt backup"
        );
        assert_eq!(
            std::fs::read_to_string(&quarantined_corrupt[0]).unwrap(),
            "{not valid json"
        );
        assert!(matches!(load_store(&corrupt_path), StoreLoad::Loaded(_)));
        let pid_suffix = format!("-{}", std::process::id());
        assert!(
            quarantined_corrupt[0]
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(&pid_suffix)),
            "expected quarantine filename `{}` to include PID `{pid_suffix}`",
            quarantined_corrupt[0].display()
        );
    }

    #[test]
    fn non_not_found_io_error_does_not_quarantine_store() {
        let dir = tempfile::tempdir().unwrap();
        // A directory at `cache_path` triggers a non-NotFound I/O error (EISDIR)
        // deterministically on every platform and even when running as root.
        let cache_dir_as_file = dir.path().join("cache-is-dir.json");
        std::fs::create_dir(&cache_dir_as_file).unwrap();
        let fp = sample_fingerprint();

        let err_commit = merge_and_save(
            &cache_dir_as_file,
            "cccc",
            &fp,
            BTreeMap::new(),
            BTreeSet::new(),
            None,
            None,
        )
        .expect_err("EISDIR must propagate as error instead of quarantining");
        assert!(
            format!("{err_commit:#}").contains("cache-is-dir.json"),
            "unexpected error: {err_commit:#}"
        );

        let err_exe = save_head_executables(
            &cache_dir_as_file,
            &fp,
            &[(
                "goodfetch-engine/instructions".to_owned(),
                "b".repeat(64),
                "{\"id\":\"x\"}\n".to_owned(),
            )],
        )
        .expect_err("EISDIR on save_head_executables must propagate without quarantining");
        assert!(
            format!("{err_exe:#}").contains("cache-is-dir.json"),
            "unexpected error: {err_exe:#}"
        );

        assert!(
            cache_dir_as_file.is_dir(),
            "original path must remain untouched on non-NotFound I/O error"
        );
        let quarantined: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".corrupt-"))
            })
            .collect();
        assert!(
            quarantined.is_empty(),
            "non-NotFound I/O error must never quarantine path: {quarantined:?}"
        );
    }

    #[test]
    fn detect_rustflags_includes_sorted_cargo_target_rustflags() {
        assert_eq!(detect_rustflags_from_vars(Vec::new()), "");
        assert_eq!(
            detect_rustflags_from_vars(vec![("RUSTFLAGS".to_owned(), "-C debuginfo=1".to_owned())]),
            "-C debuginfo=1"
        );
        assert_eq!(
            detect_rustflags_from_vars(vec![(
                "CARGO_ENCODED_RUSTFLAGS".to_owned(),
                "-C\x1fopt-level=3".to_owned()
            )]),
            "encoded:-C\x1fopt-level=3"
        );

        let a = detect_rustflags_from_vars(vec![
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
                "-C link-arg=-fuse-ld=mold".to_owned(),
            ),
            (
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS".to_owned(),
                "-C target-cpu=apple-m1".to_owned(),
            ),
            ("CARGO_TARGET_EMPTY_RUSTFLAGS".to_owned(), String::new()),
            ("CARGO_TARGET__RUSTFLAGS".to_owned(), "ignored".to_owned()),
            ("UNRELATED_RUSTFLAGS".to_owned(), "ignored".to_owned()),
            ("RUSTFLAGS".to_owned(), "-D warnings".to_owned()),
        ]);
        let b = detect_rustflags_from_vars(vec![
            ("RUSTFLAGS".to_owned(), "-D warnings".to_owned()),
            (
                "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS".to_owned(),
                "-C target-cpu=apple-m1".to_owned(),
            ),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
                "-C link-arg=-fuse-ld=mold".to_owned(),
            ),
        ]);
        assert_eq!(a, b, "target rustflags must sort deterministically");
        assert_eq!(
            a,
            "-D warnings|CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS=-C target-cpu=apple-m1|CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS=-C link-arg=-fuse-ld=mold"
        );

        // Mutating CARGO_TARGET_*_RUSTFLAGS invalidates cache lookup via HostFingerprint.
        let dir = tempfile::tempdir().unwrap();
        let cache_path = dir.path().join(DEFAULT_CACHE_FILE);
        let mut fp_before = sample_fingerprint();
        fp_before.rustflags = detect_rustflags_from_vars(vec![(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
            "-C link-arg=-fuse-ld=lld".to_owned(),
        )]);
        merge_and_save(
            &cache_path,
            "abc123",
            &fp_before,
            BTreeMap::from([(
                "goodfetch-engine/instructions".to_owned(),
                "{\"id\":\"bench\"}\n".to_owned(),
            )]),
            BTreeSet::new(),
            None,
            None,
        )
        .unwrap();

        let mut fp_after = fp_before;
        fp_after.rustflags = detect_rustflags_from_vars(vec![(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_owned(),
            "-C link-arg=-fuse-ld=mold".to_owned(),
        )]);
        assert_eq!(
            lookup(
                &cache_path,
                "abc123",
                &["goodfetch-engine/instructions".to_owned()],
                &fp_after,
            ),
            Lookup::Miss("host fingerprint mismatch")
        );
    }

    #[test]
    fn save_store_failure_leaves_no_stray_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest_as_dir = dir.path().join(DEFAULT_CACHE_FILE);
        std::fs::create_dir(&dest_as_dir).unwrap();

        let err = save_store(&dest_as_dir, &CacheStore::empty())
            .expect_err("saving over a directory must fail");
        assert!(
            format!("{err:#}").contains(DEFAULT_CACHE_FILE),
            "unexpected error: {err:#}"
        );

        let stray: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path != &dest_as_dir)
            .collect();
        assert!(
            stray.is_empty(),
            "failed save_store must leave zero stray temp files, found: {stray:?}"
        );
    }

    #[test]
    fn load_store_classifies_current_mismatch_future_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();

        let valid_path = dir.path().join("valid.json");
        save_store(&valid_path, &CacheStore::empty()).unwrap();
        assert!(
            matches!(load_store(&valid_path), StoreLoad::Loaded(s) if s.schema_version == SCHEMA_VERSION)
        );

        let v3_same_shape = dir.path().join("v3.json");
        let mut old_store = CacheStore::empty();
        old_store.schema_version = 3;
        save_store(&v3_same_shape, &old_store).unwrap();
        assert!(matches!(
            load_store(&v3_same_shape),
            StoreLoad::SchemaMismatch { found: 3 }
        ));

        let future_unknown = dir.path().join("v99.json");
        std::fs::write(
            &future_unknown,
            r#"{"schema_version":99,"brand_new_field":[1,2,3]}"#,
        )
        .unwrap();
        assert!(matches!(
            load_store(&future_unknown),
            StoreLoad::SchemaMismatch { found: 99 }
        ));

        let current_unknown = dir.path().join("v4-bad-field.json");
        std::fs::write(
            &current_unknown,
            format!(r#"{{"schema_version":{SCHEMA_VERSION},"unexpected":true}}"#),
        )
        .unwrap();
        assert!(matches!(load_store(&current_unknown), StoreLoad::Corrupt));

        let invalid_json = dir.path().join("broken.json");
        std::fs::write(&invalid_json, "{broken").unwrap();
        assert!(matches!(load_store(&invalid_json), StoreLoad::Corrupt));
    }

    #[test]
    fn cache_key_hash_is_16_hex_and_sensitive_to_all_eleven_fields() {
        let base = HostFingerprint {
            cpu_model: "AMD EPYC 7763".to_owned(),
            kernel: "6.8.0-1021-azure".to_owned(),
            rustc_version: "rustc 1.90.0".to_owned(),
            ci_image_digest: "ubuntu-24.04-20261201".to_owned(),
            valgrind_version: "valgrind-3.24.0".to_owned(),
            gungraun_runner_version: "gungraun-runner 0.16.0".to_owned(),
            glibc_version: "ldd (Ubuntu GLIBC 2.39) 2.39".to_owned(),
            tmpdir: "/tmp".to_owned(),
            rustflags: "-C target-cpu=x86-64-v3".to_owned(),
            cargo_profile_bench: BTreeMap::from([("LTO".to_owned(), "thin".to_owned())]),
            callgrind_names: String::new(),
        };

        let hash = base.cache_key_hash();
        assert_eq!(
            hash.len(),
            16,
            "cache_key_hash must be 16 hex chars: {hash}"
        );
        assert!(
            hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "cache_key_hash must be lowercase hex: {hash}"
        );
        assert_eq!(hash, base.cache_key_hash(), "hash must be deterministic");

        let check_mutation = |field: &str, mutate: fn(&mut HostFingerprint)| {
            let mut mutated = base.clone();
            mutate(&mut mutated);
            assert_ne!(
                mutated.cache_key_hash(),
                hash,
                "changing {field} must change cache_key_hash"
            );
        };
        check_mutation("cpu_model", |f| f.cpu_model = "Intel Xeon".to_owned());
        check_mutation("kernel", |f| f.kernel = "6.11.0".to_owned());
        check_mutation("rustc_version", |f| {
            f.rustc_version = "rustc 1.91.0".to_owned();
        });
        check_mutation("ci_image_digest", |f| {
            f.ci_image_digest = "ubuntu-24.04-20261202".to_owned();
        });
        check_mutation("valgrind_version", |f| {
            f.valgrind_version = "valgrind-3.25.0".to_owned();
        });
        check_mutation("gungraun_runner_version", |f| {
            f.gungraun_runner_version = "gungraun-runner 0.16.1".to_owned();
        });
        check_mutation("glibc_version", |f| {
            f.glibc_version = "ldd (Ubuntu GLIBC 2.40) 2.40".to_owned();
        });
        check_mutation("tmpdir", |f| f.tmpdir = "/runner/_temp".to_owned());
        check_mutation("rustflags", |f| f.rustflags.clear());
        check_mutation("cargo_profile_bench", |f| {
            f.cargo_profile_bench
                .insert("LTO".to_owned(), "fat".to_owned());
        });
        check_mutation("callgrind_names", |f| f.callgrind_names = "1".to_owned());
    }
}
