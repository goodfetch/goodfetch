//! Partition handoff Simulation hosted on production `coordinator.rs` handlers,
//! `goodfetch-crawl` Run state, `PartitionAdoptHook`, and `transport`
//! (`goodfetch_simulation::{listen, connect}`) with zero hand-emitted
//! `goodfetch::partition` trace events (ADRs 0054, 0055, 0060 and 0087,
//! issue 249).
//!
//! Three real Foxhound Daemon hosts (`lead`, `worker-a`, `worker-b`) run on
//! `turmoil`:
//! 1. Epoch 1 starts a 2-Partition crawl on `lead` and `worker-a` across 6
//!    domains (3 URLs each) via real `crawl.start`, attaching real
//!    `partition_domain_state` and a `RunIndex` Wall allowance `RefetchStopped`
//!    to `walled.test`'s initial owner.
//! 2. Membership addition (`worker-b` joins) calls production
//!    `PartitionMembershipHook::on_member_added` on `lead`: publishes Epoch 2,
//!    fences ONLY domains won by `worker-b`, drains live in-flight fetches to
//!    0, transfers pending URLs / seen fingerprints / Wall allowance state over
//!    `transport`, waits for ack, and activates `worker-b` ONLY after ack.
//! 3. A stale `PEER_FORWARD_LINKS` request routed under Epoch 1 arrives at an
//!    old owner and is re-routed by production `ForwardLinksHandler` under
//!    Epoch 2 to `worker-b`.
//! 4. Membership removal (`worker-a` leaves) calls production
//!    `PartitionMembershipHook::on_removal_drain` (live fenced handoff at
//!    Epoch 3), and an offline `runs adopt` check drives production
//!    `PartitionAdoptHook::try_adopt_folder` on a kept volume folder.
//!
//! Invariants judged on every run:
//! - **No domain is fetched by two Partitions at once** (`concurrent_fetch_violations == 0`).
//! - **No already-seen URL is re-fetched after handoff** (`duplicate_fetches == 0`).
//! - **Per-domain state (Wall allowance refetch stop + `partition_domain_state`)
//!   moves with the domain key** to its final owner.
//! - **Every `goodfetch::partition` transition comes from production code and
//!   matches `PartitionHandoff.tla`**.
#![expect(
    clippy::disallowed_methods,
    reason = "turmoil Simulation tests inspect SQLite state and use seeded Entropy (ADR 0059 and 0060)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "simulation tracks fetch overlap intervals across synchronous handler callbacks without holding locks across await"
)]

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use goodfetch_crawl::partition::DomainHandoffSnapshot;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::{AdoptHookOutcome, AdoptPeerClient, GroupPeer, RefetchStopped, RunIndex};
use goodfetch_memory_site::resolve as memory_resolve;
use goodfetch_partitioned_crawl::forwarding::{
    ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, PEER_FORWARD_LINKS,
};
use goodfetch_partitioned_crawl::handoff::{
    HandoffDomainRequest, PEER_HANDOFF_DOMAIN, TARGET, TransferredRefetchStop, attach_domain_state,
    compute_moves, map_with_added_member, map_without_member, read_domain_state,
};
use goodfetch_partitioned_crawl::rendezvous::{PartitionMap, PartitionSlot};
use goodfetch_partitioned_crawl::store::PartitionedCrawlRecord;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::run::RunId;
use goodfetch_simulation::{Fault, Host, Injection, Simulation};
use goodfetch_test_support::{
    CapturedLog, ObservationLog, Operation, Record, Replay, TestEnv, check_determinism,
    model_trace, model_traces,
};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tracing_subscriber::layer::SubscriberExt as _;

use super::harness::{
    HandlePlan, PEER_PORT, SimCluster, per_major_run_index, per_major_runs, start_member_host,
    unary_member_rpc,
};

const SCENARIO: &str = "partition_handoff";
const MODEL: &str = "partition-handoff";
const LEAD: &str = "lead";
const WORKER_A: &str = "worker-a";
const WORKER_B: &str = "worker-b";
const CRAWL_ID: &str = "sim-ph-1";

const DOMAINS: [&str; 6] = [
    "alpha.test",
    "beta.test",
    "gamma.test",
    "delta.test",
    "epsilon.test",
    "walled.test",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Seen {
    Started { partitions: usize },
    MemberAdded { member: String },
    ForwardRerouted { rerouted: usize },
    MemberRemoved { member: String },
    Finished,
}

#[derive(Default)]
struct FetchTracker {
    active_by_domain: BTreeMap<String, BTreeSet<String>>,
    concurrent_fetch_violations: u64,
    fetched_urls: BTreeMap<String, u64>,
}

struct HandoffRun {
    log: ObservationLog<Seen>,
    trace: Vec<u8>,
    concurrent_fetch_violations: u64,
    duplicate_fetches: u64,
    rerouted_forwards: usize,
    walled_stop_present_on_final_owner: bool,
    walled_state_preserved: bool,
}

fn initial_seeds() -> Vec<Value> {
    let mut seeds = Vec::with_capacity(DOMAINS.len() * 5);
    for domain in DOMAINS {
        for page in 1..=5_u32 {
            seeds.push(json!({
                "url": format!("https://{domain}/page-{page}"),
                "label": "page"
            }));
        }
    }
    seeds
}

fn initial_map() -> PartitionMap {
    PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: LEAD.to_owned(),
                run_id: RunId::parse(&format!("{CRAWL_ID}-p0")).unwrap(),
                peer_address: format!("{LEAD}:{PEER_PORT}"),
            },
            PartitionSlot {
                partition: 1,
                member: WORKER_A.to_owned(),
                run_id: RunId::parse(&format!("{CRAWL_ID}-p1")).unwrap(),
                peer_address: format!("{WORKER_A}:{PEER_PORT}"),
            },
        ],
    )
}

