//! Realistic on-demand Politeness benchmarks exercising Foxhound's real
//! `DomainRule` across RAM (`Politeness::own` / `MemoryTables`), SQLite
//! (`Politeness::open` with `POLITENESS_TABLES` + `CountingVfs`), and Valkey
//! `EVALSHA` (`Politeness::open_store` backed by `PolitenessStore`) — replacing
//! synthetic/mock key-state harnesses (Spec #4663 / Ticket #4706).
//!
//! Run smoke check (auto-starts local Valkey container if available unless
//! `--skip-valkey` is passed, or connects to `--valkey-url <url>`):
//!   `cargo run -p goodfetch-frontier --example bench_politeness -- --smoke`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant and advances synthetic wall time (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::SystemTime;
use std::time::{Duration, Instant, UNIX_EPOCH};

use goodfetch_counted_work::{CountedWork, Row};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use goodfetch_engine::politeness::store::PolitenessStore;
use goodfetch_engine::politeness::{
    Ending, Holder, Politeness, PolitenessOptions, SharedRule, Taken,
};
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::{POLITENESS_TABLES, domain_rule};
use goodfetch_protocol::catalog::Product;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use goodfetch_protocol::politeness::store::PolitenessStoreConfiguration;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::CountingVfs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use goodfetch_test_support::{TestEnv, Valkey};
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct Config {
    domains: usize,
    permits_ram: usize,
    permits_sqlite: usize,
    permits_valkey: usize,
    valkey_url: Option<String>,
    skip_valkey: bool,
}

impl Config {
    fn from_args() -> Self {
        let mut args = std::env::args().skip(1);
        let mut smoke = false;
        let mut valkey_url = None;
        let mut skip_valkey = false;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--smoke" => smoke = true,
                "--skip-valkey" => skip_valkey = true,
                "--valkey-url" => {
                    valkey_url = Some(args.next().expect("invariant: --valkey-url requires value"));
                }
                other => panic!(
                    "usage: bench_politeness [--smoke] [--valkey-url <url>] [--skip-valkey], got {other}"
                ),
            }
        }
        if smoke {
            Self {
                domains: 32,
                permits_ram: 2_000,
                permits_sqlite: 500,
                permits_valkey: 200,
                valkey_url,
                skip_valkey,
            }
        } else {
            Self {
                domains: 64,
                permits_ram: 20_000,
                permits_sqlite: 4_000,
                permits_valkey: 1_000,
                valkey_url,
                skip_valkey,
            }
        }
    }
}

/// Builds Foxhound's real `DomainRule` configured with domain concurrency cap,
/// per-domain pacing rate, and 429 backoff enabled.
fn real_domain_rule() -> SharedRule {
    let raw = json!({
        "politeness.domain.concurrency": 4,
        "politeness.domain.delay": 0,
        "politeness.backoff.enabled": true,
        "politeness.backoff.initial": 50,
        "politeness.backoff.max": 2000,
    });
    let map = raw.as_object().expect("invariant: JSON object");
    let values = Values::read(SettingsLayer::Run, map, Product::Foxhound)
        .expect("invariant: valid politeness settings");
    let layers = Layers {
        run: values,
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound)
        .expect("invariant: politeness settings resolve");
    domain_rule(&resolved, Entropy::seeded(42))
}

fn holder_for(run_id: &str, delegates: bool) -> Holder {
    Holder {
        run_id: run_id.to_owned(),
        epoch: 1,
        run_folder: std::env::temp_dir().join(run_id),
        delegates,
    }
}

fn bench_ram(domains: usize, permits: usize, rule: &SharedRule) -> Value {
    let work = CountedWork::default();
    let options = PolitenessOptions {
        work: work.clone(),
        ..PolitenessOptions::default()
    };
    let (_handle, mut own) = Politeness::own(&options);
    let holder = holder_for("bench-ram", true);
    let keys: Vec<String> = (0..domains)
        .map(|d| format!("site-{d}.bench.test"))
        .collect();
    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    let started = Instant::now();
    let mut granted = 0_usize;
    let mut backoffs = 0_usize;
    for step in 0..permits {
        let key = &keys[step % domains];
        let now = base + Duration::from_millis(u64::try_from(step).unwrap_or(0) * 10);
        match own.take(key, &holder, rule, now) {
            Taken::Granted(permit) => {
                granted += 1;
                // Trigger a real 429 ceiling-halving + backoff on 1 in 250 permits.
                let ending = if step > 0 && step % 250 == 0 {
                    backoffs += 1;
                    Ending::TooManyRequests(None)
                } else {
                    Ending::Done
                };
                let _ = own.give_back(&permit, rule, ending, now + Duration::from_millis(2));
            }
            Taken::Wait(_) | Taken::Refused(_) => {}
        }
    }
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    assert!(granted > 0, "RAM DomainRule must grant permits");
    assert_eq!(
        work.read(Row::PolitenessTransactions),
        0,
        "RAM Politeness must execute zero SQLite transactions"
    );

    json!({
        "domains": domains,
        "attempts": permits,
        "granted": granted,
        "backoffs_triggered": backoffs,
        "ms": elapsed_ms,
    })
}

