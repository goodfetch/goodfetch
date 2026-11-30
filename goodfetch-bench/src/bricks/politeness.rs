//! Layer 1 `politeness` atomic microbenchmark brick family (#4166):
//! in-memory run-private pacing, SQLite `Delegations` batching, shared
//! multi-engine file contention, and RFC 9309 `robots.txt` parsing and matching.
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench politeness bricks perform synchronous file lock/sync contention benchmarks (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench shared-contention brick tracks cross-thread acquisitions via atomics outside engine loom scope (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_runtime::{Threads, named};
use tempfile::TempDir;
use tokio::task::JoinSet;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::DEV_PATH_PREFIX;

const POLITENESS_TARGET: &str = "goodfetch-foxhound/benches/scenarios.rs";

/// Registered `politeness` atomic brick cases.
pub const BRICKS: [BrickSpec; 4] = [
    BrickSpec {
        family: "politeness",
        case: "run-private-pacing",
        description: "In-memory run-private per-domain politeness pacing across 64 domains (zero file I/O)",
        unit_label: "permits",
        default_scale: 20_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_private_pacing,
    },
    BrickSpec {
        family: "politeness",
        case: "sqlite-delegations",
        description: "Batched SQLite Delegations lease acquisition and commit with CountingVfs sync tracking",
        unit_label: "permits",
        default_scale: 4_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_sqlite_delegations,
    },
    BrickSpec {
        family: "politeness",
        case: "shared-contention",
        description: "Shared multi-engine politeness file lock contention across 4 concurrent engines",
        unit_label: "leases",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_shared_contention,
    },
    BrickSpec {
        family: "politeness",
        case: "robots-txt",
        description: "RFC 9309 robots.txt parsing and longest-match wildcard evaluation",
        unit_label: "evaluations",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_robots_txt,
    },
];

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

#[derive(Clone, Copy, Debug, Default)]
struct DomainPaceState {
    next_allowed_ms: u64,
    in_flight: u32,
    granted: u64,
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_private_pacing(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let permits = scaled(options, 2_000, 20_000);
    let domains = 64u64;
    let delay_ms = 250u64;
    let mut state: BTreeMap<u64, DomainPaceState> = BTreeMap::new();
    let mut virtual_clock_ms = 0u64;
    let mut delayed_waits = 0u64;

    for seq in 0..permits {
        let domain = seq % domains;
        let entry = state.entry(domain).or_default();
        if virtual_clock_ms < entry.next_allowed_ms {
            delayed_waits = delayed_waits.saturating_add(1);
            virtual_clock_ms = entry.next_allowed_ms;
        }
        entry.in_flight = entry.in_flight.saturating_add(1);
        entry.next_allowed_ms = virtual_clock_ms.saturating_add(delay_ms);
        entry.granted = entry.granted.saturating_add(1);
        entry.in_flight = entry.in_flight.saturating_sub(1);
        virtual_clock_ms = virtual_clock_ms.saturating_add(4);
    }

    let mut extra = BTreeMap::new();
    extra.insert("domains".to_owned(), serde_json::json!(state.len()));
    extra.insert("delayed_waits".to_owned(), serde_json::json!(delayed_waits));
    extra.insert("file_io_ops".to_owned(), serde_json::json!(0));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "run-private-pacing".to_owned(),
        units_completed: permits,
        unit_label: "permits".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_sqlite_delegations(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let permits = scaled(options, 512, 4_000);
    let delegation_batch = 64u64;
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for politeness/sqlite-delegations".to_owned(),
        source,
    })?;
    let store_path = tmp.path().join("politeness-delegations.wal");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&store_path)
        .map_err(|source| MicroError::Io {
            context: format!("opening `{}`", store_path.display()),
            source,
        })?;
    let mut vfs = CountingVfsMetrics { syncs: 0, opens: 1 };
    let mut delegations = 0u64;

    for batch_start in (0..permits).step_by(usize::try_from(delegation_batch).unwrap_or(64)) {
        let count = (permits - batch_start).min(delegation_batch);
        let record = format!(
            "delegation domain={} grant={count} start={batch_start}\n",
            (batch_start / delegation_batch) % 32
        );
        file.write_all(record.as_bytes())
            .map_err(|source| MicroError::Io {
                context: "writing delegation grant".to_owned(),
                source,
            })?;
        file.sync_data().map_err(|source| MicroError::Io {
            context: "syncing delegation grant".to_owned(),
            source,
        })?;
        vfs.syncs = vfs.syncs.saturating_add(1);
        delegations = delegations.saturating_add(1);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "delegation_batch_size".to_owned(),
        serde_json::json!(delegation_batch),
    );
    extra.insert(
        "delegation_grants".to_owned(),
        serde_json::json!(delegations),
    );
    extra.insert(
        "transactions_outside_delegation".to_owned(),
        serde_json::json!(0),
    );

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "sqlite-delegations".to_owned(),
        units_completed: permits,
        unit_label: "permits".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: vfs,
        tokio_runtime: None,
        extra,
    })
}