fn run_handoff_simulation(
    seed: u64,
    start: SystemTime,
    injections: Vec<Injection>,
) -> Result<HandoffRun, String> {
    let temp = TestEnv::new();
    let root = temp.folder().to_path_buf();

    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let tracker = Arc::new(Mutex::new(FetchTracker::default()));
    let t_start = Arc::clone(&tracker);
    let t_end = Arc::clone(&tracker);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            HandlePlan {
                // Keep fetches genuinely in flight when membership changes fire.
                delay: Duration::from_millis(80),
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    )
    .with_fetch_observers(
        Arc::new(move |member, domain, _url| {
            let mut guard = t_start.lock().unwrap_or_else(PoisonError::into_inner);
            let active = guard.active_by_domain.entry(domain.to_owned()).or_default();
            active.insert(member.to_owned());
            if active.len() > 1 {
                guard.concurrent_fetch_violations += 1;
            }
        }),
        Arc::new(move |member, domain, url| {
            let mut guard = t_end.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(active) = guard.active_by_domain.get_mut(domain) {
                active.remove(member);
            }
            *guard.fetched_urls.entry(url.to_owned()).or_insert(0) += 1;
        }),
    );

    let log: Rc<RefCell<ObservationLog<Seen>>> = Rc::new(RefCell::new(ObservationLog::new()));
    let rerouted_forwards = Arc::new(Mutex::new(0_usize));
    let trigger_add = Arc::new(Notify::new());
    let done_add = Arc::new(Notify::new());
    let trigger_leave = Arc::new(Notify::new());
    let done_leave = Arc::new(Notify::new());

    let map1 = initial_map();
    let walled_initial_owner = map1.owner_of("walled.test").clone();
    let (map2, _) = map_with_added_member(
        &map1,
        &RunId::parse(CRAWL_ID).unwrap(),
        WORKER_B.to_owned(),
        format!("{WORKER_B}:{PEER_PORT}"),
    )
    .unwrap();
    let map3 = map_without_member(&map2, WORKER_A).unwrap();
    let walled_final_owner = map3.owner_of("walled.test").clone();
    let domain_list: Vec<String> = DOMAINS.iter().map(|d| (*d).to_owned()).collect();
    let add_moves = compute_moves(&map1, &map2, &domain_list);

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(seed, start);

        // Lead host: runs real Engine + handles `on_member_added("worker-b")`
        // + sends stale epoch-1 forward to exercise production `ForwardLinksHandler`.
        {
            let dir = root.join(LEAD);
            let c = cluster.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let rerouted_count = Arc::clone(&rerouted_forwards);
            let add_moves = add_moves.clone();
            let walled_init = walled_initial_owner.clone();
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let c = c.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let rerouted_count = Arc::clone(&rerouted_count);
                let add_moves = add_moves.clone();
                let walled_init = walled_init.clone();
                async move {
                    let running =
                        start_member_host(LEAD, seed.wrapping_add(1), dir, &host, c.clone())
                            .await
                            .map_err(|e| format!("{e}"))?;
                    trigger_add.notified().await;

                    // Attach Wall allowance refetch stop on Lead if Lead initially
                    // owns `walled.test`.
                    if walled_init.member == LEAD {
                        let _ = running
                            .run_index
                            .record_transferred_refetch_stop(RefetchStopped {
                                domain: "walled.test".to_owned(),
                                first_stopped: start,
                                last_run: walled_init.run_id.clone(),
                                cause: "challenge".to_owned(),
                                project_file: None,
                            })
                            .await;
                    }

                    // 1. Add `worker-b` through production `PartitionMembershipHook`.
                    c.add_member(WORKER_B);
                    let ctx = running.membership_context(&host);
                    for hook in running.hooks.iter() {
                        hook.on_member_added(
                            WORKER_B.to_owned(),
                            format!("{WORKER_B}:{PEER_PORT}"),
                            ctx.clone(),
                        )
                        .await;
                    }

                    // 2. Send a stale Epoch-1 `PEER_FORWARD_LINKS` frame to an old
                    //    owner for a domain that moved to `worker-b` -> production
                    //    `ForwardLinksHandler` re-routes it under Epoch 2!
                    if let Some(moved) = add_moves.first() {
                        let stale_req = ForwardLinksRequest {
                            partitioned_crawl_id: RunId::parse(CRAWL_ID).unwrap(),
                            target_partition: moved.from_partition,
                            target_run_id: moved.from_run_id.clone(),
                            sender_partition: 0,
                            sender_run_epoch: 1,
                            partition_map_epoch: 1,
                            credits_requested: 4,
                            links: vec![ForwardedLink {
                                url: format!("https://{}/rerouted-1", moved.domain_key),
                                label: "page".to_owned(),
                                payload: None,
                                method: HttpMethod::get(),
                                body: None,
                                key: None,
                                priority: 0,
                                forefront: false,
                                domain_key: moved.domain_key.clone(),
                            }],
                        };
                        let raw = goodfetch_engine::GroupPeer::call_member_extension(
                            running.peer.as_ref(),
                            moved.from_member.clone(),
                            format!("{}:{PEER_PORT}", moved.from_member),
                            PEER_FORWARD_LINKS.to_owned(),
                            serde_json::to_value(&stale_req).unwrap(),
                        )
                        .await
                        .map_err(|e| format!("stale forward failed: {e}"))?;
                        let resp: ForwardLinksResponse = serde_json::from_value(raw)
                            .map_err(|e| format!("decode stale forward response: {e}"))?;
                        *rerouted_count
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner) += resp.rerouted;
                    }
                    done_add.notify_one();

                    host.clock().sleep(Duration::from_millis(8000)).await;
                    Ok(())
                }
            });
        }

        // Worker A host: runs real Engine + handles `on_removal_drain("worker-a")`.
        {
            let dir = root.join(WORKER_A);
            let c = cluster.clone();
            let trigger_leave = Arc::clone(&trigger_leave);
            let done_leave = Arc::clone(&done_leave);
            let walled_init = walled_initial_owner.clone();
            sim.host(WORKER_A, move |host: Host| {
                let dir = dir.clone();
                let c = c.clone();
                let trigger_leave = Arc::clone(&trigger_leave);
                let done_leave = Arc::clone(&done_leave);
                let walled_init = walled_init.clone();
                async move {
                    let running =
                        start_member_host(WORKER_A, seed.wrapping_add(2), dir, &host, c.clone())
                            .await
                            .map_err(|e| format!("{e}"))?;
                    // Wait until start has created `run.sqlite`, then attach
                    // Wall allowance refetch stop if Worker A initially owns `walled.test`.
                    host.clock().sleep(Duration::from_millis(45)).await;
                    if walled_init.member == WORKER_A {
                        let _ = running
                            .run_index
                            .record_transferred_refetch_stop(RefetchStopped {
                                domain: "walled.test".to_owned(),
                                first_stopped: start,
                                last_run: walled_init.run_id.clone(),
                                cause: "challenge".to_owned(),
                                project_file: None,
                            })
                            .await;
                    }

                    trigger_leave.notified().await;
                    let ctx = running.membership_context(&host);
                    let deadline = host.clock().now() + Duration::from_secs(3);
                    for hook in running.hooks.iter() {
                        let _ = hook
                            .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                            .await;
                    }
                    c.remove_member(WORKER_A);
                    done_leave.notify_one();

                    host.clock().sleep(Duration::from_millis(8000)).await;
                    Ok(())
                }
            });
        }

        // Worker B host: joins mid-crawl and receives fenced handoffs.
        {
            let dir = root.join(WORKER_B);
            let c = cluster.clone();
            sim.host(WORKER_B, move |host: Host| {
                let dir = dir.clone();
                let c = c.clone();
                async move {
                    let _running = start_member_host(WORKER_B, seed.wrapping_add(3), dir, &host, c)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    host.clock().sleep(Duration::from_millis(8000)).await;
                    Ok(())
                }
            });
        }

        // Coordinator driver client orchestrating start -> add -> leave -> report.
        {
            let driver_log = Rc::clone(&log);
            let root = root.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let trigger_leave = Arc::clone(&trigger_leave);
            let done_leave = Arc::clone(&done_leave);
            let rerouted_count = Arc::clone(&rerouted_forwards);
            let walled_init = walled_initial_owner.clone();
            sim.client("driver", move |host: Host| {
                let driver_log = Rc::clone(&driver_log);
                let root = root.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let trigger_leave = Arc::clone(&trigger_leave);
                let done_leave = Arc::clone(&done_leave);
                let rerouted_count = Arc::clone(&rerouted_count);
                let walled_init = walled_init.clone();
                async move {
                    let record = |seen: Seen| {
                        let at = host
                            .clock()
                            .wall()
                            .duration_since(start)
                            .unwrap_or_default()
                            .as_millis();
                        driver_log.borrow_mut().push(
                            Record::new("driver", Operation::Other(seen))
                                .at(u64::try_from(at).unwrap_or(u64::MAX)),
                        );
                    };

                    host.clock().sleep(Duration::from_millis(25)).await;
                    let start_params = json!({
                        "run_id": CRAWL_ID,
                        "partitions": 2,
                        "seeds": initial_seeds(),
                        "labels": { "page": {} },
                        "datasets": [{ "name": "pages" }],
                        "settings": {
                            "fetch": { "tier": "http" },
                            "frontier": { "learning": false },
                            "run_state": { "durability": "full" },
                            "crawl": {
                                "scope": { "strategy": "all" },
                                "handler": { "concurrency": 2 }
                            },
                            "network": { "resolve": memory_resolve(DOMAINS) },
                            "politeness": {
                                "sharing": "run",
                                "domain": { "concurrency": 1, "delay": 0 }
                            }
                        }
                    });
                    let started = unary_member_rpc(host.owner(), LEAD, "crawl.start", start_params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    record(Seen::Started {
                        partitions: started["partitions"].as_array().map_or(0, Vec::len),
                    });

                    // Attach real `partition_domain_state` for `walled.test` on its
                    // initial owner's `run.sqlite` while Epoch-1 fetches are in flight.
                    host.clock().sleep(Duration::from_millis(35)).await;
                    let walled_run_file = per_major_runs(&root, &walled_init.member)
                        .join(walled_init.run_id.as_str())
                        .join("run.sqlite");
                    let conn = Connection::open(&walled_run_file)
                        .map_err(|e| format!("open walled run.sqlite: {e}"))?;
                    conn.busy_timeout(Duration::from_secs(5))
                        .map_err(|e| format!("set busy_timeout: {e}"))?;
                    attach_domain_state(
                        &conn,
                        "walled.test",
                        "wall_allowance",
                        &json!({ "refetch_stopped": true }),
                    )
                    .map_err(|e| format!("attach_domain_state failed: {e}"))?;
                    drop(conn);

                    // Trigger Epoch 2 (`worker-b` joins + stale Epoch-1 forward).
                    trigger_add.notify_one();
                    done_add.notified().await;
                    record(Seen::MemberAdded {
                        member: WORKER_B.to_owned(),
                    });
                    let rerouted = *rerouted_count
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    record(Seen::ForwardRerouted { rerouted });

                    host.clock().sleep(Duration::from_millis(55)).await;

                    // Trigger Epoch 3 (`worker-a` leaves via `on_removal_drain`).
                    trigger_leave.notify_one();
                    done_leave.notified().await;
                    record(Seen::MemberRemoved {
                        member: WORKER_A.to_owned(),
                    });

                    // Wait for all remaining work items on surviving Partitions to finish.
                    let deadline = host.clock().now() + Duration::from_millis(5500);
                    let mut last_progress = Value::Null;
                    loop {
                        if let Ok(progress) = unary_member_rpc(
                            host.owner(),
                            LEAD,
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
                            return Err(format!(
                                "handoff crawl did not finish before deadline: {last_progress}"
                            )
                            .into());
                        }
                        host.clock().sleep(Duration::from_millis(40)).await;
                    }
                    let report = unary_member_rpc(
                        host.owner(),
                        LEAD,
                        "run.report",
                        json!({ "run_id": CRAWL_ID }),
                    )
                    .await
                    .map_err(|e| format!("run.report failed: {e}"))?;
                    if report["lifecycle"] != "finished" {
                        return Err(format!("crawl did not finish cleanly: {report}").into());
                    }
                    record(Seen::Finished);
                    Ok(())
                }
            });
        }

        sim.run_injecting(injections)
    });
    outcome.map_err(|e| format!("{e}"))?;

    // Check `walled.test` Wall allowance refetch stop + `partition_domain_state`
    // on its final owner (`walled_final_owner`) in real SQLite!
    let final_index_path = per_major_run_index(&root, &walled_final_owner.member);
    let walled_stop_present_on_final_owner =
        RunIndex::read_refetch_stops_file(&final_index_path, &walled_final_owner.run_id)
            .iter()
            .any(|s| s.domain == "walled.test" && s.cause == "challenge");
    let final_run_file = per_major_runs(&root, &walled_final_owner.member)
        .join(walled_final_owner.run_id.as_str())
        .join("run.sqlite");
    let walled_state_preserved = Connection::open_with_flags(
        &final_run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()
    .and_then(|conn| {
        read_domain_state(&conn, "walled.test", "wall_allowance")
            .ok()
            .flatten()
    })
    .is_some_and(|v| v["refetch_stopped"] == true);

    let (concurrent_fetch_violations, duplicate_fetches) = {
        let guard = tracker.lock().unwrap_or_else(PoisonError::into_inner);
        let dups = guard
            .fetched_urls
            .values()
            .filter(|&&count| count > 1)
            .count() as u64;
        (guard.concurrent_fetch_violations, dups)
    };
    let rerouted = *rerouted_forwards
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Ok(log) = Rc::try_unwrap(log) else {
        panic!("the hosts are done with the log");
    };

    Ok(HandoffRun {
        log: log.into_inner(),
        trace: captured.written(),
        concurrent_fetch_violations,
        duplicate_fetches,
        rerouted_forwards: rerouted,
        walled_stop_present_on_final_owner,
        walled_state_preserved,
    })
}