async fn bench_sqlite(domains: usize, permits: usize, rule: SharedRule) -> Value {
    let dir = tempfile::tempdir().expect("invariant: sqlite politeness tempdir");
    let path = dir.path().join("politeness.sqlite");
    let vfs = CountingVfs::register();
    let work = CountedWork::default();
    let options = PolitenessOptions {
        vfs: Some(vfs.name().to_owned()),
        work: work.clone(),
        ..PolitenessOptions::default()
    };
    let owner = TaskOwner::root(BlockingPolicy::Threads);

    let politeness = Politeness::open(
        path,
        &options,
        vec![POLITENESS_TABLES],
        |_, _| false,
        "bench-engine".to_owned(),
        &owner,
    )
    .await
    .expect("invariant: sqlite politeness opens");

    let keys: Vec<String> = (0..domains)
        .map(|d| format!("site-{d}.bench.test"))
        .collect();
    let base = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // Phase 1: Delegated mode (after first delegation per key, zero SQLite txns).
    let delegated_holder = holder_for("bench-sqlite-del", true);
    let txns_before_del = work.read(Row::PolitenessTransactions);
    let started_del = Instant::now();
    let mut del_granted = 0_usize;
    for step in 0..permits {
        let key = &keys[step % domains];
        let now = base + Duration::from_millis(u64::try_from(step).unwrap_or(0) * 10);
        if let Taken::Granted(permit) = politeness
            .take(key, &delegated_holder, rule.clone(), now)
            .await
            .expect("invariant: delegated take")
        {
            del_granted += 1;
            let _ = politeness
                .give_back(
                    permit,
                    rule.clone(),
                    Ending::Done,
                    now + Duration::from_millis(2),
                )
                .await
                .expect("invariant: delegated give_back");
        }
    }
    let delegated_ms = started_del.elapsed().as_secs_f64() * 1_000.0;
    let delegated_txns = work.read(Row::PolitenessTransactions) - txns_before_del;

    // Phase 2: Undelegated mode (every take + give_back runs SQLite txn with DomainRule).
    let undel_holder = holder_for("bench-sqlite-undel", false);
    let undel_permits = permits.min(200);
    let started_undel = Instant::now();
    let mut undel_granted = 0_usize;
    for step in 0..undel_permits {
        let key = &keys[step % domains];
        let now = base + Duration::from_millis(u64::try_from(permits + step).unwrap_or(0) * 10);
        if let Taken::Granted(permit) = politeness
            .take(key, &undel_holder, rule.clone(), now)
            .await
            .expect("invariant: undelegated take")
        {
            undel_granted += 1;
            let _ = politeness
                .give_back(
                    permit,
                    rule.clone(),
                    Ending::Done,
                    now + Duration::from_millis(2),
                )
                .await
                .expect("invariant: undelegated give_back");
        }
    }
    let undelegated_ms = started_undel.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(del_granted, permits);
    assert_eq!(undel_granted, undel_permits);
    assert_eq!(
        delegated_txns, 0,
        "delegated SQLite Politeness must execute 0 undelegated transactions"
    );

    drop(politeness);
    owner.stop().await;

    json!({
        "domains": domains,
        "delegated_permits": del_granted,
        "delegated_ms": delegated_ms,
        "delegated_undelegated_txns": delegated_txns,
        "undelegated_permits": undel_granted,
        "undelegated_ms": undelegated_ms,
        "vfs_syncs": vfs.syncs(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn valkey_calls(valkey: &Valkey, command: &str) -> u64 {
    let stats = valkey.info("commandstats");
    let prefix = format!("cmdstat_{command}:calls=");
    stats
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map_or(0, |rest| {
            rest.split(',')
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0)
        })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn run_async_permits(
    politeness: &Politeness,
    keys: &[String],
    holder: &Holder,
    rule: &SharedRule,
    base: SystemTime,
    count: usize,
    step_ms: u64,
) -> (usize, f64) {
    let started = Instant::now();
    let mut granted = 0_usize;
    for step in 0..count {
        let key = &keys[step % keys.len()];
        let now = base + Duration::from_millis(u64::try_from(step).unwrap_or(0) * step_ms);
        if let Taken::Granted(permit) = politeness
            .take(key, holder, rule.clone(), now)
            .await
            .expect("invariant: politeness take")
        {
            granted += 1;
            let _ = politeness
                .give_back(
                    permit,
                    rule.clone(),
                    Ending::Done,
                    now + Duration::from_millis(1),
                )
                .await
                .expect("invariant: politeness give_back");
        }
    }
    (granted, started.elapsed().as_secs_f64() * 1_000.0)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn bench_valkey(
    domains: usize,
    permits: usize,
    rule: SharedRule,
    url_override: Option<&str>,
) -> Value {
    let env_and_server = if url_override.is_some() {
        None
    } else {
        let env = TestEnv::new();
        let valkey = Valkey::start(&env);
        Some((env, valkey))
    };
    let url = url_override.map_or_else(
        || {
            env_and_server
                .as_ref()
                .expect("invariant: started valkey")
                .1
                .url()
        },
        ToOwned::to_owned,
    );

    let cfg = PolitenessStoreConfiguration::read(&json!({
        "namespace": "bench-politeness",
        "addressing": { "kind": "server", "url": url },
    }))
    .expect("invariant: valid valkey config");

    let work = CountedWork::default();
    let store = PolitenessStore::connect(&cfg, None)
        .await
        .expect("invariant: connect to Valkey PolitenessStore")
        .with_work(work.clone());

    let eval_before = env_and_server
        .as_ref()
        .map(|(_, v)| valkey_calls(v, "eval"));
    let evalsha_before = env_and_server
        .as_ref()
        .map(|(_, v)| valkey_calls(v, "evalsha"));

    let owner = TaskOwner::root(BlockingPolicy::Threads);
    let options = PolitenessOptions {
        work: work.clone(),
        ..PolitenessOptions::default()
    };
    let politeness = Politeness::open_store(
        store,
        &options,
        "bench-valkey-engine".to_owned(),
        Clock::system(),
        &owner,
    )
    .await
    .expect("invariant: open Valkey Politeness");

    let keys: Vec<String> = (0..domains.min(16))
        .map(|d| format!("valkey-{d}.bench.test"))
        .collect();
    let now_base = SystemTime::now();

    let del_holder = holder_for("bench-valkey-del", true);
    let (del_granted, del_ms) =
        run_async_permits(&politeness, &keys, &del_holder, &rule, now_base, permits, 5).await;

    let undel_holder = holder_for("bench-valkey-undel", false);
    let undel_count = permits.min(64);
    let undel_base = now_base + Duration::from_millis(u64::try_from(permits).unwrap_or(0) * 5);
    let (undel_granted, undel_ms) = run_async_permits(
        &politeness,
        &keys,
        &undel_holder,
        &rule,
        undel_base,
        undel_count,
        5,
    )
    .await;

    let eval_delta = env_and_server
        .as_ref()
        .map(|(_, v)| valkey_calls(v, "eval").saturating_sub(eval_before.unwrap_or(0)));
    let evalsha_delta = env_and_server
        .as_ref()
        .map(|(_, v)| valkey_calls(v, "evalsha").saturating_sub(evalsha_before.unwrap_or(0)));

    assert_eq!(del_granted, permits);
    assert_eq!(undel_granted, undel_count);
    assert_eq!(
        work.read(Row::PolitenessScriptSends),
        0,
        "steady-state Valkey Politeness must execute via EVALSHA with 0 NOSCRIPT reloads"
    );
    if let (Some(evals), Some(evalshas)) = (eval_delta, evalsha_delta) {
        assert_eq!(evals, 0, "Valkey must execute 0 raw EVAL commands");
        assert!(evalshas > 0, "Valkey must execute EVALSHA commands");
    }

    drop(politeness);
    owner.stop().await;

    json!({
        "domains": keys.len(),
        "delegated_permits": del_granted,
        "delegated_ms": del_ms,
        "undelegated_permits": undel_granted,
        "undelegated_ms": undel_ms,
        "eval_calls": eval_delta,
        "evalsha_calls": evalsha_delta,
        "script_reloads": work.read(Row::PolitenessScriptSends),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn bench_valkey_unsupported(_permits: usize, _url_override: Option<&str>) -> Value {
    json!({
        "skipped": true,
        "reason": "Valkey benchmark harness requires Linux or macOS",
    })
}

fn main() {
    let config = Config::from_args();
    let rule = real_domain_rule();
    let ram = bench_ram(config.domains, config.permits_ram, &rule);

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: tokio runtime builds");

    let sqlite = rt.block_on(bench_sqlite(
        config.domains,
        config.permits_sqlite,
        rule.clone(),
    ));
    let valkey = if config.skip_valkey {
        json!({ "skipped": true })
    } else {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            rt.block_on(bench_valkey(
                config.domains,
                config.permits_valkey,
                rule,
                config.valkey_url.as_deref(),
            ))
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            drop(rule);
            bench_valkey_unsupported(config.permits_valkey, config.valkey_url.as_deref())
        }
    };

    println!(
        "{}",
        json!({
            "suite": "goodfetch-politeness-domain-rule",
            "ram": ram,
            "sqlite": sqlite,
            "valkey_evalsha": valkey,
        })
    );
}
