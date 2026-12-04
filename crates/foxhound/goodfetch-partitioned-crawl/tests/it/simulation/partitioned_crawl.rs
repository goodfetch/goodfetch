//! Partitioned crawl forwarding and domain-ownership Simulation hosted on
//! production `coordinator.rs` handlers, `goodfetch-crawl` Run state, and
//! `transport` (`goodfetch_simulation::{listen, connect}`) under injected
//! `turmoil` network partitions and heals (ADRs 0054 and 0060, issue 248).
//!
//! Three real Foxhound Daemon hosts (`part-0`, `part-1`, `part-2`) run on
//! `turmoil`:
//! - `crawl.start` with `partitions = 3` runs production
//!   `start_partitioned_crawl`, distributing initial seeds across the three
//!   Partitions and attaching production `LivePartitionRouter` + bounded
//!   `spawn_forwarder` to every Partition's `goodfetch-crawl` Run state.
//! - Each Partition's handler discovers 18 URLs across ALL 9 domains (including
//!   cross-Partition links and intentional duplicates) and calls real
//!   `crawl_request.enqueue`.
//! - Remote-domain links flow through `LivePartitionRouter` -> bounded
//!   `CreditWindow` -> `PEER_FORWARD_LINKS` over `transport` -> production
//!   `ForwardLinksHandler` -> `CrawlRuntime::admit_forwarded`, retrying
//!   at-least-once across injected `Fault::Partition` windows.
//!
//! Invariants judged on every run from the real SQLite `run.sqlite` files:
//! 1. **Every discovered URL landed and succeeded in EXACTLY ONE Partition's
//!    Frontier** (`url -> set of admitting partitions` has size == 1).
//! 2. **No domain was admitted by two Partitions at once** (`domain -> set of
//!    admitting partitions` has size <= 1).
//! 3. Real cross-Partition forwarding and at-least-once retries occurred under
//!    partition faults.
#![expect(
    clippy::disallowed_methods,
    reason = "turmoil Simulation tests inspect SQLite run files and use deterministic clocks (ADR 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "simulation tracks one-shot discovery trigger per Partition across synchronous handler callbacks"
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use goodfetch_memory_site::resolve as memory_resolve;
use goodfetch_simulation::{Fault, Host, Injection, Simulation};
use goodfetch_test_support::{
    FaultPlan, FaultPlanAction, FaultPlanGenerator, FaultPlanStep, ObservationLog, Operation,
    Record, Replay, TestEnv, check_determinism, proptest_config_for,
};
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest_state_machine::ReferenceStateMachine;
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::{Value, json};

use super::harness::{HandlePlan, SimCluster, per_major_runs, start_member_host, unary_member_rpc};

const SCENARIO: &str = "partitioned_crawl";
const GENERATOR_VERSION: u32 = 2;
const PART_0: &str = "part-0";
const PART_1: &str = "part-1";
const PART_2: &str = "part-2";
const CRAWL_ID: &str = "sim-pc-1";
/// Post-`crawl.start` fault window bounds (milliseconds after `crawl.start`
/// completes): every Partition's second handled request enqueues its 18
/// cross-domain links around `+200..+310ms` regardless of turmoil's seeded
/// startup network latency, landing squarely inside `100..=450ms`.
const FAULT_WINDOW_START_MS: u64 = 100;
const FAULT_WINDOW_END_MS: u64 = 450;
const POST_FAULT_HEAL_MARGIN_MS: u64 = 50;