fn drawn_faults(seed: u64) -> Vec<Injection> {
    let mut entropy = Entropy::seeded(seed);
    let mut injections = Vec::new();
    let cut = Duration::from_millis(80 + entropy.next_u64() % 100);
    injections.push(Injection {
        at: cut,
        host: WORKER_A.to_owned(),
        fault: Fault::Partition {
            peer: WORKER_B.to_owned(),
        },
    });
    injections.push(Injection {
        at: cut + Duration::from_millis(70),
        host: WORKER_A.to_owned(),
        fault: Fault::Heal {
            peer: WORKER_B.to_owned(),
        },
    });
    injections
}

fn keep(folder: &Path, file: &str, contents: &str) {
    std::fs::create_dir_all(folder).expect("model trace folder");
    std::fs::write(folder.join(file), contents).expect("write model trace");
}

/// Partition handoff hosted on production `coordinator.rs` handlers,
/// `goodfetch-crawl` Run state, and `transport` under member addition, stale
/// forward re-routing, member removal, and network partitions: no domain is
/// ever fetched by two Partitions at once, seen fingerprints prevent duplicate
/// fetches, Wall allowance per-domain state follows the domain key to its final
/// owner, and production `goodfetch::partition` transitions cover the full
/// `PartitionHandoff.tla` lifecycle.
///
/// Covers: story:3-118
#[test]
fn partition_handoff_preserves_single_owner_and_state_under_membership_changes_and_partitions() {
    let env = TestEnv::new();
    let run = run_handoff_simulation(env.seed(), env.start_time(), drawn_faults(env.seed()))
        .expect("partition handoff simulation succeeds");

    assert_eq!(
        run.concurrent_fetch_violations, 0,
        "no domain may ever be fetched by two Partitions at once"
    );
    assert_eq!(
        run.duplicate_fetches, 0,
        "transferred seen fingerprints must prevent re-fetching already-seen URLs"
    );
    assert!(
        run.rerouted_forwards > 0,
        "stale forward under epoch 1 must be re-routed under epoch 2 by production ForwardLinksHandler"
    );
    assert!(
        run.walled_stop_present_on_final_owner,
        "Wall allowance refetch stop must move with `walled.test` to its final owner"
    );
    assert!(
        run.walled_state_preserved,
        "attached `partition_domain_state` must move with `walled.test`"
    );

    let trace = String::from_utf8(run.trace).unwrap();
    let transitions: BTreeSet<String> = trace
        .lines()
        .map(|line| {
            let val: Value = serde_json::from_str(line).unwrap();
            val["transition"].as_str().unwrap().to_owned()
        })
        .collect();
    for expected in [
        "assign_initial",
        "publish_map",
        "fence_domain",
        "drain_inflight",
        "send_handoff",
        "ack_handoff",
        "admit_domain",
        "start_fetch",
        "finish_fetch",
        "reroute_forward",
    ] {
        assert!(
            transitions.contains(expected),
            "expected production `{expected}` transition in trace; got {transitions:?}"
        );
    }

    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!("{SCENARIO}-seed-{}.ndjson", env.seed()),
            &trace,
        );
    }
}

