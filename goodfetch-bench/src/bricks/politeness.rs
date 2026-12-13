//! Layer 1 `politeness` atomic microbenchmark brick family (#4166):
//! real `goodfetch-engine::politeness` in-memory run-private pacing
//! (`Politeness::own` + `MemoryTables`), real SQLite `Delegations`
//! (`Politeness::open` with `Holder { delegates: true }` + `CountingVfs`),
//! real multi-engine shared SQLite contention (`Politeness::open` across 4
//! concurrent engines + `CountingVfs`), and real RFC 9309 `robots.txt` parsing
//! and group/rule matching (`goodfetch-engine::robots_txt` +
//! `goodfetch-page::robots_txt`).
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench shared-contention brick tracks cross-engine permit acquisitions via atomics outside engine loom scope (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::politeness::{
    Ending, Holder, KeyState, MemoryTables, PermitRule, Politeness, PolitenessOptions, SharedRule,
    Step, Taken, Verdict,
};
use goodfetch_engine::robots_txt::{self, Judgment};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_page::robots_txt::{ProductToken, applicable_groups};
use goodfetch_test_support::CountingVfs;
use rusqlite::Connection;
use tempfile::TempDir;
use tokio::task::JoinSet;
use url::Url;

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
use crate::schema::{CountingVfsMetrics, MicroError, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work, unmeasured_counted_work};
use crate::types::Metric;
use crate::workloads::DEV_PATH_PREFIX;

const POLITENESS_TARGET: &str = "goodfetch-foxhound/benches/scenarios.rs";

/// Registered `politeness` atomic brick cases.
pub const BRICKS: [BrickSpec; 4] = [
    BrickSpec {
        family: "politeness",
        case: "run-private-pacing",
        description: "Real goodfetch-engine::politeness in-memory run-private pacing across 64 domains (zero SQLite I/O)",
        unit_label: "permits",
        default_scale: 4_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_private_pacing,
    },
    BrickSpec {
        family: "politeness",
        case: "sqlite-delegations",
        description: "Real goodfetch-engine::politeness SQLite Delegations permit acquisition and return with CountingVfs",
        unit_label: "permits",
        default_scale: 1_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_sqlite_delegations,
    },
    BrickSpec {
        family: "politeness",
        case: "shared-contention",
        description: "Real goodfetch-engine::politeness multi-engine SQLite contention across 4 concurrent engines with CountingVfs",
        unit_label: "permits",
        default_scale: 256,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_shared_contention,
    },
    BrickSpec {
        family: "politeness",
        case: "robots-txt",
        description: "Real goodfetch-engine::robots_txt RFC 9309 parsing and goodfetch-page::robots_txt matching",
        unit_label: "evaluations",
        default_scale: 10_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(POLITENESS_TARGET),
        run: run_robots_txt,
    },
];

/// Minimal delegatable [`KeyState`] used by Layer 1 politeness bricks to
/// exercise `Politeness::own`, SQLite `Delegations`, and shared multi-engine
/// SQLite `permits` transactions without external tables.
#[derive(Clone, Copy, Debug, Default)]
struct BenchKeyState;

impl KeyState for BenchKeyState {
    type Key = str;
    type Reads = ();
    type Writes = ();

    const DELEGATES: bool = true;

    fn load(
        _connection: &Connection,
        _key: &Self::Key,
        _reads: Self::Reads,
    ) -> rusqlite::Result<Self> {
        Ok(Self)
    }

    fn save(
        &self,
        _connection: &Connection,
        _key: &Self::Key,
        _writes: &Self::Writes,
    ) -> rusqlite::Result<()> {
        Ok(())
    }

    fn load_from(_tables: &MemoryTables, _key: &Self::Key, _reads: Self::Reads) -> Self {
        Self
    }

    fn save_to(&self, _tables: &mut MemoryTables, _key: &Self::Key, _writes: &Self::Writes) {}

    fn delegated_under(key: &Self::Key) -> Option<&str> {
        Some(key)
    }
}

/// Pure concurrency-cap [`PermitRule`] exercising real `Politeness` admission,
/// delegation caching, and permit return paths.
#[derive(Clone, Copy, Debug)]
struct ConcurrencyCapRule {
    cap: u64,
}

impl PermitRule for ConcurrencyCapRule {
    type State = BenchKeyState;

    fn reads(&self, _step: Step) {}

    fn admit(&self, _state: &Self::State, in_flight: u64, _now: SystemTime) -> Verdict {
        if in_flight < self.cap {
            Verdict::Go
        } else {
            Verdict::Busy
        }
    }

    fn started(&self, _state: &mut Self::State, _now: SystemTime) {}

    fn ended(
        &self,
        _state: &mut Self::State,
        _in_flight: u64,
        _ending: Ending,
        _now: SystemTime,
    ) -> (Option<SystemTime>, ()) {
        (None, ())
    }

    fn concurrency(&self) -> Option<u64> {
        Some(self.cap)
    }
}

fn never_gone(_folder: &Path, _epoch: u64) -> bool {
    false
}

fn run_private_pacing(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let permits = options.scale(500, 4_000);
    let domains: u64 = 64;
    let work = CountedWork::default();
    let opts = PolitenessOptions {
        work: work.clone(),
        ..PolitenessOptions::default()
    };
    let (_handle, mut own) = Politeness::own(&opts);
    let rule = SharedRule::new(ConcurrencyCapRule { cap: 2 });
    let holder = Holder {
        run_id: "l1-private-run".to_owned(),
        epoch: 1,
        run_folder: std::path::PathBuf::from("l1-private"),
        delegates: false,
    };

    let keys: Vec<String> = (0..domains)
        .map(|d| format!("site-{d}.l1-dev.invalid"))
        .collect();
    let mut granted = 0u64;
    let mut now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    for step in 0..permits {
        let key = &keys[usize::try_from(step % domains).unwrap_or(0)];
        now += Duration::from_millis(1);
        match own.take(key, &holder, &rule, now) {
            Taken::Granted(permit) => {
                granted = granted.saturating_add(1);
                let _ = own.give_back(&permit, &rule, Ending::Done, now);
            }
            other => {
                return Err(MicroError::WorkerFailed {
                    brick: "politeness/run-private-pacing".to_owned(),
                    detail: format!("unexpected OwnPoliteness::take outcome: {other:?}"),
                });
            }
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("domains".to_owned(), serde_json::json!(domains));
    extra.insert("storage".to_owned(), serde_json::json!("in_memory_own"));
    extra.insert("granted_permits".to_owned(), serde_json::json!(granted));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "run-private-pacing".to_owned(),
        units_completed: granted,
        unit_label: "permits".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}

fn run_sqlite_delegations(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let permits = options.scale(128, 1_000);
    let domains: u64 = 16;
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for politeness/sqlite-delegations".to_owned(),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("politeness.sqlite");
    let runtime = build_runtime("politeness/sqlite-delegations", 2, 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let granted = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = PolitenessOptions {
            vfs: Some(vfs.name().to_owned()),
            work: work.clone(),
            ..PolitenessOptions::default()
        };
        let politeness = Politeness::open(
            db_path.clone(),
            &opts,
            Vec::new(),
            never_gone,
            "bench-engine-delegation".to_owned(),
            &owner,
        )
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "politeness/sqlite-delegations".to_owned(),
            detail: format!("Politeness::open failed: {err}"),
        })?;

        let rule = SharedRule::new(ConcurrencyCapRule { cap: 2 });
        let holder = Holder {
            run_id: "l1-delegated-run".to_owned(),
            epoch: 1,
            run_folder: tmp.path().to_path_buf(),
            delegates: true,
        };
        let keys: Vec<String> = (0..domains)
            .map(|d| format!("delegated-{d}.l1-dev.invalid"))
            .collect();
        let mut count = 0u64;
        let mut now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        for step in 0..permits {
            let key = &keys[usize::try_from(step % domains).unwrap_or(0)];
            now += Duration::from_millis(1);
            let taken = politeness
                .take(key, &holder, rule.clone(), now)
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "politeness/sqlite-delegations".to_owned(),
                    detail: format!("Politeness::take failed: {err}"),
                })?;
            match taken {
                Taken::Granted(permit) => {
                    count = count.saturating_add(1);
                    let _ = politeness
                        .give_back(permit, rule.clone(), Ending::Done, now)
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "politeness/sqlite-delegations".to_owned(),
                            detail: format!("Politeness::give_back failed: {err}"),
                        })?;
                }
                other => {
                    return Err(MicroError::WorkerFailed {
                        brick: "politeness/sqlite-delegations".to_owned(),
                        detail: format!("unexpected delegated Politeness::take: {other:?}"),
                    });
                }
            }
        }

        let _ = politeness.stop_waiting(&holder, now).await;
        drop(politeness);
        owner.cancel();
        owner.wait().await;
        Ok::<u64, MicroError>(count)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("domains".to_owned(), serde_json::json!(domains));
    extra.insert("delegations_enabled".to_owned(), serde_json::json!(true));
    extra.insert("granted_permits".to_owned(), serde_json::json!(granted));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "sqlite-delegations".to_owned(),
        units_completed: granted,
        unit_label: "permits".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        }),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