const DOMAINS: [&str; 9] = [
    "alpha.test",
    "beta.test",
    "gamma.test",
    "delta.test",
    "epsilon.test",
    "zeta.test",
    "eta.test",
    "theta.test",
    "iota.test",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Seen {
    Started { partitions: usize },
    Finished { total_succeeded: usize },
}

fn member_index(member: &str) -> u32 {
    match member {
        PART_0 => 0,
        PART_1 => 1,
        PART_2 => 2,
        _ => 0,
    }
}

/// Discovered `(domain, url)` pairs produced by Partition `partition`.
/// Every Partition discovers links across ALL 9 domains (including duplicates
/// discovered by other Partitions), exercising local admission, cross-Partition
/// forwarding, and Frontier duplicate suppression.
fn discovered_by(partition: u32) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (d_idx, domain) in DOMAINS.iter().enumerate() {
        let unique_page = partition * 10 + u32::try_from(d_idx).unwrap();
        out.push((
            (*domain).to_owned(),
            format!("https://{domain}/items/{unique_page}"),
        ));
        let shared_page = 100 + u32::try_from(d_idx).unwrap();
        out.push((
            (*domain).to_owned(),
            format!("https://{domain}/shared/{shared_page}"),
        ));
    }
    out
}

fn initial_seeds() -> Vec<Value> {
    let mut seeds = Vec::with_capacity(DOMAINS.len() * 5);
    for domain in DOMAINS {
        for idx in 1..=5_u32 {
            seeds.push(json!({
                "url": format!("https://{domain}/seed-{idx}"),
                "label": "page"
            }));
        }
    }
    seeds
}

fn all_expected_urls() -> BTreeSet<String> {
    let mut all: BTreeSet<String> = DOMAINS
        .iter()
        .flat_map(|domain| (1..=5_u32).map(move |idx| format!("https://{domain}/seed-{idx}")))
        .collect();
    all.extend((0..3).flat_map(discovered_by).map(|(_, url)| url));
    all
}