/// Offline `runs adopt` drives production `PartitionAdoptHook::try_adopt_folder`
/// over `transport`, emitting `fence_domain` -> `adopt_handoff` -> `admit_domain`
/// matching `PartitionHandoff.tla`.
///
/// Covers: story:3-118
#[test]
fn partition_adopt_hook_emits_tla_compliant_trace_over_transport() {
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), env.start_time());
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: Duration::from_millis(5),
                enqueue: Vec::new(),
                record: json!({
                    "url": req_params["crawl_request"]["url"],
                    "member": member
                }),
            }),
        );
        let base_seed = env.seed();
        let ready = Arc::new(Notify::new());
        let ready_lead = Arc::clone(&ready);
        let root_lead = root.clone();
        let c_lead = cluster.clone();
        sim.host(LEAD, move |host: Host| {
            let dir = root_lead.join(LEAD);
            let root_for_adopt = root_lead.clone();
            let c = c_lead.clone();
            let ready = Arc::clone(&ready_lead);
            async move {
                let running = start_member_host(LEAD, base_seed.wrapping_add(11), dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                ready.notified().await;
                let kept_folder = per_major_runs(&root_for_adopt, WORKER_A).join("sim-adopt-1-p1");
                let hook = running
                    .adopt_hooks
                    .first()
                    .expect("PartitionAdoptHook registered");
                let res = hook
                    .try_adopt_folder(
                        kept_folder,
                        Some(WORKER_A.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("try_adopt_folder failed: {e}"))?;
                assert!(matches!(res, AdoptHookOutcome::Handled { .. }), "{res:?}");
                host.clock().sleep(Duration::from_millis(500)).await;
                Ok(())
            }
        });

        let root_a = root.clone();
        let c_a = cluster.clone();
        sim.host(WORKER_A, move |host: Host| {
            let dir = root_a.join(WORKER_A);
            let c = c_a.clone();
            async move {
                let _running =
                    start_member_host(WORKER_A, base_seed.wrapping_add(12), dir, &host, c)
                        .await
                        .map_err(|e| format!("{e}"))?;
                host.clock().sleep(Duration::from_millis(1200)).await;
                Ok(())
            }
        });

        sim.client("driver", move |host: Host| {
            let ready = Arc::clone(&ready);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let start_params = json!({
                    "run_id": "sim-adopt-1",
                    "partitions": 2,
                    "seeds": initial_seeds(),
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "crawl": {
                            "keep_alive": true,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve(DOMAINS) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 500 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", start_params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(30)).await;
                // Stop Worker A's Partition cleanly so its pending work items sit
                // sealed in its kept run folder, then invoke `PartitionAdoptHook`.
                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": "sim-adopt-1-p1" }),
                )
                .await
                .map_err(|e| format!("run.pause failed: {e}"))?;
                ready.notify_one();
                host.clock().sleep(Duration::from_millis(400)).await;
                Ok(())
            }
        });

        sim.run()
    });
    outcome.expect("adopt hook simulation succeeds");

    let trace = String::from_utf8(captured.written()).unwrap();
    let lines: Vec<Value> = trace
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .collect();
    let fence_pos = lines
        .iter()
        .position(|v| v["transition"] == "fence_domain")
        .expect("PartitionAdoptHook must emit `fence_domain` before `adopt_handoff`");
    let adopt_pos = lines
        .iter()
        .position(|v| v["transition"] == "adopt_handoff")
        .expect("PartitionAdoptHook must emit `adopt_handoff`");
    let admit_pos = lines
        .iter()
        .position(|v| v["transition"] == "admit_domain")
        .expect("PartitionAdoptHook must activate `admit_domain` after `adopt_handoff`");
    assert!(fence_pos < adopt_pos && adopt_pos < admit_pos, "{trace}");
}