async fn drive_shared_engine(
    engine_idx: usize,
    politeness: Politeness,
    target: u64,
    rule: SharedRule,
    run_folder: std::path::PathBuf,
    granted_ref: Arc<AtomicU64>,
    busy_ref: Arc<AtomicU64>,
) -> Result<(), String> {
    let holder = Holder {
        run_id: format!("l1-shared-run-{engine_idx}"),
        epoch: 1,
        run_folder,
        delegates: false,
    };
    let mut now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let mut completed = 0u64;
    while completed < target {
        let key = format!("shared-{}.l1-dev.invalid", completed % 2);
        now += Duration::from_millis(1);
        match politeness
            .take(&key, &holder, rule.clone(), now)
            .await
            .map_err(|err| err.to_string())?
        {
            Taken::Granted(permit) => {
                let _ = politeness
                    .give_back(permit, rule.clone(), Ending::Done, now)
                    .await
                    .map_err(|err| err.to_string())?;
                granted_ref.fetch_add(1, Ordering::Relaxed);
                completed += 1;
            }
            Taken::Wait(_) | Taken::Refused(_) => {
                busy_ref.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        }
    }
    let _ = politeness.stop_waiting(&holder, now).await;
    drop(politeness);
    Ok(())
}

fn run_shared_contention(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_permits = options.scale(32, 256);
    let engines_count: usize = 4;
    let base_per_engine = total_permits / u64::try_from(engines_count).unwrap_or(1);
    let remainder = total_permits % u64::try_from(engines_count).unwrap_or(1);

    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating temp dir for politeness/shared-contention".to_owned(),
        source,
    })?;
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let db_path = tmp.path().join("shared-politeness.sqlite");
    let runtime = build_runtime("politeness/shared-contention", 4, engines_count + 2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (granted, busy_retries) = runtime.block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Threads);
        let opts = PolitenessOptions {
            vfs: Some(vfs.name().to_owned()),
            work: work.clone(),
            ..PolitenessOptions::default()
        };

        let mut engine_handles = Vec::with_capacity(engines_count);
        for engine_idx in 0..engines_count {
            let politeness = Politeness::open(
                db_path.clone(),
                &opts,
                Vec::new(),
                never_gone,
                format!("bench-shared-engine-{engine_idx}"),
                &owner,
            )
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "politeness/shared-contention".to_owned(),
                detail: format!("opening shared Politeness engine {engine_idx} failed: {err}"),
            })?;
            engine_handles.push(politeness);
        }

        let rule = SharedRule::new(ConcurrencyCapRule { cap: 2 });
        let granted_counter = Arc::new(AtomicU64::new(0));
        let busy_counter = Arc::new(AtomicU64::new(0));
        let mut set = JoinSet::new();

        for (engine_idx, politeness) in engine_handles.into_iter().enumerate() {
            let target = base_per_engine
                + u64::from(u64::try_from(engine_idx).unwrap_or(u64::MAX) < remainder);
            set.spawn(drive_shared_engine(
                engine_idx,
                politeness,
                target,
                rule.clone(),
                tmp.path().to_path_buf(),
                Arc::clone(&granted_counter),
                Arc::clone(&busy_counter),
            ));
        }

        while let Some(joined) = set.join_next().await {
            joined
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "politeness/shared-contention".to_owned(),
                    detail: format!("shared contention engine task panicked: {err}"),
                })?
                .map_err(|detail| MicroError::WorkerFailed {
                    brick: "politeness/shared-contention".to_owned(),
                    detail,
                })?;
        }

        owner.cancel();
        owner.wait().await;
        Ok::<(u64, u64), MicroError>((
            granted_counter.load(Ordering::Relaxed),
            busy_counter.load(Ordering::Relaxed),
        ))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("engines".to_owned(), serde_json::json!(engines_count));
    extra.insert("granted_permits".to_owned(), serde_json::json!(granted));
    extra.insert("busy_retries".to_owned(), serde_json::json!(busy_retries));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "shared-contention".to_owned(),
        units_completed: granted,
        unit_label: "permits".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: Metric::Measured(CountingVfsMetrics {
            syncs: vfs.syncs(),
            opens: vfs.opens(),
        }),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

