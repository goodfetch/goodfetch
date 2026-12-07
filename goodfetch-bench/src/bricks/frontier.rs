//! Layer 1 `frontier` atomic microbenchmark brick family (#4165):
//! real `goodfetch-frontier` URL canonical keying (`url_key` + `DomainKeys`),
//! fair per-domain admission (`DomainQueues` + `Gate`), and exact SQLite
//! deduplication in RAM vs disk spill (`Invariants` + `SharedBudget` +
//! `admit` + `CountingVfs` across `10k`, `100k`, `1M`, and opt-in `10M` scale
//! tiers) with zero lossy Bloom filters (ADR 0142).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench frontier bricks configure SQLite WAL connections and measure synchronous admission directly (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench frontier spill bricks track committed batch numbers with an atomic counter outside loom scope (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::admission::{Ended, Gate, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::PAGE_CACHE_KIB;
use goodfetch_frontier::{
    BOUNDS_TABLES, Bounds, Candidate, Declared, DomainKeys, DomainQueues, Invariants, Narrowing,
    RULES_TABLES, SCOPE_TABLES, Scope, SharedBudget, Url, VISITED_TABLES, admit, url_key,
};
use goodfetch_protocol::foxhound::frontier::{Enqueued, HttpMethod};
use goodfetch_test_support::CountingVfs;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use tokio::time::Instant;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::snapshot_counted_work;
use crate::workloads::{DEV_HOST_SUFFIX, DEV_PATH_PREFIX};

const FRONTIER_BENCH_TARGET: &str = "goodfetch-frontier/benches/instructions";
const FRONTIER_ADMISSION_TARGET: &str = "goodfetch-frontier/examples/admission";

/// How many requests a domain's queue holds at most, matching `goodfetch-frontier/benches/scenarios.rs`.
const QUEUE_BOUND: usize = 64;

/// How many URLs one SQLite spill transaction commits together.
const SPILL_BATCH_SIZE: usize = 512;

/// Registered `frontier` atomic brick cases.
pub const BRICKS: [BrickSpec; 6] = [
    BrickSpec {
        family: "frontier",
        case: "normalize-key",
        description: "Real goodfetch-frontier canonical URL keying (url_key + DomainKeys)",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_BENCH_TARGET),
        run: run_normalize_key,
    },
    BrickSpec {
        family: "frontier",
        case: "admit-ram",
        description: "Real goodfetch-frontier fair per-domain DomainQueues admission and completion",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_BENCH_TARGET),
        run: run_admit_ram,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-10k",
        description: "Exact goodfetch-frontier deduplication with SharedBudget RAM cap + SQLite disk spill (10k tier)",
        unit_label: "urls",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_10k,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-100k",
        description: "Exact goodfetch-frontier deduplication with SharedBudget RAM cap + SQLite disk spill (100k tier)",
        unit_label: "urls",
        default_scale: 100_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_100k,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-1m",
        description: "Exact goodfetch-frontier deduplication with SharedBudget RAM cap + SQLite disk spill (1M tier)",
        unit_label: "urls",
        default_scale: 1_000_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_1m,
    },
    BrickSpec {
        family: "frontier",
        case: "spill-10m",
        description: "Opt-in scale mode: exact goodfetch-frontier SQLite disk spill at 10M URLs",
        unit_label: "urls",
        default_scale: 10_000_000,
        adblock_seeded: false,
        opt_in_scale: true,
        workspace_target: Some(FRONTIER_ADMISSION_TARGET),
        run: run_spill_10m,
    },
];