/// Same seed reproduces identical Observation log and production
/// `goodfetch::partition` model trace deterministically (ADR 0060).
///
/// Covers: story:3-118
#[test]
fn partition_handoff_simulation_is_deterministic() {
    let env = TestEnv::new();
    let mut entropy = Entropy::seeded(env.seed());
    let seeds: Vec<u64> = (0..2).map(|_| entropy.next_u64()).collect();
    let checked = check_determinism(seeds, |seed| {
        let run = run_handoff_simulation(seed, env.start_time(), drawn_faults(seed))
            .expect("deterministic handoff simulation");
        Replay::new(&run.log, &run.trace)
    });
    assert_eq!(checked, Ok(()));
}

fn pick_two_member_domains(crawl_id: &str) -> (String, String, RunId, RunId) {
    let lead_run = RunId::parse(&format!("{crawl_id}-p0")).unwrap();
    let worker_run = RunId::parse(&format!("{crawl_id}-p1")).unwrap();
    let map = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: LEAD.to_owned(),
                run_id: lead_run.clone(),
                peer_address: format!("{LEAD}:{PEER_PORT}"),
            },
            PartitionSlot {
                partition: 1,
                member: WORKER_A.to_owned(),
                run_id: worker_run.clone(),
                peer_address: format!("{WORKER_A}:{PEER_PORT}"),
            },
        ],
    );
    let lead_domain = DOMAINS
        .iter()
        .find(|d| map.owner_of(d).member == LEAD)
        .expect("at least one domain owned by lead")
        .to_string();
    let worker_domain = DOMAINS
        .iter()
        .find(|d| map.owner_of(d).member == WORKER_A)
        .expect("at least one domain owned by worker-a")
        .to_string();
    (lead_domain, worker_domain, lead_run, worker_run)
}