fn read_succeeded_from_run_file(run_file: &Path) -> Vec<(String, String)> {
    let Ok(conn) = Connection::open_with_flags(
        run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT url, COALESCE(domain_key, '') FROM work_items WHERE status = 'succeeded' ORDER BY position",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .map(|rows| rows.flatten().collect())
    .unwrap_or_default()
}

fn run_partitioned_crawl(
    seed: u64,
    start: SystemTime,
    mut injections: Vec<Injection>,
) -> Result<(ObservationLog<Seen>, u64, u64), String> {
    let temp = TestEnv::in_memory();
    let root = temp.folder().to_path_buf();

    // Each Partition discovers and enqueues its full batch of 18 cross-domain
    // URLs on its second handled request (around +200..+310ms after
    // `crawl.start` completes, squarely inside the post-start fault window).
    let seen_counts: Arc<Mutex<BTreeMap<String, usize>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let seen_counts_cb = Arc::clone(&seen_counts);
    let cluster = SimCluster::new(
        PART_0,
        &[PART_0, PART_1, PART_2],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let count = {
                let mut guard = seen_counts_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let entry = guard.entry(member.to_owned()).or_insert(0);
                *entry += 1;
                *entry
            };
            let enqueue = if count == 2 {
                discovered_by(member_index(member))
                    .into_iter()
                    .map(|(_, target_url)| (target_url, "page".to_owned()))
                    .collect()
            } else {
                Vec::new()
            };
            // Pace the first two handled requests at 130ms each so the second
            // request's 18 cross-domain URLs always enqueue squarely inside
            // the post-`crawl.start` 100..450ms partition window, while later
            // requests stay fast at 60ms.
            let delay = if count <= 2 {
                Duration::from_millis(130)
            } else {
                Duration::from_millis(60)
            };
            HandlePlan {
                delay,
                enqueue,
                record: json!({ "url": url, "member": member }),
            }
        }),
    );

    let log: Rc<RefCell<ObservationLog<Seen>>> = Rc::new(RefCell::new(ObservationLog::new()));
    let mut sim = Simulation::new(seed, start);

    let ready_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let all_ready = Arc::new(tokio::sync::Notify::new());
    let crawl_started = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stopped_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let all_stopped = Arc::new(tokio::sync::Notify::new());
    for (idx, name) in [(0_u64, PART_0), (1_u64, PART_1), (2_u64, PART_2)] {
        let dir = root.join(name);
        let c = cluster.clone();
        let ready_count = Arc::clone(&ready_count);
        let all_ready = Arc::clone(&all_ready);
        let stop_rx = stop_rx.clone();
        let stopped_count = Arc::clone(&stopped_count);
        let all_stopped = Arc::clone(&all_stopped);
        sim.host(name, move |host: Host| {
            let dir = dir.clone();
            let c = c.clone();
            let ready_count = Arc::clone(&ready_count);
            let all_ready = Arc::clone(&all_ready);
            let mut stop_rx = stop_rx.clone();
            let stopped_count = Arc::clone(&stopped_count);
            let all_stopped = Arc::clone(&all_stopped);
            async move {
                let running = start_member_host(name, seed.wrapping_add(idx + 1), dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                if ready_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 3 {
                    all_ready.notify_one();
                }
                while !*stop_rx.borrow() {
                    if stop_rx.changed().await.is_err() {
                        break;
                    }
                }
                running.shutdown().await;
                if stopped_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 3 {
                    all_stopped.notify_one();
                }
                Ok(())
            }
        });
    }

    let driver_log = Rc::clone(&log);
    let crawl_started_driver = Arc::clone(&crawl_started);
    sim.client("driver", move |host: Host| {
        let driver_log = Rc::clone(&driver_log);
        let ready_count = Arc::clone(&ready_count);
        let all_ready = Arc::clone(&all_ready);
        let stopped_count = Arc::clone(&stopped_count);
        let all_stopped = Arc::clone(&all_stopped);
        async move {
            while ready_count.load(std::sync::atomic::Ordering::SeqCst) < 3 {
                all_ready.notified().await;
            }
            host.clock().sleep(Duration::from_millis(20)).await;
            let start_params = json!({
                "run_id": CRAWL_ID,
                "partitions": 3,
                "seeds": initial_seeds(),
                "labels": { "page": {} },
                "datasets": [{ "name": "pages" }],
                "settings": {
                    "fetch": { "tier": "http" },
                    "frontier": { "learning": false },
                    "crawl": {
                        "scope": { "strategy": "all" },
                        "handler": { "concurrency": 1 }
                    },
                    "network": { "resolve": memory_resolve(DOMAINS) },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 1, "delay": 0 }
                    }
                }
            });
            let started = unary_member_rpc(host.owner(), PART_0, "crawl.start", start_params)
                .await
                .map_err(|e| format!("crawl.start failed: {e}"))?;
            crawl_started_driver.store(true, std::sync::atomic::Ordering::SeqCst);
            let part_count = started["partitions"].as_array().map_or(0, Vec::len);
            let at = host
                .clock()
                .wall()
                .duration_since(start)
                .unwrap_or_default()
                .as_millis();
            driver_log.borrow_mut().push(
                Record::new(
                    "driver",
                    Operation::Other(Seen::Started {
                        partitions: part_count,
                    }),
                )
                .at(u64::try_from(at).unwrap_or(u64::MAX)),
            );

            // Wait for network partitions to heal, forwarders to drain, and all
            // Partitions to finish, then read the aggregated Partitioned report.
            let deadline = host.clock().now() + Duration::from_millis(7500);
            let mut last_progress = Value::Null;
            loop {
                if let Ok(progress) = unary_member_rpc(
                    host.owner(),
                    PART_0,
                    "run.progress",
                    json!({ "run_id": CRAWL_ID }),
                )
                .await
                {
                    if progress["lifecycle"] == "finished" {
                        break;
                    }
                    last_progress = progress;
                }
                if host.clock().now() >= deadline {
                    return Err(
                        format!("crawl did not finish before deadline: {last_progress}").into(),
                    );
                }
                host.clock().sleep(Duration::from_millis(40)).await;
            }
            let report = unary_member_rpc(
                host.owner(),
                PART_0,
                "run.report",
                json!({ "run_id": CRAWL_ID }),
            )
            .await
            .map_err(|e| format!("run.report failed: {e}"))?;
            if report["lifecycle"] != "finished" {
                return Err(format!("crawl did not finish cleanly: {report}").into());
            }
            let _ = stop_tx.send(true);
            while stopped_count.load(std::sync::atomic::Ordering::SeqCst) < 3 {
                all_stopped.notified().await;
            }
            Ok(())
        }
    });

    // Advance deterministically until `crawl.start` has registered, prepared,
    // and started all three Partitions, then anchor all injected faults and
    // the post-window heal relative to `started_at`. This prevents seeded
    // turmoil startup latency from pushing `crawl.start` into the partition
    // window or pushing cross-domain forwarding past the heal.
    while !crawl_started.load(std::sync::atomic::Ordering::SeqCst) {
        match sim.step() {
            Ok(true) => {
                return Err("simulation finished before fault injection started".to_owned());
            }
            Ok(false) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let started_at = sim.elapsed();
    let mut max_offset = Duration::from_millis(FAULT_WINDOW_END_MS);
    for injection in &mut injections {
        max_offset = max_offset.max(injection.at);
        injection.at += started_at;
    }
    // Heal every pair after the fault window so bounded at-least-once
    // forwarding drains cleanly while all three Partitions are still live.
    let heal_at = started_at + max_offset + Duration::from_millis(POST_FAULT_HEAL_MARGIN_MS);
    for (a, b) in [(PART_0, PART_1), (PART_0, PART_2), (PART_1, PART_2)] {
        injections.push(Injection {
            at: heal_at,
            host: a.to_owned(),
            fault: Fault::Heal { peer: b.to_owned() },
        });
    }
    sim.run_injecting(injections)
        .map_err(|error| error.to_string())?;
    drop(sim);

    // Inspect the REAL SQLite `run.sqlite` files written by all three Partitions.
    let mut url_admitters: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    let mut domain_admitters: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
    for (part_idx, name) in [(0_u32, PART_0), (1_u32, PART_1), (2_u32, PART_2)] {
        let run_file = per_major_runs(&root, name)
            .join(format!("{CRAWL_ID}-p{part_idx}"))
            .join("run.sqlite");
        for (url, domain_key) in read_succeeded_from_run_file(&run_file) {
            url_admitters.entry(url).or_default().insert(part_idx);
            if !domain_key.is_empty() {
                domain_admitters
                    .entry(domain_key)
                    .or_default()
                    .insert(part_idx);
            }
        }
    }

    // Invariant 1: every discovered URL landed and succeeded in EXACTLY ONE Frontier.
    let expected = all_expected_urls();
    let missing: Vec<&String> = expected
        .iter()
        .filter(|u| url_admitters.get(*u).map_or(0, BTreeSet::len) != 1)
        .collect();
    if !missing.is_empty() {
        let mut counts_per_part = Vec::new();
        for (part_idx, name) in [(0_u32, PART_0), (1_u32, PART_1), (2_u32, PART_2)] {
            let run_file = per_major_runs(&root, name)
                .join(format!("{CRAWL_ID}-p{part_idx}"))
                .join("run.sqlite");
            let total_rows: i64 = Connection::open_with_flags(
                &run_file,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()
            .and_then(|c| {
                c.query_row("SELECT count(*) FROM work_items", [], |r| r.get(0))
                    .ok()
            })
            .unwrap_or(0);
            let non_ok: Vec<(String, String)> = Connection::open_with_flags(
                &run_file,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()
            .and_then(|c| {
                let mut s = c
                    .prepare(
                        "SELECT url, status FROM work_items WHERE status <> 'succeeded' LIMIT 5",
                    )
                    .ok()?;
                Some(
                    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                        .ok()?
                        .flatten()
                        .collect(),
                )
            })
            .unwrap_or_default();
            counts_per_part.push(format!("p{part_idx}:rows={total_rows},non_ok={non_ok:?}"));
        }
        return Err(format!(
            "missing {} of {} URLs (first 5: {:?}); fwd={}, retries={}, last_err={:?}; parts={:?}",
            missing.len(),
            expected.len(),
            &missing[..missing.len().min(5)],
            cluster.forwarded_batches(),
            cluster.forward_retries(),
            cluster.last_forward_err(),
            counts_per_part
        ));
    }
    if url_admitters.len() != expected.len() {
        return Err(format!(
            "admitted URL count {} != expected {}",
            url_admitters.len(),
            expected.len()
        ));
    }

    // Invariant 2: NO domain is admitted by two Partitions at once.
    for (domain, admitters) in &domain_admitters {
        if admitters.len() > 1 {
            return Err(format!(
                "domain `{domain}` was admitted by multiple Partitions: {admitters:?}"
            ));
        }
    }

    log.borrow_mut().push(
        Record::new(
            "driver",
            Operation::Other(Seen::Finished {
                total_succeeded: url_admitters.len(),
            }),
        )
        .at(4500),
    );
    let forwarded = cluster.forwarded_batches();
    let retries = cluster.forward_retries();
    let Ok(log) = Rc::try_unwrap(log) else {
        panic!("the hosts are done with the log");
    };
    Ok((log.into_inner(), forwarded, retries))
}

struct PartitionedCrawlFaults;

impl ReferenceStateMachine for PartitionedCrawlFaults {
    type State = u64;
    type Transition = FaultPlanStep;

    fn init_state() -> BoxedStrategy<u64> {
        Just(FAULT_WINDOW_START_MS).boxed()
    }

    fn transitions(now: &u64) -> BoxedStrategy<FaultPlanStep> {
        const PAIRS: [(&str, &str); 3] = [(PART_0, PART_1), (PART_0, PART_2), (PART_1, PART_2)];
        let now = *now;
        (
            0..90_u64,
            prop::sample::select(PAIRS.as_slice()),
            prop::bool::ANY,
        )
            .prop_map(move |(after, (host, peer), partition)| FaultPlanStep {
                at: (now + after).min(FAULT_WINDOW_END_MS),
                host: host.to_owned(),
                action: if partition {
                    FaultPlanAction::Partition {
                        peer: peer.to_owned(),
                    }
                } else {
                    FaultPlanAction::Heal {
                        peer: peer.to_owned(),
                    }
                },
            })
            .boxed()
    }

    fn apply(_now: u64, step: &FaultPlanStep) -> u64 {
        step.at
    }

    fn preconditions(now: &u64, step: &FaultPlanStep) -> bool {
        step.at >= *now
    }
}

fn generator(env: &TestEnv) -> FaultPlanGenerator {
    let committed = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/it/simulation/fixtures/fault_plans")
        .join(SCENARIO);
    FaultPlanGenerator::new(env, SCENARIO, GENERATOR_VERSION)
        .with_committed_plans(&committed)
        .with_config(Config {
            failure_persistence: None,
            ..proptest_config_for(env.suite(), Simulation::fault_plan_seed(env.seed()))
        })
}

fn injections(plan: &FaultPlan) -> Result<Vec<Injection>, String> {
    if plan.generator_version != GENERATOR_VERSION {
        return Err(format!(
            "unsupported {SCENARIO} fault plan generator_version {}; expected {GENERATOR_VERSION}",
            plan.generator_version
        ));
    }
    plan.steps
        .iter()
        .map(|step| {
            let fault = match &step.action {
                FaultPlanAction::Partition { peer } => Fault::Partition { peer: peer.clone() },
                FaultPlanAction::Heal { peer } => Fault::Heal { peer: peer.clone() },
                other => return Err(format!("partitioned_crawl scenario injects no {other:?}")),
            };
            Ok(Injection {
                at: Duration::from_millis(step.at),
                host: step.host.clone(),
                fault,
            })
        })
        .collect()
}

/// Deterministic replay under an injected inter-Partition network partition:
/// remote links retry through production `spawn_forwarder` until the partition
/// heals, every discovered URL lands in exactly one real `run.sqlite` Frontier,
/// and no domain is admitted by two Partitions at once.
///
/// Covers: story:3-116, story:3-117
#[test]
fn partitioned_crawl_simulation_is_deterministic_and_recovers_after_partition() {
    let env = TestEnv::new();
    let sample = || {
        vec![
            Injection {
                at: Duration::from_millis(FAULT_WINDOW_START_MS),
                host: PART_0.to_owned(),
                fault: Fault::Partition {
                    peer: PART_1.to_owned(),
                },
            },
            Injection {
                at: Duration::from_millis(FAULT_WINDOW_END_MS),
                host: PART_0.to_owned(),
                fault: Fault::Heal {
                    peer: PART_1.to_owned(),
                },
            },
        ]
    };
    let checked = check_determinism([env.seed()], |seed| {
        let (log, forwarded, retries) =
            run_partitioned_crawl(seed, env.start_time(), sample()).unwrap();
        assert!(
            forwarded >= 1,
            "must forward remote-domain links over transport peer link"
        );
        assert!(
            retries >= 1,
            "partitioned peer link must trigger production at-least-once retry"
        );
        Replay::new(&log, &[])
    });
    assert_eq!(checked, Ok(()));
}

/// Regression for T3 Run #3 seeds `3993473728557490` and `3993473728557496`,
/// whose seeded turmoil startup latency exceeded a fixed 450ms partition mark
/// and previously cut `part-0 <-> part-2` mid-`crawl.start`. Anchoring the
/// fault window to `crawl.start` completion ensures startup finishes cleanly
/// and `part-0 <-> part-2` partitions exercise real at-least-once forwarding
/// retries before healing.
///
/// Covers: story:3-116, story:3-117
#[test]
fn partitioned_crawl_recovers_on_high_latency_startup_seeds() {
    let env = TestEnv::new();
    let partition_part2 = || {
        vec![
            Injection {
                at: Duration::from_millis(FAULT_WINDOW_START_MS),
                host: PART_0.to_owned(),
                fault: Fault::Partition {
                    peer: PART_2.to_owned(),
                },
            },
            Injection {
                at: Duration::from_millis(FAULT_WINDOW_END_MS),
                host: PART_0.to_owned(),
                fault: Fault::Heal {
                    peer: PART_2.to_owned(),
                },
            },
        ]
    };
    let checked = check_determinism([3_993_473_728_557_490, 3_993_473_728_557_496], |seed| {
        let (log, forwarded, retries) =
            run_partitioned_crawl(seed, env.start_time(), partition_part2()).unwrap();
        assert!(
            forwarded >= 1,
            "must forward remote-domain links over transport peer link on seed {seed}"
        );
        assert!(
            retries >= 1,
            "partitioned part-0 <-> part-2 link must trigger production at-least-once retry on seed {seed}"
        );
        Replay::new(&log, &[])
    });
    assert_eq!(checked, Ok(()));
}

/// Generated partition schedules over `partitioned_crawl` always deliver every
/// discovered URL to exactly one real `run.sqlite` Frontier and never admit any
/// domain on two Partitions at once.
///
/// Covers: story:3-116, story:3-117
#[test]
fn partitioned_crawl_invariants_hold_under_fault_plans() {
    let env = TestEnv::new();
    let checked = generator(&env).check::<PartitionedCrawlFaults, _>(1..6, |plan| {
        run_partitioned_crawl(plan.seed, env.start_time(), injections(plan)?).map(drop)
    });
    if let Err(failure) = checked {
        panic!("{failure}");
    }
}

#[test]
fn injections_rejects_mismatched_generator_version() {
    let stale = FaultPlan {
        seed: 1,
        generator_version: 1,
        steps: Vec::new(),
    };
    let err = injections(&stale).expect_err("v1 fault plan must be rejected");
    assert!(
        err.contains('1') && err.contains(&GENERATOR_VERSION.to_string()),
        "error should name both versions: {err}"
    );
}