fn run_normalize_key(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let urls = options.scale(1_000, 10_000);
    let domain_keys = DomainKeys::default();
    let mut total_key_bytes = 0u64;
    let mut total_domain_bytes = 0u64;
    let mut raw = String::with_capacity(128);

    for idx in 0..urls {
        let host_bucket = idx % 64;
        let item = idx / 4 * 3 + idx % 4;
        raw.clear();
        match idx % 4 {
            3 => {
                let _ = write!(
                    raw,
                    "https://SHOP-{host_bucket}.{DEV_HOST_SUFFIX}:443{DEV_PATH_PREFIX}/item/{};jsessionid=0A1B?utm_source=mail&z=9&a=1&gclid=abc#section",
                    item.saturating_sub(1)
                );
            }
            2 => {
                let _ = write!(
                    raw,
                    "https://shop-{host_bucket}.{DEV_HOST_SUFFIX}{DEV_PATH_PREFIX}/item/{item}?colour=%c3%a9t%c3%a9&size=m&&fbclid=x"
                );
            }
            _ => {
                let _ = write!(
                    raw,
                    "https://shop-{host_bucket}.{DEV_HOST_SUFFIX}{DEV_PATH_PREFIX}/item/{item}?size=m&colour=%7eblue"
                );
            }
        }
        let parsed = Url::parse(&raw).map_err(|err| MicroError::WorkerFailed {
            brick: "frontier/normalize-key".to_owned(),
            detail: format!("failed to parse synthetic URL `{raw}`: {err}"),
        })?;
        let key = url_key(&parsed);
        let domain = domain_keys.key(&raw);
        total_key_bytes = total_key_bytes.saturating_add(key.len() as u64);
        total_domain_bytes = total_domain_bytes.saturating_add(domain.len() as u64);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "total_key_bytes".to_owned(),
        serde_json::json!(total_key_bytes),
    );
    extra.insert(
        "total_domain_bytes".to_owned(),
        serde_json::json!(total_domain_bytes),
    );

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: "normalize-key".to_owned(),
        units_completed: urls,
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_admit_ram(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total = usize::try_from(options.scale(1_000, 10_000)).unwrap_or(10_000);
    let heavy = total / 2;
    let small = total.saturating_sub(heavy);

    let now = Instant::now();
    let queue_bound = heavy.max(QUEUE_BOUND);
    let mut queues = DomainQueues::new(DomainKeys::default(), queue_bound, Entropy::seeded(1));
    let mut enqueued = 0u64;

    for page in 0..heavy {
        let url = format!("https://www.heavy-l1-dev.invalid{DEV_PATH_PREFIX}pages/{page}");
        let key = queues.key(&url);
        queues.enqueue(Waiting {
            id: url,
            key,
            priority: 0,
            order: i64::try_from(enqueued).unwrap_or(i64::MAX),
            forefront: false,
            lane: 0,
        });
        enqueued = enqueued.saturating_add(1);
    }

    for domain in 0..small {
        let url = format!("https://shop-{domain}-l1-dev.invalid{DEV_PATH_PREFIX}item/0");
        let key = queues.key(&url);
        queues.enqueue(Waiting {
            id: url,
            key,
            priority: i64::from(domain % 3 == 0),
            order: i64::try_from(enqueued).unwrap_or(i64::MAX),
            forefront: false,
            lane: 0,
        });
        enqueued = enqueued.saturating_add(1);
    }

    let mut admitted = 0u64;
    while let Some(request) = queues.admit(now) {
        queues.ended(&request.key, now, Ended::Done);
        admitted = admitted.saturating_add(1);
    }
    let remaining_domains = queues.domains();

    let mut extra = BTreeMap::new();
    extra.insert("enqueued".to_owned(), serde_json::json!(enqueued));
    extra.insert("admitted".to_owned(), serde_json::json!(admitted));
    extra.insert(
        "remaining_domains".to_owned(),
        serde_json::json!(remaining_domains),
    );
    extra.insert("queue_bound".to_owned(), serde_json::json!(queue_bound));

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: "admit-ram".to_owned(),
        units_completed: admitted,
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn create_frontier_tables(connection: &Connection, brick: &str) -> Result<(), MicroError> {
    for statement in VISITED_TABLES
        .statements
        .iter()
        .chain(SCOPE_TABLES.statements)
        .chain(BOUNDS_TABLES.statements)
        .chain(RULES_TABLES.statements)
    {
        connection
            .execute(statement, [])
            .map_err(|err| MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("creating Frontier SQLite table failed: {err}"),
            })?;
    }
    Ok(())
}

fn open_frontier_spill_db(
    db_path: &std::path::Path,
    vfs_name: &str,
    brick: &str,
) -> Result<Connection, MicroError> {
    let connection = Connection::open_with_flags_and_vfs(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        vfs_name,
    )
    .map_err(|err| MicroError::WorkerFailed {
        brick: brick.to_owned(),
        detail: format!("opening SQLite Frontier run file failed: {err}"),
    })?;
    connection
        .pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("enabling WAL failed: {err}"),
        })?;
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("setting synchronous=NORMAL failed: {err}"),
        })?;
    connection
        .pragma_update(None, "cache_size", -i64::from(PAGE_CACHE_KIB))
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("setting SQLite cache_size failed: {err}"),
        })?;
    create_frontier_tables(&connection, brick)?;
    Ok(connection)
}