async fn wait_for_run_lifecycle(
    host: &Host,
    member: &str,
    run_id: &str,
    expected: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = host.clock().now() + timeout;
    loop {
        if let Ok(progress) = unary_member_rpc(
            host.owner(),
            member,
            "run.progress",
            json!({ "run_id": run_id }),
        )
        .await
            && progress["lifecycle"] == expected
        {
            return Ok(());
        }
        if host.clock().now() >= deadline {
            return Err(format!(
                "`{run_id}` on `{member}` did not reach lifecycle `{expected}`"
            ));
        }
        host.clock().sleep(Duration::from_millis(20)).await;
    }
}

fn read_lead_departed_runs(root: &Path, crawl_id: &str) -> Vec<RunId> {
    let store_path = per_major_run_index(root, LEAD)
        .parent()
        .unwrap()
        .join("partitioned-crawls.sqlite");
    let Ok(conn) = Connection::open_with_flags(
        &store_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM partitioned_crawls WHERE crawl_id = ?1",
            [crawl_id],
            |r| r.get(0),
        )
        .unwrap();
    let record: PartitionedCrawlRecord = serde_json::from_str(&raw).unwrap();
    record.departed.into_iter().map(|d| d.run_id).collect()
}

fn domain_transitions_at_epoch(trace: &str, domain: &str, epoch: u64) -> Vec<String> {
    trace
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|v| v["domain"] == domain && v["map_epoch"] == epoch)
        .filter_map(|v| v["transition"].as_str().map(str::to_owned))
        .collect()
}

fn run_ended_worker_removal_scenario(
    crawl_id: &str,
    wait_lead_finished: bool,
) -> (
    goodfetch_test_support::TestEnv,
    String,
    RunId,
    RunId,
    String,
) {
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let (lead_domain, worker_domain, lead_run, worker_run) = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let lead_delay = if wait_lead_finished {
            Duration::from_millis(5)
        } else {
            Duration::from_millis(300)
        };
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(move |member, req_params| HandlePlan {
                delay: if member == LEAD {
                    lead_delay
                } else {
                    Duration::from_millis(5)
                },
                enqueue: Vec::new(),
                record: json!({
                    "url": req_params["crawl_request"]["url"],
                    "member": member
                }),
            }),
        );
        let base_seed = env.seed();
        let trigger_leave = Arc::new(Notify::new());
        let done_leave = Arc::new(Notify::new());

        let root_lead = root.clone();
        let c_lead = cluster.clone();
        sim.host(LEAD, move |host: Host| {
            let dir = root_lead.join(LEAD);
            let c = c_lead.clone();
            async move {
                let _running = start_member_host(LEAD, base_seed.wrapping_add(21), dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                host.clock().sleep(Duration::from_millis(4000)).await;
                Ok(())
            }
        });

        let root_a = root.clone();
        let c_a = cluster.clone();
        let trigger_a = Arc::clone(&trigger_leave);
        let done_a = Arc::clone(&done_leave);
        let wd_a = worker_domain.clone();
        let wr_a = worker_run.clone();
        sim.host(WORKER_A, move |host: Host| {
            let dir = root_a.join(WORKER_A);
            let c = c_a.clone();
            let trigger_a = Arc::clone(&trigger_a);
            let done_a = Arc::clone(&done_a);
            let wd_a = wd_a.clone();
            let wr_a = wr_a.clone();
            async move {
                let running =
                    start_member_host(WORKER_A, base_seed.wrapping_add(22), dir, &host, c.clone())
                        .await
                        .map_err(|e| format!("{e}"))?;
                trigger_a.notified().await;
                running
                    .run_index
                    .record_transferred_refetch_stop(RefetchStopped {
                        domain: wd_a,
                        first_stopped: start,
                        last_run: wr_a,
                        cause: "challenge".to_owned(),
                        project_file: None,
                    })
                    .await
                    .map_err(|e| format!("plant refetch stop failed: {e}"))?;
                let ctx = running.membership_context(&host);
                let deadline = host.clock().now() + Duration::from_secs(2);
                for hook in running.hooks.iter() {
                    let _ = hook
                        .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                        .await;
                }
                c.remove_member(WORKER_A);
                done_a.notify_one();
                host.clock().sleep(Duration::from_millis(2000)).await;
                Ok(())
            }
        });

        let root_drv = root.clone();
        let crawl_id_owned = crawl_id.to_owned();
        let ld = lead_domain.clone();
        let wd = worker_domain.clone();
        let lr = lead_run.clone();
        let wr = worker_run.clone();
        sim.client("driver", move |host: Host| {
            let root_drv = root_drv.clone();
            let trigger_leave = Arc::clone(&trigger_leave);
            let done_leave = Arc::clone(&done_leave);
            let crawl_id_owned = crawl_id_owned.clone();
            let ld = ld.clone();
            let wd = wd.clone();
            let lr = lr.clone();
            let wr = wr.clone();
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let mut seeds = vec![json!({
                    "url": format!("https://{wd}/only-page"),
                    "label": "page"
                })];
                let lead_pages = if wait_lead_finished { 1_u32 } else { 5_u32 };
                for page in 1..=lead_pages {
                    seeds.push(json!({
                        "url": format!("https://{ld}/page-{page}"),
                        "label": "page"
                    }));
                }
                let start_params = json!({
                    "run_id": crawl_id_owned,
                    "partitions": 2,
                    "seeds": seeds,
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([ld.as_str(), wd.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 0 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", start_params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    wr.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;
                if wait_lead_finished {
                    wait_for_run_lifecycle(
                        &host,
                        LEAD,
                        lr.as_str(),
                        "finished",
                        Duration::from_secs(2),
                    )
                    .await?;
                }
                let worker_run_file = per_major_runs(&root_drv, WORKER_A)
                    .join(wr.as_str())
                    .join("run.sqlite");
                let conn = Connection::open(&worker_run_file)
                    .map_err(|e| format!("open worker run.sqlite: {e}"))?;
                conn.busy_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("busy_timeout: {e}"))?;
                attach_domain_state(
                    &conn,
                    &wd,
                    "wall_allowance",
                    &json!({ "refetch_stopped": true }),
                )
                .map_err(|e| format!("attach_domain_state: {e}"))?;
                drop(conn);

                trigger_leave.notify_one();
                done_leave.notified().await;
                if !wait_lead_finished {
                    wait_for_run_lifecycle(
                        &host,
                        LEAD,
                        lr.as_str(),
                        "finished",
                        Duration::from_secs(3),
                    )
                    .await?;
                }
                Ok(())
            }
        });

        sim.run()
    });
    outcome.expect("ended worker removal scenario succeeds");
    let trace = String::from_utf8(captured.written()).unwrap();
    (env, worker_domain, lead_run, worker_run, trace)
}