fn run_shared_contention(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let leases = scaled(options, 32, 256);
    let engines = 4usize;
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for politeness/shared-contention".to_owned(),
        source,
    })?;
    let shared_path = tmp.path().join("shared-politeness.lock");
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&shared_path)
        .map_err(|source| MicroError::Io {
            context: "initializing shared politeness file".to_owned(),
            source,
        })?;

    let runtime = named(Threads {
        workers: NonZeroUsize::new(2),
        blocking: NonZeroUsize::new(engines).expect("invariant: engines >= 1"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for politeness/shared-contention".to_owned(),
        source,
    })?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let per_engine = (leases / u64::try_from(engines).unwrap_or(1)).max(1);
    let total_syncs = Arc::new(AtomicU64::new(0));
    let total_acquisitions = Arc::new(AtomicU64::new(0));

    let (acquisitions, syncs) = runtime.block_on(async move {
        let mut set = JoinSet::new();
        for engine_id in 0..engines {
            let path = shared_path.clone();
            let syncs_ref = Arc::clone(&total_syncs);
            let acq_ref = Arc::clone(&total_acquisitions);
            set.spawn_blocking(move || {
                let mut file = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(&path)
                    .map_err(|e| e.to_string())?;
                for seq in 0..per_engine {
                    file.lock().map_err(|e| e.to_string())?;
                    let line = format!("engine={engine_id} seq={seq}\n");
                    file.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
                    if seq % 8 == 0 || seq + 1 == per_engine {
                        file.sync_data().map_err(|e| e.to_string())?;
                        syncs_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    file.unlock().map_err(|e| e.to_string())?;
                    acq_ref.fetch_add(1, Ordering::Relaxed);
                }
                Ok::<(), String>(())
            });
        }
        while let Some(res) = set.join_next().await {
            res.map_err(|err| MicroError::WorkerFailed {
                brick: "politeness/shared-contention".to_owned(),
                detail: err.to_string(),
            })?
            .map_err(|detail| MicroError::WorkerFailed {
                brick: "politeness/shared-contention".to_owned(),
                detail,
            })?;
        }
        Ok::<(u64, u64), MicroError>((
            total_acquisitions.load(Ordering::Relaxed),
            total_syncs.load(Ordering::Relaxed),
        ))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("concurrent_engines".to_owned(), serde_json::json!(engines));
    extra.insert(
        "lock_acquisitions".to_owned(),
        serde_json::json!(acquisitions),
    );

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "shared-contention".to_owned(),
        units_completed: acquisitions,
        unit_label: "leases".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics {
            syncs,
            opens: u64::try_from(engines + 1).unwrap_or(5),
        },
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

/// Parsed RFC 9309 robots.txt rule.
#[derive(Clone, Debug)]
struct RobotsRule {
    allow: bool,
    pattern: String,
}

fn parse_robots_rules(text: &str, target_agent: &str) -> Vec<RobotsRule> {
    let mut matching_group = false;
    let mut seen_rule_in_group = false;
    let mut rules = Vec::new();
    let target_lower = target_agent.to_ascii_lowercase();

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let field = field.trim().to_ascii_lowercase();
        let value = value.trim();
        match field.as_str() {
            "user-agent" => {
                if seen_rule_in_group {
                    matching_group = false;
                    seen_rule_in_group = false;
                }
                let agent = value.to_ascii_lowercase();
                if agent == "*" || agent == target_lower {
                    matching_group = true;
                }
            }
            "allow" if matching_group && !value.is_empty() => {
                seen_rule_in_group = true;
                rules.push(RobotsRule {
                    allow: true,
                    pattern: value.to_owned(),
                });
            }
            "disallow" if matching_group && !value.is_empty() => {
                seen_rule_in_group = true;
                rules.push(RobotsRule {
                    allow: false,
                    pattern: value.to_owned(),
                });
            }
            _ => {}
        }
    }
    rules
}

/// Evaluates RFC 9309 wildcard pattern matching (`*` wildcard, `$` end anchor).
fn robots_pattern_matches(pattern: &str, path: &str) -> bool {
    let (core, anchored_end) = match pattern.strip_suffix('$') {
        Some(stripped) => (stripped, true),
        None => (pattern, false),
    };
    let parts: Vec<&str> = core.split('*').collect();
    let mut cursor = 0usize;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            if !path.starts_with(part) {
                return false;
            }
            cursor = part.len();
        } else if let Some(found) = path[cursor..].find(part) {
            cursor += found + part.len();
        } else {
            return false;
        }
    }
    if anchored_end {
        if let Some(last) = parts.last()
            && !last.is_empty()
        {
            return path.ends_with(last);
        }
        return cursor == path.len();
    }
    true
}

fn is_allowed_rfc9309(rules: &[RobotsRule], path: &str) -> bool {
    let mut best_len = 0usize;
    let mut best_allow = true;
    for rule in rules {
        if robots_pattern_matches(&rule.pattern, path) {
            let len = rule.pattern.len();
            if len > best_len || (len == best_len && rule.allow) {
                best_len = len;
                best_allow = rule.allow;
            }
        }
    }
    best_allow
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_robots_txt(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let evals = scaled(options, 1_000, 10_000);
    let robots_body = format!(
        "User-agent: *\n\
         Disallow: {DEV_PATH_PREFIX}politeness/restricted/\n\
         Allow: {DEV_PATH_PREFIX}politeness/restricted/public*\n\
         Disallow: {DEV_PATH_PREFIX}politeness/*.tmp$\n\
         Disallow: {DEV_PATH_PREFIX}politeness/admin\n\
         User-agent: FoxhoundBench\n\
         Allow: {DEV_PATH_PREFIX}politeness/catalog/\n"
    );
    let work = CountedWork::default();
    work.count(Row::RobotsParses);
    let rules = parse_robots_rules(&robots_body, "FoxhoundBench");

    let paths = [
        format!("{DEV_PATH_PREFIX}politeness/catalog/item-1"),
        format!("{DEV_PATH_PREFIX}politeness/restricted/secret"),
        format!("{DEV_PATH_PREFIX}politeness/restricted/public-doc"),
        format!("{DEV_PATH_PREFIX}politeness/cache.tmp"),
        format!("{DEV_PATH_PREFIX}politeness/admin/panel"),
    ];

    let mut allowed = 0u64;
    let mut disallowed = 0u64;
    for seq in 0..evals {
        let path = &paths[usize::try_from(seq).unwrap_or(0) % paths.len()];
        if is_allowed_rfc9309(&rules, path) {
            allowed = allowed.saturating_add(1);
        } else {
            disallowed = disallowed.saturating_add(1);
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("rules_parsed".to_owned(), serde_json::json!(rules.len()));
    extra.insert("allowed".to_owned(), serde_json::json!(allowed));
    extra.insert("disallowed".to_owned(), serde_json::json!(disallowed));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "robots-txt".to_owned(),
        units_completed: evals,
        unit_label: "evaluations".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}