fn admit_spill_batches(
    connection: &mut Connection,
    invariants: &Invariants,
    policy: &Policy,
    commits: &AtomicU64,
    seed_url: &str,
    total_urls: usize,
    brick: &str,
) -> Result<(u64, u64, u64), MicroError> {
    let base = Url::parse(seed_url).expect("invariant: synthetic seed URL parses");
    let get = HttpMethod::get();
    let seed = Candidate::Seed {
        url: seed_url,
        declared: Declared {
            method: &get,
            body: None,
            key: None,
            keeps_fragment: false,
        },
    };
    let mut added = 0u64;
    let seed_answer = admit(connection, invariants, policy, seed, |_| {
        Ok("seed-1".to_owned())
    })
    .map_err(|err| MicroError::WorkerFailed {
        brick: brick.to_owned(),
        detail: format!("admitting Frontier seed failed: {err}"),
    })?;
    if matches!(seed_answer, Enqueued::Added { .. }) {
        added += 1;
    }
    commits.fetch_add(1, Ordering::SeqCst);

    let mut duplicates = 0u64;
    let mut spilled_batches = 0u64;
    let mut link = String::with_capacity(96);

    for batch_start in (0..total_urls).step_by(SPILL_BATCH_SIZE) {
        let batch_end = total_urls.min(batch_start + SPILL_BATCH_SIZE);
        let tx = connection
            .transaction()
            .map_err(|err| MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("starting Frontier SQLite transaction failed: {err}"),
            })?;
        for seq in batch_start..batch_end {
            let target_id = if seq > 0 && seq % 5 == 0 {
                seq / 5
            } else {
                seq
            };
            link.clear();
            let _ = write!(link, "{seed_url}aisle-{}/item-{target_id}", target_id % 64);
            let href = Candidate::Href {
                href: &link,
                base: &base,
                encoding: encoding_rs::UTF_8,
                from: &base,
                narrowing: Narrowing::none(),
                depth: 1,
                keeps_fragment: false,
            };
            let next_id = added + 1;
            let answer = admit(&tx, invariants, policy, href, |_| {
                Ok(format!("req-{next_id}"))
            })
            .map_err(|err| MicroError::WorkerFailed {
                brick: brick.to_owned(),
                detail: format!("admitting candidate {seq} failed: {err}"),
            })?;
            match answer {
                Enqueued::Added { .. } => added += 1,
                Enqueued::NotAdded { .. } => duplicates += 1,
            }
        }
        tx.commit().map_err(|err| MicroError::WorkerFailed {
            brick: brick.to_owned(),
            detail: format!("committing Frontier SQLite batch failed: {err}"),
        })?;
        commits.fetch_add(1, Ordering::SeqCst);
        if invariants
            .unwritten()
            .is_some_and(|unwritten| unwritten.look_up(["probe://check"]).is_some())
        {
            spilled_batches = spilled_batches.saturating_add(1);
        }
    }
    Ok((added, duplicates, spilled_batches))
}