const ROBOTS_TXT_FIXTURE: &[u8] = b"\
# Layer 1 deterministic RFC 9309 robots.txt specimen
User-agent: *
Disallow: /private/
Disallow: /admin/*?session=
Allow: /private/public-doc
Allow: /_l1/
Crawl-delay: 2

User-agent: GoodfetchBot
Allow: /_l1/politeness/allowed/
Disallow: /_l1/politeness/blocked/*.json$
Disallow: /_l1/politeness/blocked/
Allow: /_l1/politeness/blocked/open/
Crawl-delay: 1
Sitemap: https://politeness.l1-dev.invalid/sitemap.xml
";

fn run_robots_txt(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let evaluations = options.scale(1_000, 10_000);
    let parsed = robots_txt::parse(ROBOTS_TXT_FIXTURE);
    let token = ProductToken::new("GoodfetchBot").map_err(|err| MicroError::WorkerFailed {
        brick: "politeness/robots-txt".to_owned(),
        detail: format!("invalid ProductToken: {err}"),
    })?;
    let selected_groups =
        applicable_groups(parsed.groups(), |group| group.user_agents(), Some(&token));
    let rules: Vec<&robots_txt::Rule> = selected_groups
        .into_iter()
        .flat_map(|group| group.rules().iter())
        .collect();

    let probe_urls = [
        format!("https://politeness.l1-dev.invalid{DEV_PATH_PREFIX}/politeness/allowed/page-1"),
        format!(
            "https://politeness.l1-dev.invalid{DEV_PATH_PREFIX}/politeness/blocked/secret.json"
        ),
        format!("https://politeness.l1-dev.invalid{DEV_PATH_PREFIX}/politeness/blocked/open/doc"),
        format!("https://politeness.l1-dev.invalid{DEV_PATH_PREFIX}/politeness/blocked/private"),
        "https://politeness.l1-dev.invalid/robots.txt".to_owned(),
    ];
    let targets: Vec<String> = probe_urls
        .iter()
        .map(|raw| {
            let url = Url::parse(raw).expect("invariant: synthetic robots URL parses");
            robots_txt::target(&url)
        })
        .collect();

    let mut allowed_count = 0u64;
    let mut disallowed_count = 0u64;
    let mut parses_done = 1u64;

    for idx in 0..evaluations {
        if idx > 0 && idx % 500 == 0 {
            let reparsed = robots_txt::parse(ROBOTS_TXT_FIXTURE);
            std::hint::black_box(&reparsed);
            parses_done = parses_done.saturating_add(1);
        }
        let target = &targets[usize::try_from(idx).unwrap_or(0) % targets.len()];
        match robots_txt::judge(rules.iter().copied(), target) {
            Judgment::Allowed(_) => allowed_count = allowed_count.saturating_add(1),
            Judgment::Disallowed(_) => disallowed_count = disallowed_count.saturating_add(1),
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("parses_done".to_owned(), serde_json::json!(parses_done));
    extra.insert("matched_rules".to_owned(), serde_json::json!(rules.len()));
    extra.insert("allowed".to_owned(), serde_json::json!(allowed_count));
    extra.insert("disallowed".to_owned(), serde_json::json!(disallowed_count));

    Ok(WorkerOutput {
        family: "politeness".to_owned(),
        case: "robots-txt".to_owned(),
        units_completed: evaluations,
        unit_label: "evaluations".to_owned(),
        counted_work: unmeasured_counted_work(),
        counting_vfs: Metric::NotApplicable,
        tokio_runtime: None,
        extra,
    })
}