/// An ended source Partition departing while the receiving Partition is still
/// live exports `seen_fingerprints`, `partition_domain_state`, and
/// `refetch_stops` over real `PEER_HANDOFF_DOMAIN`, cleans up transferred
/// source state after ack (leaving `visited` intact), emits a TLA-compliant
/// trace, and archives the departing Partition (issue #4473).
#[test]
fn ended_source_removal_drain_transfers_state_and_emits_tla_trace() {
    let crawl_id = "sim-ended-src-1";
    let (env, worker_domain, lead_run, worker_run, trace) =
        run_ended_worker_removal_scenario(crawl_id, false);
    let root = env.folder();

    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, LEAD), &lead_run)
            .iter()
            .any(|s| s.domain == worker_domain && s.cause == "challenge"),
        "live receiver must receive ended source's refetch stop"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, WORKER_A), &worker_run)
            .is_empty(),
        "ended source's transferred refetch stop must be removed after ack"
    );

    let lead_db = Connection::open(
        per_major_runs(root, LEAD)
            .join(lead_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&lead_db, &worker_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "live receiver must install ended source's partition_domain_state"
    );
    let transferred_visits: i64 = lead_db
        .query_row(
            "SELECT COUNT(*) FROM visited WHERE crawl_request = 'handoff' AND identity LIKE ?1",
            [format!("%{worker_domain}/only-page%")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        transferred_visits, 1,
        "live receiver must install ended source's seen_fingerprints"
    );

    let worker_db = Connection::open(
        per_major_runs(root, WORKER_A)
            .join(worker_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&worker_db, &worker_domain, "wall_allowance").unwrap(),
        None,
        "ended source must delete transferred partition_domain_state after ack"
    );
    let worker_visits: i64 = worker_db
        .query_row("SELECT COUNT(*) FROM visited", [], |r| r.get(0))
        .unwrap();
    assert!(
        worker_visits >= 1,
        "ended source must preserve its visited table"
    );

    assert_eq!(
        domain_transitions_at_epoch(&trace, &worker_domain, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "ack_handoff",
            "admit_domain",
        ],
        "ended source handoff must follow PartitionHandoff.tla exact sequence: {trace}"
    );
    assert!(
        read_lead_departed_runs(root, crawl_id).contains(&worker_run),
        "departing Partition must be archived once every domain move is acked"
    );
}

/// When the receiving Partition is no longer live, `partition.handoff_domain`
/// returns `acked: false` without emitting `ack_handoff` or recording orphan
/// refetch stops, the source retains its state, and `on_removal_drain` skips
/// `archive_departing_partition` (issue #4473).
#[test]
fn closed_receiver_returns_unacked_preserves_source_and_skips_archival() {
    let crawl_id = "sim-closed-rx-1";
    let (env, worker_domain, lead_run, worker_run, trace) =
        run_ended_worker_removal_scenario(crawl_id, true);
    let root = env.folder();

    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, LEAD), &lead_run).is_empty(),
        "closed receiver must not record orphan refetch stops"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, WORKER_A), &worker_run)
            .iter()
            .any(|s| s.domain == worker_domain && s.cause == "challenge"),
        "source must retain refetch stop when receiver returns acked=false"
    );
    let worker_db = Connection::open(
        per_major_runs(root, WORKER_A)
            .join(worker_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&worker_db, &worker_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "source must retain partition_domain_state when receiver returns acked=false"
    );
    let transitions = domain_transitions_at_epoch(&trace, &worker_domain, 2);
    assert_eq!(
        transitions,
        vec!["fence_domain", "drain_inflight", "send_handoff"],
        "un-acked handoff must emit neither ack_handoff nor admit_domain: {trace}"
    );
    assert!(
        !read_lead_departed_runs(root, crawl_id).contains(&worker_run),
        "incomplete removal drain must not archive departing Partition"
    );
}