/// Runs exact `goodfetch-frontier` admission with a tight [`SharedBudget`] so
/// the in-memory visited set reaches its RAM cap and spills exact lookups to
/// the SQLite `visited` table in BOTH counted and wall modes (zero Bloom filters).
fn run_spill_tier(
    case: &str,
    counted_urls: u64,
    wall_urls: u64,
    counted_budget_bytes: u64,
    wall_budget_bytes: u64,
    options: &BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    let brick = format!("frontier/{case}");
    let total_urls = usize::try_from(options.scale(counted_urls, wall_urls)).unwrap_or(1_000);
    let budget_bytes = match options.mode {
        TrialMode::Counted => counted_budget_bytes,
        TrialMode::Wall => wall_budget_bytes,
    };

    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: format!("creating temp dir for {brick}"),
        source,
    })?;
    let vfs = CountingVfs::register();
    let db_path = tmp.path().join("frontier-run.sqlite");
    let mut connection = open_frontier_spill_db(&db_path, vfs.name(), &brick)?;

    let metrics = Metrics::none();
    let invariants = Invariants::new(Scope::default(), Bounds::default()).map_err(|err| {
        MicroError::WorkerFailed {
            brick: brick.clone(),
            detail: format!("building Frontier Invariants failed: {err}"),
        }
    })?;
    invariants.count_on(metrics.counted_work().clone());

    let commits = Arc::new(AtomicU64::new(0));
    let acknowledged = Arc::clone(&commits);
    invariants.hold_unwritten(
        SharedBudget::new(budget_bytes),
        move || acknowledged.load(Ordering::SeqCst),
        &metrics,
        Entropy::seeded(1),
    );
    invariants
        .fill_memory(&connection)
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.clone(),
            detail: format!("filling Frontier memory failed: {err}"),
        })?;

    let policy = Policy::new(&["*"], &[] as &[&str]).map_err(|err| MicroError::WorkerFailed {
        brick: brick.clone(),
        detail: format!("creating Frontier egress Policy failed: {err}"),
    })?;
    let seed_url = format!("https://frontier.{DEV_HOST_SUFFIX}{DEV_PATH_PREFIX}/");
    let (added, duplicates, spilled_batches) = admit_spill_batches(
        &mut connection,
        &invariants,
        &policy,
        &commits,
        &seed_url,
        total_urls,
        &brick,
    )?;

    let sqlite_visited_rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM visited", [], |row| row.get(0))
        .map_err(|err| MicroError::WorkerFailed {
            brick: brick.clone(),
            detail: format!("counting SQLite visited rows failed: {err}"),
        })?;
    let sqlite_visited_rows = u64::try_from(sqlite_visited_rows).unwrap_or(0);
    let sqlite_file_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());

    let mut extra = BTreeMap::new();
    extra.insert("exact_dedup".to_owned(), serde_json::json!(true));
    extra.insert(
        "ram_budget_bytes".to_owned(),
        serde_json::json!(budget_bytes),
    );
    extra.insert("unique_added".to_owned(), serde_json::json!(added));
    extra.insert(
        "duplicates_rejected".to_owned(),
        serde_json::json!(duplicates),
    );
    extra.insert(
        "sqlite_visited_rows".to_owned(),
        serde_json::json!(sqlite_visited_rows),
    );
    extra.insert(
        "spilled_batches".to_owned(),
        serde_json::json!(spilled_batches),
    );
    extra.insert(
        "sqlite_file_bytes".to_owned(),
        serde_json::json!(sqlite_file_bytes),
    );

    Ok(WorkerOutput {
        family: "frontier".to_owned(),
        case: case.to_owned(),
        units_completed: u64::try_from(total_urls).unwrap_or(u64::MAX),
        unit_label: "urls".to_owned(),
        counted_work: snapshot_counted_work(metrics.counted_work()),
        counting_vfs: CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        },
        tokio_runtime: None,
        extra,
    })
}

fn run_spill_10k(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    // 8 KiB budget guarantees real SQLite spill even at 1,500 URLs in counted mode.
    run_spill_tier("spill-10k", 1_500, 10_000, 8 * 1024, 64 * 1024, options)
}

fn run_spill_100k(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_spill_tier("spill-100k", 2_500, 100_000, 16 * 1024, 256 * 1024, options)
}

fn run_spill_1m(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_spill_tier(
        "spill-1m",
        4_000,
        1_000_000,
        32 * 1024,
        1024 * 1024,
        options,
    )
}

fn run_spill_10m(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    run_spill_tier(
        "spill-10m",
        5_000,
        10_000_000,
        32 * 1024,
        4 * 1024 * 1024,
        options,
    )
}