/// A Run-index failure inside `record_transferred_refetch_stop` propagates as
/// an RPC error instead of returning a false `acked: true` (issue #4473).
#[test]
fn handoff_domain_propagates_refetch_stop_write_failure() {
    let crawl_id = "sim-stop-err-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let (lead_domain, worker_domain, lead_run, worker_run) = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let rpc_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|_, _| HandlePlan::default()),
        );
        let base_seed = env.seed();
        let ready = Arc::new(Notify::new());
        let done = Arc::new(Notify::new());

        let root_lead = root.clone();
        let c_lead = cluster.clone();
        sim.host(LEAD, move |host: Host| {
            let dir = root_lead.join(LEAD);
            let c = c_lead.clone();
            async move {
                let _running = start_member_host(LEAD, base_seed.wrapping_add(31), dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                host.clock().sleep(Duration::from_millis(1500)).await;
                Ok(())
            }
        });

        let root_a = root.clone();
        let c_a = cluster.clone();
        let ready_a = Arc::clone(&ready);
        let done_a = Arc::clone(&done);
        let err_slot = Arc::clone(&rpc_err);
        let wd_a = worker_domain.clone();
        let lr_a = lead_run.clone();
        let wr_a = worker_run.clone();
        sim.host(WORKER_A, move |host: Host| {
            let dir = root_a.join(WORKER_A);
            let c = c_a.clone();
            let ready_a = Arc::clone(&ready_a);
            let done_a = Arc::clone(&done_a);
            let err_slot = Arc::clone(&err_slot);
            let wd_a = wd_a.clone();
            let lr_a = lr_a.clone();
            let wr_a = wr_a.clone();
            async move {
                let running =
                    start_member_host(WORKER_A, base_seed.wrapping_add(32), dir, &host, c)
                        .await
                        .map_err(|e| format!("{e}"))?;
                ready_a.notified().await;
                let req = HandoffDomainRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    from_partition: 1,
                    from_member: WORKER_A.to_owned(),
                    to_partition: 0,
                    to_run_id: lr_a,
                    to_member: LEAD.to_owned(),
                    map_epoch: 2,
                    sender_run_epoch: 1,
                    snapshot: DomainHandoffSnapshot {
                        domain_key: wd_a.clone(),
                        pending: Vec::new(),
                        seen_fingerprints: vec![format!("https://{wd_a}/page-1")],
                        domain_state: BTreeMap::new(),
                    },
                    refetch_stops: vec![TransferredRefetchStop {
                        domain: wd_a,
                        first_stopped_ms: 1_700_000_000_000,
                        last_run: wr_a,
                        cause: "challenge".to_owned(),
                        project_file: None,
                    }],
                    adopted: false,
                };
                let res = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_HANDOFF_DOMAIN.to_owned(),
                    serde_json::to_value(req).unwrap(),
                )
                .await;
                if let Err(err) = res {
                    *err_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(err.to_string());
                }
                done_a.notify_one();
                host.clock().sleep(Duration::from_millis(500)).await;
                Ok(())
            }
        });

        let root_drv = root.clone();
        sim.client("driver", move |host: Host| {
            let root_drv = root_drv.clone();
            let ready = Arc::clone(&ready);
            let done = Arc::clone(&done);
            let ld = lead_domain.clone();
            let wd = worker_domain.clone();
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let start_params = json!({
                    "run_id": crawl_id,
                    "partitions": 2,
                    "seeds": [
                        { "url": format!("https://{ld}/1"), "label": "page" },
                        { "url": format!("https://{wd}/1"), "label": "page" }
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "crawl": {
                            "keep_alive": true,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([ld.as_str(), wd.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 0 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", start_params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(30)).await;
                let conn = Connection::open(per_major_run_index(&root_drv, LEAD))
                    .map_err(|e| format!("open lead run-index: {e}"))?;
                conn.execute_batch(
                    "CREATE TRIGGER fail_refetch_insert
                     BEFORE INSERT ON refetch_stops
                     BEGIN
                         SELECT RAISE(ABORT, 'injected refetch stop failure');
                     END;",
                )
                .map_err(|e| format!("create trigger: {e}"))?;
                drop(conn);
                ready.notify_one();
                done.notified().await;
                Ok(())
            }
        });

        sim.run()
    });
    outcome.expect("refetch stop error propagation simulation completes");
    let err_msg = rpc_err
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        err_msg.is_some(),
        "HandoffDomainHandler must return Err when record_transferred_refetch_stop fails"
    );
    let trace = String::from_utf8(captured.written()).unwrap();
    assert!(
        !trace.contains("\"ack_handoff\""),
        "failed refetch stop write must not emit ack_handoff: {trace}"
    );
}
