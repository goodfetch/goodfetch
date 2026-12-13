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
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use goodfetch_crawl::partition::{DomainHandoffItem, DomainHandoffSnapshot};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::{AdoptHookOutcome, AdoptPeerClient, GroupPeer, RefetchStopped, RunIndex};
use goodfetch_memory_site::resolve as memory_resolve;
use goodfetch_partitioned_crawl::forwarding::{
    ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, PEER_FORWARD_LINKS,
};
use goodfetch_partitioned_crawl::handoff::{
    ActivateDomainRequest, DomainMove, DrainDomainsRequest, DrainDomainsResponse,
    HandoffDomainRequest, HandoffDomainResponse, PEER_ACTIVATE_DOMAIN, PEER_DRAIN_DOMAINS,
    PEER_HANDOFF_DOMAIN, PEER_REMOVE_MEMBER_MAP, TARGET, TransferredRefetchStop,
    attach_domain_state, compute_moves, map_with_added_member, map_without_member,
    read_domain_state,
};
use goodfetch_partitioned_crawl::rendezvous::{PartitionMap, PartitionSlot};
use goodfetch_partitioned_crawl::store::PartitionedCrawlRecord;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Lifecycle, RunId, RunReport};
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
    HandlePlan, PEER_PORT, PeerExtensionFault, PeerExtensionFaultHook, SimCluster,
    per_major_run_index, per_major_runs, resume_and_serve_member_crawl_rpc, start_member_host,
    start_member_host_with_storage, unary_member_rpc,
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

struct TwoMemberFixture {
    lead_domain: String,
    peer_domain: String,
    lead_run: RunId,
    peer_run: RunId,
}

struct ThreeMemberPartialFixture {
    lead_domain: String,
    peer_b_domain: String,
    moving_to_lead: String,
    moving_to_peer_b: String,
    lead_run: RunId,
    departing_run: RunId,
    peer_b_run: RunId,
}

struct AddedMemberFixture {
    lead_domain: String,
    moving_domain: String,
    peer_a_run: RunId,
}

fn slot_for(partition: u32, member: &str, crawl_id: &str) -> PartitionSlot {
    PartitionSlot {
        partition,
        member: member.to_owned(),
        run_id: RunId::parse(&format!("{crawl_id}-p{partition}")).unwrap(),
        peer_address: format!("{member}:{PEER_PORT}"),
    }
}

fn pick_two_member_domains(crawl_id: &str) -> TwoMemberFixture {
    let lead_slot = slot_for(0, LEAD, crawl_id);
    let peer_slot = slot_for(1, WORKER_A, crawl_id);
    let map = PartitionMap::new(1, vec![lead_slot.clone(), peer_slot.clone()]);
    let lead_domain = DOMAINS
        .iter()
        .find(|domain| map.owner_of(domain).member == LEAD)
        .expect("at least one domain owned by lead")
        .to_string();
    let peer_domain = DOMAINS
        .iter()
        .find(|domain| map.owner_of(domain).member == WORKER_A)
        .expect("at least one domain owned by departing member")
        .to_string();
    TwoMemberFixture {
        lead_domain,
        peer_domain,
        lead_run: lead_slot.run_id,
        peer_run: peer_slot.run_id,
    }
}

fn pick_three_member_partial_domains(crawl_id: &str) -> ThreeMemberPartialFixture {
    let lead_slot = slot_for(0, LEAD, crawl_id);
    let departing_slot = slot_for(1, WORKER_A, crawl_id);
    let peer_b_slot = slot_for(2, WORKER_B, crawl_id);
    let map_before = PartitionMap::new(
        1,
        vec![
            lead_slot.clone(),
            departing_slot.clone(),
            peer_b_slot.clone(),
        ],
    );
    let map_after = map_without_member(&map_before, WORKER_A).expect("removal map");
    let mut lead_domain = None;
    let mut peer_b_domain = None;
    let mut moving_to_lead = None;
    let mut moving_to_peer_b = None;
    for index in 0..300_u32 {
        let candidate = format!("partial-{index}.test");
        let before_owner = map_before.owner_of(&candidate).member.as_str();
        let after_owner = map_after.owner_of(&candidate).member.as_str();
        if before_owner == LEAD && lead_domain.is_none() {
            lead_domain = Some(candidate);
        } else if before_owner == WORKER_B && peer_b_domain.is_none() {
            peer_b_domain = Some(candidate);
        } else if before_owner == WORKER_A && after_owner == LEAD && moving_to_lead.is_none() {
            moving_to_lead = Some(candidate);
        } else if before_owner == WORKER_A && after_owner == WORKER_B && moving_to_peer_b.is_none()
        {
            moving_to_peer_b = Some(candidate);
        }
        if lead_domain.is_some()
            && peer_b_domain.is_some()
            && moving_to_lead.is_some()
            && moving_to_peer_b.is_some()
        {
            break;
        }
    }
    ThreeMemberPartialFixture {
        lead_domain: lead_domain.expect("lead domain"),
        peer_b_domain: peer_b_domain.expect("peer-b domain"),
        moving_to_lead: moving_to_lead.expect("domain moving from worker-a to lead"),
        moving_to_peer_b: moving_to_peer_b.expect("domain moving from worker-a to worker-b"),
        lead_run: lead_slot.run_id,
        departing_run: departing_slot.run_id,
        peer_b_run: peer_b_slot.run_id,
    }
}

fn pick_added_member_domains(crawl_id: &str) -> AddedMemberFixture {
    let lead_slot = slot_for(0, LEAD, crawl_id);
    let peer_a_slot = slot_for(1, WORKER_A, crawl_id);
    let map_before = PartitionMap::new(1, vec![lead_slot, peer_a_slot.clone()]);
    let (map_after, _) = map_with_added_member(
        &map_before,
        &RunId::parse(crawl_id).unwrap(),
        WORKER_B.to_owned(),
        format!("{WORKER_B}:{PEER_PORT}"),
    )
    .expect("added map");
    let mut lead_domain = None;
    let mut moving_domain = None;
    for index in 0..300_u32 {
        let candidate = format!("scale-{index}.test");
        let before_owner = map_before.owner_of(&candidate).member.as_str();
        let after_owner = map_after.owner_of(&candidate).member.as_str();
        if before_owner == LEAD && after_owner == LEAD && lead_domain.is_none() {
            lead_domain = Some(candidate);
        } else if before_owner == WORKER_A && after_owner == WORKER_B && moving_domain.is_none() {
            moving_domain = Some(candidate);
        }
        if lead_domain.is_some() && moving_domain.is_some() {
            break;
        }
    }
    AddedMemberFixture {
        lead_domain: lead_domain.expect("lead domain"),
        moving_domain: moving_domain.expect("domain moving to joining member"),
        peer_a_run: peer_a_slot.run_id,
    }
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

fn build_crawl_start_params(
    crawl_id: &str,
    partitions: u32,
    seeds: &[Value],
    domains: &[&str],
    keep_alive: bool,
) -> Value {
    json!({
        "run_id": crawl_id,
        "partitions": partitions,
        "seeds": seeds,
        "labels": { "page": {} },
        "datasets": [{ "name": "pages" }],
        "settings": {
            "fetch": { "tier": "http" },
            "frontier": { "learning": false },
            "run_state": { "durability": "full" },
            "crawl": {
                "keep_alive": keep_alive,
                "scope": { "strategy": "all" },
                "handler": { "concurrency": 1 }
            },
            "network": { "resolve": memory_resolve(domains.iter().copied()) },
            "politeness": {
                "sharing": "run",
                "domain": { "concurrency": 1, "delay": 0 }
            }
        }
    })
}

fn attach_wall_state(
    root: &Path,
    member: &str,
    run_id: &RunId,
    domain: &str,
) -> Result<(), String> {
    let run_file = per_major_runs(root, member)
        .join(run_id.as_str())
        .join("run.sqlite");
    let conn = Connection::open(&run_file).map_err(|e| format!("open run.sqlite: {e}"))?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| format!("busy_timeout: {e}"))?;
    attach_domain_state(
        &conn,
        domain,
        "wall_allowance",
        &json!({ "refetch_stopped": true }),
    )
    .map_err(|e| format!("attach_domain_state: {e}"))
}

fn corrupt_refetch_stops_table(root: &Path, member: &str) -> Result<(), String> {
    let conn = Connection::open(per_major_run_index(root, member))
        .map_err(|e| format!("open run-index: {e}"))?;
    // Keep a `refetch_stops` table with an incompatible schema so `IndexFile::open`
    // (`CREATE TABLE IF NOT EXISTS refetch_stops`) does not silently recreate it.
    conn.execute_batch(
        "DROP TABLE refetch_stops; CREATE TABLE refetch_stops (broken INTEGER NOT NULL);",
    )
    .map_err(|e| format!("corrupt refetch_stops: {e}"))
}

fn spawn_idle_member_host(
    sim: &mut Simulation,
    member: &'static str,
    seed: u64,
    root: &Path,
    cluster: &SimCluster,
    sleep_ms: u64,
) {
    let host_root = root.to_path_buf();
    let host_cluster = cluster.clone();
    sim.host(member, move |host: Host| {
        let dir = host_root.join(member);
        let peer_cluster = host_cluster.clone();
        async move {
            let _running = start_member_host(member, seed, dir, &host, peer_cluster)
                .await
                .map_err(|e| format!("{e}"))?;
            host.clock().sleep(Duration::from_millis(sleep_ms)).await;
            Ok(())
        }
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemovalMode {
    LiveReceiver,
    AllFinished,
    CorruptSenderRefetchStops,
}

struct TwoMemberRemovalOutcome {
    env: TestEnv,
    fixture: TwoMemberFixture,
    trace: String,
    lead_report: Option<RunReport>,
}

struct DepartingMemberSpec {
    seed: u64,
    start: SystemTime,
    root: PathBuf,
    cluster: SimCluster,
    departing_run: RunId,
    stops_to_plant: Vec<String>,
    trigger_leave: Arc<Notify>,
    done_leave: Arc<Notify>,
}

fn spawn_departing_member_host(sim: &mut Simulation, spec: DepartingMemberSpec) {
    let DepartingMemberSpec {
        seed,
        start,
        root,
        cluster,
        departing_run,
        stops_to_plant,
        trigger_leave,
        done_leave,
    } = spec;
    sim.host(WORKER_A, move |host: Host| {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let trigger = Arc::clone(&trigger_leave);
        let finished = Arc::clone(&done_leave);
        let run_id = departing_run.clone();
        let domains = stops_to_plant.clone();
        async move {
            let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            trigger.notified().await;
            for domain in domains {
                running
                    .run_index
                    .record_transferred_refetch_stop(RefetchStopped {
                        domain,
                        first_stopped: start,
                        last_run: run_id.clone(),
                        cause: "challenge".to_owned(),
                        project_file: None,
                    })
                    .await
                    .map_err(|e| format!("plant refetch stop failed: {e}"))?;
            }
            let ctx = running.membership_context(&host);
            let deadline = host.clock().now() + Duration::from_secs(2);
            for hook in running.hooks.iter() {
                let _ = hook
                    .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                    .await;
            }
            peer_cluster.remove_member(WORKER_A);
            finished.notify_one();
            host.clock().sleep(Duration::from_millis(2000)).await;
            Ok(())
        }
    });
}

#[derive(Clone)]
struct TwoMemberDriverSpec {
    root: PathBuf,
    crawl_id: String,
    mode: RemovalMode,
    lead_domain: String,
    peer_domain: String,
    lead_run: RunId,
    peer_run: RunId,
    trigger_leave: Arc<Notify>,
    done_leave: Arc<Notify>,
    report_out: Arc<Mutex<Option<RunReport>>>,
}

async fn drive_two_member_removal(
    host: Host,
    spec: TwoMemberDriverSpec,
) -> Result<(), Box<dyn std::error::Error>> {
    host.clock().sleep(Duration::from_millis(25)).await;
    let mut seeds = vec![json!({
        "url": format!("https://{}/only-page", spec.peer_domain),
        "label": "page"
    })];
    let lead_pages = if spec.mode == RemovalMode::AllFinished {
        1_u32
    } else {
        5_u32
    };
    for page in 1..=lead_pages {
        seeds.push(json!({
            "url": format!("https://{}/page-{page}", spec.lead_domain),
            "label": "page"
        }));
    }
    let params = build_crawl_start_params(
        &spec.crawl_id,
        2,
        &seeds,
        &[spec.lead_domain.as_str(), spec.peer_domain.as_str()],
        false,
    );
    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
        .await
        .map_err(|e| format!("crawl.start failed: {e}"))?;
    wait_for_run_lifecycle(
        &host,
        WORKER_A,
        spec.peer_run.as_str(),
        "finished",
        Duration::from_secs(2),
    )
    .await?;
    if spec.mode == RemovalMode::AllFinished {
        wait_for_run_lifecycle(
            &host,
            LEAD,
            spec.lead_run.as_str(),
            "finished",
            Duration::from_secs(2),
        )
        .await?;
    }
    attach_wall_state(&spec.root, WORKER_A, &spec.peer_run, &spec.peer_domain)?;
    if spec.mode == RemovalMode::CorruptSenderRefetchStops {
        corrupt_refetch_stops_table(&spec.root, WORKER_A)?;
    }
    spec.trigger_leave.notify_one();
    spec.done_leave.notified().await;
    if spec.mode == RemovalMode::AllFinished {
        let raw = unary_member_rpc(
            host.owner(),
            LEAD,
            "run.report",
            json!({ "run_id": spec.crawl_id }),
        )
        .await
        .map_err(|e| format!("run.report failed: {e}"))?;
        let parsed: RunReport =
            serde_json::from_value(raw).map_err(|e| format!("decode report: {e}"))?;
        *spec
            .report_out
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(parsed);
    } else if spec.mode == RemovalMode::LiveReceiver {
        wait_for_run_lifecycle(
            &host,
            LEAD,
            spec.lead_run.as_str(),
            "finished",
            Duration::from_secs(3),
        )
        .await?;
    }
    // `CorruptSenderRefetchStops` intentionally leaves `peer_domain` held
    // fenced on `lead` awaiting `runs adopt`, so `lead` stays running.
    Ok(())
}

fn run_two_member_removal(crawl_id: &str, mode: RemovalMode) -> TwoMemberRemovalOutcome {
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let report_slot: Arc<Mutex<Option<RunReport>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let lead_delay = if mode == RemovalMode::AllFinished {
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
        let trigger_leave = Arc::new(Notify::new());
        let done_leave = Arc::new(Notify::new());
        let stops = if mode == RemovalMode::CorruptSenderRefetchStops {
            Vec::new()
        } else {
            vec![fixture.peer_domain.clone()]
        };

        spawn_idle_member_host(
            &mut sim,
            LEAD,
            env.seed().wrapping_add(21),
            &root,
            &cluster,
            4000,
        );
        spawn_departing_member_host(
            &mut sim,
            DepartingMemberSpec {
                seed: env.seed().wrapping_add(22),
                start,
                root: root.clone(),
                cluster: cluster.clone(),
                departing_run: fixture.peer_run.clone(),
                stops_to_plant: stops,
                trigger_leave: Arc::clone(&trigger_leave),
                done_leave: Arc::clone(&done_leave),
            },
        );

        let driver_spec = TwoMemberDriverSpec {
            root: root.clone(),
            crawl_id: crawl_id.to_owned(),
            mode,
            lead_domain: fixture.lead_domain.clone(),
            peer_domain: fixture.peer_domain.clone(),
            lead_run: fixture.lead_run.clone(),
            peer_run: fixture.peer_run.clone(),
            trigger_leave,
            done_leave,
            report_out: Arc::clone(&report_slot),
        };
        sim.client("driver", move |host: Host| {
            drive_two_member_removal(host, driver_spec.clone())
        });

        sim.run()
    });
    outcome.expect("two-member removal scenario succeeds");
    let trace = String::from_utf8(captured.written()).unwrap();
    let lead_report = report_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    TwoMemberRemovalOutcome {
        env,
        fixture,
        trace,
        lead_report,
    }
}

/// An ended source Partition departing while the receiving Partition is still
/// live exports `seen_fingerprints`, `partition_domain_state`, and
/// `refetch_stops` over real `PEER_HANDOFF_DOMAIN`, cleans up transferred
/// source state after ack (leaving `visited` intact), emits a TLA-compliant
/// trace, and archives the departing Partition (issue #4473).
#[test]
fn ended_source_removal_drain_transfers_state_and_emits_tla_trace() {
    let crawl_id = "sim-ended-src-1";
    let result = run_two_member_removal(crawl_id, RemovalMode::LiveReceiver);
    let root = result.env.folder();
    let peer_domain = &result.fixture.peer_domain;

    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(root, LEAD),
            &result.fixture.lead_run
        )
        .iter()
        .any(|stop| stop.domain == *peer_domain && stop.cause == "challenge"),
        "live receiver must receive ended source's refetch stop"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(root, WORKER_A),
            &result.fixture.peer_run
        )
        .is_empty(),
        "ended source's transferred refetch stop must be removed after ack"
    );

    let lead_db = Connection::open(
        per_major_runs(root, LEAD)
            .join(result.fixture.lead_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&lead_db, peer_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "live receiver must install ended source's partition_domain_state"
    );
    let transferred_visits: i64 = lead_db
        .query_row(
            "SELECT COUNT(*) FROM visited WHERE crawl_request = ?1 AND identity LIKE ?2",
            (
                format!("handoff:{peer_domain}"),
                format!("%{peer_domain}/only-page%"),
            ),
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        transferred_visits, 1,
        "live receiver must install ended source's seen_fingerprints"
    );

    let departing_db = Connection::open(
        per_major_runs(root, WORKER_A)
            .join(result.fixture.peer_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&departing_db, peer_domain, "wall_allowance").unwrap(),
        None,
        "ended source must delete transferred partition_domain_state after ack"
    );
    let departing_visits: i64 = departing_db
        .query_row("SELECT COUNT(*) FROM visited", [], |r| r.get(0))
        .unwrap();
    assert!(
        departing_visits >= 1,
        "ended source must preserve its visited table"
    );

    assert_eq!(
        domain_transitions_at_epoch(&result.trace, peer_domain, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "ack_handoff",
            "admit_domain",
        ],
        "ended source handoff must follow PartitionHandoff.tla exact sequence: {}",
        result.trace
    );
    assert!(
        read_lead_departed_runs(root, crawl_id).contains(&result.fixture.peer_run),
        "departing Partition must be archived once every domain move is acked"
    );
    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!("{SCENARIO}-ended-source-seed-{}.ndjson", result.env.seed()),
            &result.trace,
        );
    }
}

/// When every Partition of a Partitioned crawl has already reached
/// `Lifecycle::Finished`, a departing member removes itself from the map and
/// archives its outputs on Lead without attempting handoff, preserving its
/// committed report and usage in `run.report` (issue #4473).
#[test]
fn finished_crawl_member_leave_archives_departed_partition_report() {
    let crawl_id = "sim-finished-leave-1";
    let result = run_two_member_removal(crawl_id, RemovalMode::AllFinished);
    let root = result.env.folder();

    assert!(
        read_lead_departed_runs(root, crawl_id).contains(&result.fixture.peer_run),
        "finished-crawl departure must archive departing Partition on Lead"
    );
    let report = result
        .lead_report
        .expect("Lead run.report must succeed after finished-crawl departure");
    assert_eq!(report.lifecycle, Lifecycle::Finished);
    assert!(
        report.usage.requests >= 2,
        "aggregated report must preserve departed Partition's requests; got {}",
        report.usage.requests
    );
}

/// A Run-index read error in `read_source_refetch_stops` aborts handoff before
/// `send_handoff`, keeps the source Partition's state intact, and skips
/// `archive_departing_partition` (issue #4473).
#[test]
fn sender_refetch_stop_read_failure_aborts_handoff_and_skips_archival() {
    let crawl_id = "sim-sender-stop-err-1";
    let result = run_two_member_removal(crawl_id, RemovalMode::CorruptSenderRefetchStops);
    let root = result.env.folder();
    let peer_domain = &result.fixture.peer_domain;

    let transitions = domain_transitions_at_epoch(&result.trace, peer_domain, 2);
    assert_eq!(
        transitions,
        vec!["fence_domain", "drain_inflight"],
        "sender refetch-stop read error must abort before send_handoff: {}",
        result.trace
    );
    let departing_db = Connection::open(
        per_major_runs(root, WORKER_A)
            .join(result.fixture.peer_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&departing_db, peer_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "sender must retain partition_domain_state when refetch-stop read fails"
    );
    assert!(
        !read_lead_departed_runs(root, crawl_id).contains(&result.fixture.peer_run),
        "failed removal drain must skip archive_departing_partition"
    );
}

#[derive(Clone)]
struct ThreeMemberDriverSpec {
    root: PathBuf,
    crawl_id: String,
    lead_domain: String,
    peer_b_domain: String,
    moving_to_lead: String,
    moving_to_peer_b: String,
    lead_run: RunId,
    departing_run: RunId,
    peer_b_run: RunId,
    trigger_leave: Arc<Notify>,
    done_leave: Arc<Notify>,
}

async fn drive_three_member_partial_handoff(
    host: Host,
    spec: ThreeMemberDriverSpec,
) -> Result<(), Box<dyn std::error::Error>> {
    host.clock().sleep(Duration::from_millis(25)).await;
    let mut seeds = vec![
        json!({ "url": format!("https://{}/only-page", spec.moving_to_lead), "label": "page" }),
        json!({ "url": format!("https://{}/only-page", spec.moving_to_peer_b), "label": "page" }),
        json!({ "url": format!("https://{}/only-page", spec.peer_b_domain), "label": "page" }),
    ];
    for page in 1..=6_u32 {
        seeds.push(json!({
            "url": format!("https://{}/page-{page}", spec.lead_domain),
            "label": "page"
        }));
    }
    let params = build_crawl_start_params(
        &spec.crawl_id,
        3,
        &seeds,
        &[
            spec.lead_domain.as_str(),
            spec.peer_b_domain.as_str(),
            spec.moving_to_lead.as_str(),
            spec.moving_to_peer_b.as_str(),
        ],
        false,
    );
    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
        .await
        .map_err(|e| format!("crawl.start failed: {e}"))?;
    wait_for_run_lifecycle(
        &host,
        WORKER_A,
        spec.departing_run.as_str(),
        "finished",
        Duration::from_secs(2),
    )
    .await?;
    wait_for_run_lifecycle(
        &host,
        WORKER_B,
        spec.peer_b_run.as_str(),
        "finished",
        Duration::from_secs(2),
    )
    .await?;
    attach_wall_state(
        &spec.root,
        WORKER_A,
        &spec.departing_run,
        &spec.moving_to_lead,
    )?;
    attach_wall_state(
        &spec.root,
        WORKER_A,
        &spec.departing_run,
        &spec.moving_to_peer_b,
    )?;
    spec.trigger_leave.notify_one();
    spec.done_leave.notified().await;
    wait_for_run_lifecycle(
        &host,
        LEAD,
        spec.lead_run.as_str(),
        "finished",
        Duration::from_secs(3),
    )
    .await?;
    Ok(())
}

fn run_three_member_partial_handoff(
    crawl_id: &str,
) -> (TestEnv, ThreeMemberPartialFixture, String) {
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_three_member_partial_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A, WORKER_B],
            Arc::new(|member, req_params| HandlePlan {
                delay: if member == LEAD {
                    Duration::from_millis(300)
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
        let trigger_leave = Arc::new(Notify::new());
        let done_leave = Arc::new(Notify::new());

        spawn_idle_member_host(
            &mut sim,
            LEAD,
            env.seed().wrapping_add(41),
            &root,
            &cluster,
            4000,
        );
        spawn_idle_member_host(
            &mut sim,
            WORKER_B,
            env.seed().wrapping_add(43),
            &root,
            &cluster,
            4000,
        );
        spawn_departing_member_host(
            &mut sim,
            DepartingMemberSpec {
                seed: env.seed().wrapping_add(42),
                start,
                root: root.clone(),
                cluster: cluster.clone(),
                departing_run: fixture.departing_run.clone(),
                stops_to_plant: vec![
                    fixture.moving_to_lead.clone(),
                    fixture.moving_to_peer_b.clone(),
                ],
                trigger_leave: Arc::clone(&trigger_leave),
                done_leave: Arc::clone(&done_leave),
            },
        );

        let driver_spec = ThreeMemberDriverSpec {
            root: root.clone(),
            crawl_id: crawl_id.to_owned(),
            lead_domain: fixture.lead_domain.clone(),
            peer_b_domain: fixture.peer_b_domain.clone(),
            moving_to_lead: fixture.moving_to_lead.clone(),
            moving_to_peer_b: fixture.moving_to_peer_b.clone(),
            lead_run: fixture.lead_run.clone(),
            departing_run: fixture.departing_run.clone(),
            peer_b_run: fixture.peer_b_run.clone(),
            trigger_leave,
            done_leave,
        };
        sim.client("driver", move |host: Host| {
            drive_three_member_partial_handoff(host, driver_spec.clone())
        });

        sim.run()
    });
    outcome.expect("three-member partial handoff simulation succeeds");
    let trace = String::from_utf8(captured.written()).unwrap();
    (env, fixture, trace)
}

/// In a 3-member mid-crawl departure where 1 of 2 receivers (`lead`) is live
/// and the other (`worker-b`) is finished, the live receiver acks and clears
/// its domain from the source, the closed receiver returns `acked: false`
/// without recording orphan stops or emitting `ack_handoff`, the source retains
/// the un-acked domain's state, and `on_removal_drain` skips archival because
/// only `1/2` domain moves succeeded (issue #4473 AC #2).
#[test]
fn closed_receiver_returns_unacked_preserves_source_and_skips_archival() {
    let crawl_id = "sim-closed-rx-1";
    let (env, fixture, trace) = run_three_member_partial_handoff(crawl_id);
    let root = env.folder();

    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, LEAD), &fixture.lead_run)
            .iter()
            .any(|stop| stop.domain == fixture.moving_to_lead && stop.cause == "challenge"),
        "live receiver must install refetch stop for its acked domain"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(root, WORKER_B),
            &fixture.peer_b_run
        )
        .is_empty(),
        "closed receiver must not record orphan refetch stops"
    );
    let remaining_stops = RunIndex::read_refetch_stops_file(
        &per_major_run_index(root, WORKER_A),
        &fixture.departing_run,
    );
    assert!(
        !remaining_stops
            .iter()
            .any(|stop| stop.domain == fixture.moving_to_lead),
        "source must remove refetch stop for acked domain"
    );
    assert!(
        remaining_stops
            .iter()
            .any(|stop| stop.domain == fixture.moving_to_peer_b && stop.cause == "challenge"),
        "source must retain refetch stop for un-acked domain"
    );

    let departing_db = Connection::open(
        per_major_runs(root, WORKER_A)
            .join(fixture.departing_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&departing_db, &fixture.moving_to_lead, "wall_allowance").unwrap(),
        None,
        "source must remove partition_domain_state for acked domain"
    );
    assert_eq!(
        read_domain_state(&departing_db, &fixture.moving_to_peer_b, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "source must retain partition_domain_state for un-acked domain"
    );

    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.moving_to_lead, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "ack_handoff",
            "admit_domain",
        ],
        "acked domain must follow PartitionHandoff.tla exact sequence: {trace}"
    );
    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.moving_to_peer_b, 2),
        vec!["fence_domain", "drain_inflight", "send_handoff"],
        "un-acked domain must emit neither ack_handoff nor admit_domain: {trace}"
    );
    assert!(
        !read_lead_departed_runs(root, crawl_id).contains(&fixture.departing_run),
        "partial 1/2 removal drain must not archive departing Partition"
    );
}

fn spawn_lead_member_added_host(
    sim: &mut Simulation,
    seed: u64,
    root: &Path,
    cluster: &SimCluster,
    trigger_add: Arc<Notify>,
    done_add: Arc<Notify>,
) {
    let host_root = root.to_path_buf();
    let host_cluster = cluster.clone();
    sim.host(LEAD, move |host: Host| {
        let dir = host_root.join(LEAD);
        let peer_cluster = host_cluster.clone();
        let trigger = Arc::clone(&trigger_add);
        let finished = Arc::clone(&done_add);
        async move {
            let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                .await
                .map_err(|e| format!("{e}"))?;
            trigger.notified().await;
            peer_cluster.add_member(WORKER_B);
            let ctx = running.membership_context(&host);
            for hook in running.hooks.iter() {
                hook.on_member_added(
                    WORKER_B.to_owned(),
                    format!("{WORKER_B}:{PEER_PORT}"),
                    ctx.clone(),
                )
                .await;
            }
            finished.notify_one();
            host.clock().sleep(Duration::from_millis(1000)).await;
            Ok(())
        }
    });
}

/// When `partition.drain_domains` fails during `on_member_added`, Lead must not
/// send fallback `partition.activate_domain` or emit `admit_domain` on the
/// joining Partition (issue #4473, ADR 0054).
#[test]
fn member_added_failed_drain_leaves_domain_fenced() {
    let crawl_id = "sim-add-drain-err-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_added_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|_, _| HandlePlan::default()),
        );
        let trigger_add = Arc::new(Notify::new());
        let done_add = Arc::new(Notify::new());

        spawn_lead_member_added_host(
            &mut sim,
            env.seed().wrapping_add(51),
            &root,
            &cluster,
            Arc::clone(&trigger_add),
            Arc::clone(&done_add),
        );
        spawn_idle_member_host(
            &mut sim,
            WORKER_A,
            env.seed().wrapping_add(52),
            &root,
            &cluster,
            3000,
        );
        spawn_idle_member_host(
            &mut sim,
            WORKER_B,
            env.seed().wrapping_add(53),
            &root,
            &cluster,
            3000,
        );

        let driver_root = root.clone();
        let lead_domain = fixture.lead_domain.clone();
        let moving_domain = fixture.moving_domain.clone();
        let peer_a_run = fixture.peer_a_run.clone();
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let lead_domain = lead_domain.clone();
            let moving_domain = moving_domain.clone();
            let peer_a_run = peer_a_run.clone();
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &[
                        json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                        json!({ "url": format!("https://{moving_domain}/1"), "label": "page" }),
                    ],
                    &[lead_domain.as_str(), moving_domain.as_str()],
                    true,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(40)).await;
                let _ = peer_a_run;
                corrupt_refetch_stops_table(&driver_root, WORKER_A)?;
                trigger_add.notify_one();
                done_add.notified().await;
                Ok(())
            }
        });

        sim.run()
    });
    outcome.expect("member-added failed drain simulation succeeds");
    let trace = String::from_utf8(captured.written()).unwrap();
    let transitions = domain_transitions_at_epoch(&trace, &fixture.moving_domain, 2);
    assert!(
        !transitions.iter().any(|step| step == "admit_domain"),
        "failed drain must not activate or admit domain on joining member: {transitions:?}\n{trace}"
    );
    assert!(
        !transitions.iter().any(|step| step == "ack_handoff"),
        "failed drain must not emit ack_handoff: {transitions:?}\n{trace}"
    );
}

struct HandoffSenderSpec {
    seed: u64,
    root: PathBuf,
    cluster: SimCluster,
    crawl_id: String,
    moving_domain: String,
    target_run: RunId,
    source_run: RunId,
    ready: Arc<Notify>,
    done: Arc<Notify>,
    err_code_slot: Arc<Mutex<Option<String>>>,
}

fn spawn_handoff_sender_host(sim: &mut Simulation, spec: HandoffSenderSpec) {
    let HandoffSenderSpec {
        seed,
        root,
        cluster,
        crawl_id,
        moving_domain,
        target_run,
        source_run,
        ready,
        done,
        err_code_slot,
    } = spec;
    sim.host(WORKER_A, move |host: Host| {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let ready = Arc::clone(&ready);
        let done = Arc::clone(&done);
        let err_code_slot = Arc::clone(&err_code_slot);
        let crawl_id_owned = crawl_id.clone();
        let moving_domain = moving_domain.clone();
        let target_run = target_run.clone();
        let source_run = source_run.clone();
        async move {
            let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster)
                .await
                .map_err(|e| format!("{e}"))?;
            ready.notified().await;
            let req = HandoffDomainRequest {
                crawl_id: RunId::parse(&crawl_id_owned).unwrap(),
                from_partition: 1,
                from_member: WORKER_A.to_owned(),
                to_partition: 0,
                to_run_id: target_run,
                to_member: LEAD.to_owned(),
                map_epoch: 2,
                sender_run_epoch: 1,
                snapshot: DomainHandoffSnapshot {
                    domain_key: moving_domain.clone(),
                    pending: Vec::new(),
                    seen_fingerprints: vec![format!("https://{moving_domain}/page-1")],
                    domain_state: BTreeMap::new(),
                },
                refetch_stops: vec![TransferredRefetchStop {
                    domain: moving_domain,
                    first_stopped_ms: 1_700_000_000_000,
                    last_run: source_run,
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
                *err_code_slot.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(err.code().to_owned());
            }
            done.notify_one();
            host.clock().sleep(Duration::from_millis(500)).await;
            Ok(())
        }
    });
}

/// A Run-index failure inside `record_transferred_refetch_stop` propagates as
/// an RPC error instead of returning a false `acked: true` (issue #4473).
#[test]
fn handoff_domain_propagates_refetch_stop_write_failure() {
    let crawl_id = "sim-stop-err-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let rpc_err_code: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|_, _| HandlePlan::default()),
        );
        let ready = Arc::new(Notify::new());
        let done = Arc::new(Notify::new());

        spawn_idle_member_host(
            &mut sim,
            LEAD,
            env.seed().wrapping_add(31),
            &root,
            &cluster,
            1500,
        );
        spawn_handoff_sender_host(
            &mut sim,
            HandoffSenderSpec {
                seed: env.seed().wrapping_add(32),
                root: root.clone(),
                cluster: cluster.clone(),
                crawl_id: crawl_id.to_owned(),
                moving_domain: fixture.peer_domain.clone(),
                target_run: fixture.lead_run.clone(),
                source_run: fixture.peer_run.clone(),
                ready: Arc::clone(&ready),
                done: Arc::clone(&done),
                err_code_slot: Arc::clone(&rpc_err_code),
            },
        );

        let driver_root = root.clone();
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let ready = Arc::clone(&ready);
            let done = Arc::clone(&done);
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &[
                        json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                        json!({ "url": format!("https://{peer_domain}/1"), "label": "page" }),
                    ],
                    &[lead_domain.as_str(), peer_domain.as_str()],
                    true,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(30)).await;
                let conn = Connection::open(per_major_run_index(&driver_root, LEAD))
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
    let err_code = rpc_err_code
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        err_code.as_deref(),
        Some(ProtocolFailure::InternalError.name()),
        "HandoffDomainHandler must return InternalError when record_transferred_refetch_stop fails"
    );
    let trace = String::from_utf8(captured.written()).unwrap();
    assert!(
        domain_transitions_at_epoch(&trace, &fixture.peer_domain, 2).is_empty(),
        "failed refetch stop write must not emit ack_handoff: {trace}"
    );
}

fn assert_source_domain_rows_preserved(root: &Path, member: &str, run_id: &RunId, domain: &str) {
    let db_path = per_major_runs(root, member)
        .join(run_id.as_str())
        .join("run.sqlite");
    let conn = Connection::open(&db_path).expect("open source Partition run.sqlite");
    let pending_ids: Vec<String> = conn
        .prepare("SELECT id FROM work_items WHERE domain_key = ?1 AND status = 'pending'")
        .unwrap()
        .query_map([domain], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(
        !pending_ids.is_empty(),
        "live source must preserve pending work_items for `{domain}` on failed handoff"
    );
    for id in &pending_ids {
        let payload_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM payloads WHERE request = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            payload_count, 1,
            "live source must preserve payload row for pending work_item `{id}`"
        );
        let visited_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM visited WHERE crawl_request = ?1",
                [id.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            visited_count, 1,
            "live source must preserve visited row for pending work_item `{id}`"
        );
    }
    assert_eq!(
        read_domain_state(&conn, domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "live source must preserve partition_domain_state for `{domain}` on failed handoff"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(root, member), run_id)
            .iter()
            .any(|stop| stop.domain == domain && stop.cause == "challenge"),
        "live source must preserve refetch_stops for `{domain}` on failed handoff"
    );
}

/// Regression for #4475: when all 8 `PEER_HANDOFF_DOMAIN` retries fail during a
/// live Partition drain, pending `work_items`, `payloads`, `visited`,
/// `partition_domain_state`, and `refetch_stops` stay intact on the source.
#[test]
fn live_handoff_retry_exhaustion_preserves_source_pending_items_and_state() {
    let crawl_id = "sim-4475-retry-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let drain_err: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| HandlePlan {
            delay: if member == WORKER_A {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(25)
            },
            enqueue: Vec::new(),
            record: json!({ "url": req_params["crawl_request"]["url"] }),
        }),
    );
    let trigger_drain = Arc::new(Notify::new());
    let done_drain = Arc::new(Notify::new());

    {
        let dir = root.join(LEAD);
        let peer_cluster = cluster.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let drain_err = Arc::clone(&drain_err);
        let peer_domain = fixture.peer_domain.clone();
        let peer_run = fixture.peer_run.clone();
        let seed = env.seed().wrapping_add(61);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let drain_err = Arc::clone(&drain_err);
            let peer_domain = peer_domain.clone();
            let peer_run = peer_run.clone();
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_drain.notified().await;
                let req = DrainDomainsRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    source_run_id: peer_run.clone(),
                    source_partition: 1,
                    map_epoch: 2,
                    moves: vec![DomainMove {
                        domain_key: peer_domain,
                        from_partition: 1,
                        from_member: WORKER_A.to_owned(),
                        from_run_id: peer_run,
                        to_partition: 2,
                        to_member: WORKER_B.to_owned(),
                        to_run_id: RunId::parse(&format!("{crawl_id}-p2")).unwrap(),
                        to_peer_address: format!("{WORKER_B}:{PEER_PORT}"),
                        map_epoch: 2,
                    }],
                    reconcile_withdrawn_target: false,
                };
                if let Err(err) = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    WORKER_A.to_owned(),
                    format!("{WORKER_A}:{PEER_PORT}"),
                    PEER_DRAIN_DOMAINS.to_owned(),
                    serde_json::to_value(req).unwrap(),
                )
                .await
                {
                    *drain_err.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(err.to_string());
                }
                done_drain.notify_one();
                host.clock().sleep(Duration::from_millis(500)).await;
                Ok(())
            }
        });
    }
    spawn_idle_member_host(
        &mut sim,
        WORKER_A,
        env.seed().wrapping_add(62),
        &root,
        &cluster,
        2500,
    );

    let driver_root = root.clone();
    let lead_domain = fixture.lead_domain.clone();
    let peer_domain = fixture.peer_domain.clone();
    let peer_run = fixture.peer_run.clone();
    sim.client("driver", move |host: Host| {
        let driver_root = driver_root.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let lead_domain = lead_domain.clone();
        let peer_domain = peer_domain.clone();
        let peer_run = peer_run.clone();
        async move {
            host.clock().sleep(Duration::from_millis(25)).await;
            let seeds = vec![
                json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                json!({ "url": format!("https://{peer_domain}/1"), "label": "page", "payload": { "n": 1 } }),
                json!({ "url": format!("https://{peer_domain}/2"), "label": "page", "payload": { "n": 2 } }),
                json!({ "url": format!("https://{peer_domain}/3"), "label": "page", "payload": { "n": 3 } }),
            ];
            let params = build_crawl_start_params(
                crawl_id,
                2,
                &seeds,
                &[lead_domain.as_str(), peer_domain.as_str()],
                true,
            );
            let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                .await
                .map_err(|e| format!("crawl.start failed: {e}"))?;
            host.clock().sleep(Duration::from_millis(40)).await;
            attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;
            let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                .map_err(|e| format!("open worker-a run-index: {e}"))?;
            idx.execute(
                "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                 VALUES (?1, ?2, 'challenge', NULL, '2026-11-28T00:00:00Z')",
                (peer_domain.as_str(), peer_run.as_str()),
            )
            .map_err(|e| format!("plant refetch stop: {e}"))?;
            drop(idx);
            trigger_drain.notify_one();
            done_drain.notified().await;
            Ok(())
        }
    });

    sim.run().expect("retry exhaustion simulation completes");
    assert!(
        drain_err
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some(),
        "drain must fail after 8 unreachable handoff RPC attempts"
    );
    assert_source_domain_rows_preserved(&root, WORKER_A, &fixture.peer_run, &fixture.peer_domain);
}

/// Regression for #4475: when a live Partition drains to an already-ended
/// receiver that returns `acked: false`, pending `work_items`, `payloads`,
/// `visited`, `partition_domain_state`, and `refetch_stops` remain intact on
/// the live source Partition.
#[test]
fn live_handoff_unacked_receiver_preserves_source_pending_items_and_state() {
    let crawl_id = "sim-4475-unacked-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| HandlePlan {
            delay: if member == WORKER_A {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(5)
            },
            enqueue: Vec::new(),
            record: json!({ "url": req_params["crawl_request"]["url"] }),
        }),
    );
    let trigger_leave = Arc::new(Notify::new());
    let done_leave = Arc::new(Notify::new());

    spawn_idle_member_host(
        &mut sim,
        LEAD,
        env.seed().wrapping_add(71),
        &root,
        &cluster,
        3000,
    );
    spawn_departing_member_host(
        &mut sim,
        DepartingMemberSpec {
            seed: env.seed().wrapping_add(72),
            start,
            root: root.clone(),
            cluster: cluster.clone(),
            departing_run: fixture.peer_run.clone(),
            stops_to_plant: vec![fixture.peer_domain.clone()],
            trigger_leave: Arc::clone(&trigger_leave),
            done_leave: Arc::clone(&done_leave),
        },
    );

    let driver_root = root.clone();
    let lead_domain = fixture.lead_domain.clone();
    let peer_domain = fixture.peer_domain.clone();
    let lead_run = fixture.lead_run.clone();
    let peer_run = fixture.peer_run.clone();
    sim.client("driver", move |host: Host| {
        let driver_root = driver_root.clone();
        let trigger_leave = Arc::clone(&trigger_leave);
        let done_leave = Arc::clone(&done_leave);
        let lead_domain = lead_domain.clone();
        let peer_domain = peer_domain.clone();
        let lead_run = lead_run.clone();
        let peer_run = peer_run.clone();
        async move {
            host.clock().sleep(Duration::from_millis(25)).await;
            let seeds = vec![
                json!({ "url": format!("https://{lead_domain}/only"), "label": "page" }),
                json!({ "url": format!("https://{peer_domain}/1"), "label": "page", "payload": { "n": 1 } }),
                json!({ "url": format!("https://{peer_domain}/2"), "label": "page", "payload": { "n": 2 } }),
                json!({ "url": format!("https://{peer_domain}/3"), "label": "page", "payload": { "n": 3 } }),
                json!({ "url": format!("https://{peer_domain}/4"), "label": "page", "payload": { "n": 4 } }),
            ];
            let params = build_crawl_start_params(
                crawl_id,
                2,
                &seeds,
                &[lead_domain.as_str(), peer_domain.as_str()],
                false,
            );
            let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                .await
                .map_err(|e| format!("crawl.start failed: {e}"))?;
            wait_for_run_lifecycle(
                &host,
                LEAD,
                lead_run.as_str(),
                "finished",
                Duration::from_secs(2),
            )
            .await?;
            attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;
            trigger_leave.notify_one();
            done_leave.notified().await;
            Ok(())
        }
    });

    sim.run()
        .expect("live unacked handoff simulation completes");
    assert_source_domain_rows_preserved(&root, WORKER_A, &fixture.peer_run, &fixture.peer_domain);
    assert!(
        !read_lead_departed_runs(&root, crawl_id).contains(&fixture.peer_run),
        "unacked live removal drain must skip archival"
    );
}

fn build_single_item_handoff_request(
    crawl_id: &str,
    from_run: &RunId,
    to_run: &RunId,
    domain: &str,
    url: String,
) -> HandoffDomainRequest {
    let mut domain_state = BTreeMap::new();
    domain_state.insert(
        "wall_allowance".to_owned(),
        json!({ "refetch_stopped": true }),
    );
    HandoffDomainRequest {
        crawl_id: RunId::parse(crawl_id).unwrap(),
        from_partition: 1,
        from_member: WORKER_A.to_owned(),
        to_partition: 0,
        to_run_id: to_run.clone(),
        to_member: LEAD.to_owned(),
        map_epoch: 2,
        sender_run_epoch: 1,
        snapshot: DomainHandoffSnapshot {
            domain_key: domain.to_owned(),
            pending: vec![DomainHandoffItem {
                url,
                label: "page".to_owned(),
                payload: None,
                method: HttpMethod::get(),
                body: None,
                key: None,
                priority: 0,
                forefront: false,
                depth: 0,
                domain_key: domain.to_owned(),
            }],
            seen_fingerprints: vec![format!("https://{domain}/already-seen")],
            domain_state,
        },
        refetch_stops: vec![TransferredRefetchStop {
            domain: domain.to_owned(),
            first_stopped_ms: 1_700_000_000_000,
            last_run: from_run.clone(),
            cause: "challenge".to_owned(),
            project_file: None,
        }],
        adopted: false,
    }
}

#[derive(Clone, Default)]
struct CrossStoreHandoffResults {
    stop_write_err: Option<String>,
    run_sqlite_err: Option<String>,
    clean_ack: Option<HandoffDomainResponse>,
}

/// Regression for #4502:
/// 1. Writing `refetch_stops` happens BEFORE `install_domain_handoff_if_live`,
///    so a `run-index.sqlite` write failure leaves `run.sqlite` completely clean
///    (zero pending `work_items`, `visited`, or `partition_domain_state`).
/// 2. A `run.sqlite` write failure rolls back newly inserted `refetch_stops`
///    without removing pre-existing stops.
/// 3. Once a handoff commits durably without `activate_domain`, pausing and
///    resuming (`run.resume`) preserves the durable `__goodfetch_held_incoming`
///    fence until `PEER_ACTIVATE_DOMAIN` unfences it.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4502 cross-store atomicity and durable held_incoming resume simulation"
)]
fn handoff_stop_write_failure_and_durable_held_incoming_survive_resume() {
    let crawl_id = "sim-4502-durability-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let held_url = format!("https://{}/held-after-resume", fixture.peer_domain);

    let fetched_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let f_cb = Arc::clone(&fetched_urls);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default();
            HandlePlan {
                // Keep Lead's initial URL in flight long enough for Steps 1-3,
                // while allowing the resumed held URL to complete quickly once unfenced.
                delay: if member == LEAD && url.ends_with("/1") {
                    Duration::from_millis(400)
                } else {
                    Duration::from_millis(10)
                },
                enqueue: Vec::new(),
                record: json!({ "url": url }),
            }
        }),
    )
    .with_fetch_observers(
        Arc::new(move |_, _, url| {
            f_cb.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(url.to_owned());
        }),
        Arc::new(|_, _, _| {}),
    );

    let step1_go = Arc::new(Notify::new());
    let step1_done = Arc::new(Notify::new());
    let step2_go = Arc::new(Notify::new());
    let step2_done = Arc::new(Notify::new());
    let step3_go = Arc::new(Notify::new());
    let step3_done = Arc::new(Notify::new());
    let step4_go = Arc::new(Notify::new());
    let step4_done = Arc::new(Notify::new());
    let results: Arc<Mutex<CrossStoreHandoffResults>> =
        Arc::new(Mutex::new(CrossStoreHandoffResults::default()));

    let mut sim = Simulation::new(env.seed(), start);
    spawn_idle_member_host(
        &mut sim,
        LEAD,
        env.seed().wrapping_add(81),
        &root,
        &cluster,
        4500,
    );

    {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let seed = env.seed().wrapping_add(82);
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let held_url = held_url.clone();
        let step1_go = Arc::clone(&step1_go);
        let step1_done = Arc::clone(&step1_done);
        let step2_go = Arc::clone(&step2_go);
        let step2_done = Arc::clone(&step2_done);
        let step3_go = Arc::clone(&step3_go);
        let step3_done = Arc::clone(&step3_done);
        let step4_go = Arc::clone(&step4_go);
        let step4_done = Arc::clone(&step4_done);
        let results = Arc::clone(&results);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let held_url = held_url.clone();
            let step1_go = Arc::clone(&step1_go);
            let step1_done = Arc::clone(&step1_done);
            let step2_go = Arc::clone(&step2_go);
            let step2_done = Arc::clone(&step2_done);
            let step3_go = Arc::clone(&step3_go);
            let step3_done = Arc::clone(&step3_done);
            let step4_go = Arc::clone(&step4_go);
            let step4_done = Arc::clone(&step4_done);
            let results = Arc::clone(&results);
            async move {
                let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                let req = build_single_item_handoff_request(
                    crawl_id,
                    &peer_run,
                    &lead_run,
                    &peer_domain,
                    held_url,
                );
                let payload = serde_json::to_value(&req).unwrap();

                // Step 1: stop write fails on Lead -> must fail before run.sqlite install.
                step1_go.notified().await;
                if let Err(err) = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_HANDOFF_DOMAIN.to_owned(),
                    payload.clone(),
                )
                .await
                {
                    results
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .stop_write_err = Some(err.code().to_owned());
                }
                step1_done.notify_one();

                // Step 2: run.sqlite install fails -> must roll back newly inserted stop.
                step2_go.notified().await;
                if let Err(err) = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_HANDOFF_DOMAIN.to_owned(),
                    payload.clone(),
                )
                .await
                {
                    results
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .run_sqlite_err = Some(err.code().to_owned());
                }
                step2_done.notify_one();

                // Step 3: clean handoff install (no activate yet).
                step3_go.notified().await;
                let ack_raw = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_HANDOFF_DOMAIN.to_owned(),
                    payload,
                )
                .await
                .map_err(|e| format!("clean handoff failed: {e}"))?;
                let ack: HandoffDomainResponse = serde_json::from_value(ack_raw)
                    .map_err(|e| format!("decode handoff ack: {e}"))?;
                results
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clean_ack = Some(ack);
                step3_done.notify_one();

                // Step 4: activate after Lead has paused and resumed via `run.resume`.
                step4_go.notified().await;
                let activate = ActivateDomainRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    from_member: WORKER_A.to_owned(),
                    from_partition: 1,
                    target_run_id: lead_run,
                    member: LEAD.to_owned(),
                    domain_key: peer_domain,
                    map_epoch: 2,
                    reconcile_withdrawn_source: false,
                };
                let _ = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_ACTIVATE_DOMAIN.to_owned(),
                    serde_json::to_value(&activate).unwrap(),
                )
                .await
                .map_err(|e| format!("activate_domain after resume failed: {e}"))?;
                step4_done.notify_one();

                host.clock().sleep(Duration::from_millis(1000)).await;
                Ok(())
            }
        });
    }

    let driver_root = root.clone();
    let driver_cluster = cluster.clone();
    let lead_domain = fixture.lead_domain.clone();
    let peer_domain = fixture.peer_domain.clone();
    let lead_run = fixture.lead_run.clone();
    let fetched_check = Arc::clone(&fetched_urls);
    let held_url_check = held_url.clone();
    sim.client("driver", move |host: Host| {
        let driver_root = driver_root.clone();
        let driver_cluster = driver_cluster.clone();
        let lead_domain = lead_domain.clone();
        let peer_domain = peer_domain.clone();
        let lead_run = lead_run.clone();
        let fetched_check = Arc::clone(&fetched_check);
        let held_url_check = held_url_check.clone();
        let step1_go = Arc::clone(&step1_go);
        let step1_done = Arc::clone(&step1_done);
        let step2_go = Arc::clone(&step2_go);
        let step2_done = Arc::clone(&step2_done);
        let step3_go = Arc::clone(&step3_go);
        let step3_done = Arc::clone(&step3_done);
        let step4_go = Arc::clone(&step4_go);
        let step4_done = Arc::clone(&step4_done);
        async move {
            host.clock().sleep(Duration::from_millis(25)).await;
            let params = build_crawl_start_params(
                crawl_id,
                2,
                &[
                    json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/1"), "label": "page" }),
                ],
                &[lead_domain.as_str(), peer_domain.as_str()],
                false,
            );
            let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                .await
                .map_err(|e| format!("crawl.start failed: {e}"))?;
            host.clock().sleep(Duration::from_millis(60)).await;

            let lead_index = per_major_run_index(&driver_root, LEAD);
            let lead_run_file = per_major_runs(&driver_root, LEAD)
                .join(lead_run.as_str())
                .join("run.sqlite");

            // Plant a pre-existing stop for `lead_domain` so rollback preserves it,
            // then inject a BEFORE INSERT failure on `refetch_stops`.
            {
                let idx = Connection::open(&lead_index)
                    .map_err(|e| format!("open lead run-index: {e}"))?;
                idx.execute(
                    "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                     VALUES (?1, ?2, 'preexisting', NULL, '2026-11-28T00:00:00Z')",
                    (lead_domain.as_str(), lead_run.as_str()),
                )
                .map_err(|e| format!("plant preexisting stop: {e}"))?;
                idx.execute_batch(
                    "CREATE TRIGGER fail_refetch_insert
                     BEFORE INSERT ON refetch_stops
                     BEGIN
                         SELECT RAISE(ABORT, 'injected refetch stop failure');
                     END;",
                )
                .map_err(|e| format!("create fail_refetch_insert trigger: {e}"))?;
            }

            // Step 1: stop write fails -> lead run.sqlite must have ZERO rows for `peer_domain`.
            step1_go.notify_one();
            step1_done.notified().await;
            {
                let conn = Connection::open(&lead_run_file)
                    .map_err(|e| format!("open lead run.sqlite: {e}"))?;
                let pending_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM work_items WHERE domain_key = ?1",
                        [peer_domain.as_str()],
                        |r| r.get(0),
                    )
                    .map_err(|e| format!("count work_items: {e}"))?;
                if pending_count != 0 {
                    return Err(format!(
                        "stop-write failure leaked {pending_count} work_items into lead run.sqlite"
                    )
                    .into());
                }
                let state_count: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM partition_domain_state WHERE domain_key = ?1",
                        [peer_domain.as_str()],
                        |r| r.get(0),
                    )
                    .map_err(|e| format!("count partition_domain_state: {e}"))?;
                if state_count != 0 {
                    return Err(format!(
                        "stop-write failure leaked {state_count} partition_domain_state rows into lead run.sqlite"
                    )
                    .into());
                }
            }

            // Step 2: drop stop trigger, inject BEFORE INSERT on work_items ->
            // stop write runs first then rolls back when run.sqlite install fails.
            {
                let idx = Connection::open(&lead_index)
                    .map_err(|e| format!("open lead run-index: {e}"))?;
                idx.execute_batch("DROP TRIGGER fail_refetch_insert;")
                    .map_err(|e| format!("drop stop trigger: {e}"))?;
            }
            {
                let conn = Connection::open(&lead_run_file)
                    .map_err(|e| format!("open lead run.sqlite: {e}"))?;
                conn.busy_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("busy_timeout: {e}"))?;
                conn.execute_batch(
                    "CREATE TRIGGER fail_work_item_insert
                     BEFORE INSERT ON work_items
                     BEGIN
                         SELECT RAISE(ABORT, 'injected work_items install failure');
                     END;",
                )
                .map_err(|e| format!("create work_item trigger: {e}"))?;
            }
            step2_go.notify_one();
            step2_done.notified().await;
            {
                let stops = RunIndex::read_refetch_stops_file(&lead_index, &lead_run);
                if stops.iter().any(|s| s.domain == peer_domain) {
                    return Err(
                        "failed run.sqlite install must roll back newly inserted refetch_stop"
                            .into(),
                    );
                }
                if !stops
                    .iter()
                    .any(|s| s.domain == lead_domain && s.cause == "preexisting")
                {
                    return Err("rollback must preserve pre-existing refetch_stops".into());
                }
            }

            // Step 3: drop work_items trigger, install handoff cleanly WITHOUT activate.
            {
                let conn = Connection::open(&lead_run_file)
                    .map_err(|e| format!("open lead run.sqlite: {e}"))?;
                conn.busy_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("busy_timeout: {e}"))?;
                conn.execute_batch("DROP TRIGGER fail_work_item_insert;")
                    .map_err(|e| format!("drop work_item trigger: {e}"))?;
            }
            step3_go.notify_one();
            step3_done.notified().await;

            // Pause Lead's Partition Run so all in-memory PartitionHandoffs / Admission
            // state is dropped, then resume via `run.resume` + `crawl.serve`.
            // Wait until Lead's own initial URL has completed so only the held
            // domain remains pending.
            host.clock().sleep(Duration::from_millis(450)).await;
            let _ = unary_member_rpc(
                host.owner(),
                LEAD,
                "run.pause",
                json!({ "run_id": lead_run }),
            )
            .await
            .map_err(|e| format!("run.pause failed: {e}"))?;
            wait_for_run_lifecycle(
                &host,
                LEAD,
                lead_run.as_str(),
                "stopped",
                Duration::from_secs(2),
            )
            .await?;
            let _ = resume_and_serve_member_crawl_rpc(
                host.owner(),
                LEAD,
                json!({
                    "run_id": lead_run,
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": false,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 0 }
                        }
                    }
                }),
                lead_run.as_str(),
                driver_cluster,
            )
            .await
            .map_err(|e| format!("run.resume + crawl.serve failed: {e}"))?;

            // Wait while unfenced: durable `__goodfetch_held_incoming` MUST prevent
            // crawling `held_url_check` AND keep this non-keep_alive Partition running.
            host.clock().sleep(Duration::from_millis(250)).await;
            let progress_while_held = unary_member_rpc(
                host.owner(),
                LEAD,
                "run.progress",
                json!({ "run_id": lead_run }),
            )
            .await
            .map_err(|e| format!("run.progress while held failed: {e}"))?;
            if progress_while_held["lifecycle"] != "running" {
                return Err(format!(
                    "resumed Partition did not stay running while held_incoming was active: {progress_while_held}"
                )
                .into());
            }
            let fetched_before_activate: Vec<String> = fetched_check
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if fetched_before_activate.contains(&held_url_check) {
                return Err(format!(
                    "resumed Partition prematurely crawled durably held domain before activate_domain: {fetched_before_activate:?}"
                )
                .into());
            }

            // Step 4: activate_domain -> durable fence clears, `held_url_check`
            // is crawled, and the Partition finishes cleanly.
            step4_go.notify_one();
            step4_done.notified().await;
            wait_for_run_lifecycle(
                &host,
                LEAD,
                lead_run.as_str(),
                "finished",
                Duration::from_secs(2),
            )
            .await?;
            if !fetched_check
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&held_url_check)
            {
                return Err(
                    "activated domain item was not crawled after durable fence cleared".into(),
                );
            }
            Ok(())
        }
    });

    sim.run()
        .expect("#4502 cross-store durability and resume simulation completes");
    let CrossStoreHandoffResults {
        stop_write_err: err1,
        run_sqlite_err: err2,
        clean_ack: ack3,
    } = results
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(err1.as_deref(), Some(ProtocolFailure::InternalError.name()));
    assert_eq!(err2.as_deref(), Some(ProtocolFailure::InternalError.name()));
    assert!(
        ack3.as_ref().is_some_and(|a| a.acked && a.installed == 1),
        "clean handoff must ack with 1 installed item: {ack3:?}"
    );
    let lead_run_file = per_major_runs(&root, LEAD)
        .join(fixture.lead_run.as_str())
        .join("run.sqlite");
    let conn = Connection::open(&lead_run_file).unwrap();
    let held_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM partition_domain_state WHERE domain_key = ?1 AND area = '__goodfetch_held_incoming'",
            [fixture.peer_domain.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        held_rows, 0,
        "activate_domain must delete durable __goodfetch_held_incoming sentinel"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, LEAD), &fixture.lead_run)
            .iter()
            .any(|s| s.domain == fixture.peer_domain && s.cause == "challenge"),
        "transferred refetch_stop must survive pause + resume + activate"
    );
}

/// Regression for #4502: when `activate_acked_domain` fails mid-loop in
/// `execute_domain_handoffs`, the coordinator logs the error, skips source
/// cleanup for the unactivated domain, and continues handing off remaining
/// moves to surviving Partitions instead of aborting the loop.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "3-member simulation exercising mid-loop activate failure and continuation across two surviving receivers"
)]
fn mid_loop_activate_failure_continues_remaining_moves_and_retains_failed_source() {
    let crawl_id = "sim-4502-midloop-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_three_member_partial_domains(crawl_id);
    let drain_resp: Arc<Mutex<Option<DrainDomainsResponse>>> = Arc::new(Mutex::new(None));

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A, WORKER_B],
        Arc::new(|member, req_params| HandlePlan {
            delay: if member == WORKER_A {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(10)
            },
            enqueue: Vec::new(),
            record: json!({ "url": req_params["crawl_request"]["url"] }),
        }),
    );
    let trigger_drain = Arc::new(Notify::new());
    let done_drain = Arc::new(Notify::new());

    {
        let dir = root.join(LEAD);
        let peer_cluster = cluster.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let drain_resp = Arc::clone(&drain_resp);
        let fixture = ThreeMemberPartialFixture {
            lead_domain: fixture.lead_domain.clone(),
            peer_b_domain: fixture.peer_b_domain.clone(),
            moving_to_lead: fixture.moving_to_lead.clone(),
            moving_to_peer_b: fixture.moving_to_peer_b.clone(),
            lead_run: fixture.lead_run.clone(),
            departing_run: fixture.departing_run.clone(),
            peer_b_run: fixture.peer_b_run.clone(),
        };
        let seed = env.seed().wrapping_add(91);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let drain_resp = Arc::clone(&drain_resp);
            let departing_run = fixture.departing_run.clone();
            let lead_run = fixture.lead_run.clone();
            let peer_b_run = fixture.peer_b_run.clone();
            let moving_to_lead = fixture.moving_to_lead.clone();
            let moving_to_peer_b = fixture.moving_to_peer_b.clone();
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_drain.notified().await;
                let req = DrainDomainsRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    source_run_id: departing_run.clone(),
                    source_partition: 1,
                    map_epoch: 2,
                    moves: vec![
                        DomainMove {
                            domain_key: moving_to_lead,
                            from_partition: 1,
                            from_member: WORKER_A.to_owned(),
                            from_run_id: departing_run.clone(),
                            to_partition: 0,
                            to_member: LEAD.to_owned(),
                            to_run_id: lead_run,
                            to_peer_address: format!("{LEAD}:{PEER_PORT}"),
                            map_epoch: 2,
                        },
                        DomainMove {
                            domain_key: moving_to_peer_b,
                            from_partition: 1,
                            from_member: WORKER_A.to_owned(),
                            from_run_id: departing_run,
                            to_partition: 2,
                            to_member: WORKER_B.to_owned(),
                            to_run_id: peer_b_run,
                            to_peer_address: format!("{WORKER_B}:{PEER_PORT}"),
                            map_epoch: 2,
                        },
                    ],
                    reconcile_withdrawn_target: false,
                };
                let raw = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    WORKER_A.to_owned(),
                    format!("{WORKER_A}:{PEER_PORT}"),
                    PEER_DRAIN_DOMAINS.to_owned(),
                    serde_json::to_value(req).unwrap(),
                )
                .await
                .map_err(|e| {
                    format!(
                        "PEER_DRAIN_DOMAINS should continue past mid-loop activate failure: {e}"
                    )
                })?;
                let resp: DrainDomainsResponse = serde_json::from_value(raw)
                    .map_err(|e| format!("decode DrainDomainsResponse: {e}"))?;
                *drain_resp.lock().unwrap_or_else(PoisonError::into_inner) = Some(resp);
                done_drain.notify_one();
                host.clock().sleep(Duration::from_millis(800)).await;
                Ok(())
            }
        });
    }
    spawn_idle_member_host(
        &mut sim,
        WORKER_A,
        env.seed().wrapping_add(92),
        &root,
        &cluster,
        3000,
    );
    spawn_idle_member_host(
        &mut sim,
        WORKER_B,
        env.seed().wrapping_add(93),
        &root,
        &cluster,
        3000,
    );

    let driver_root = root.clone();
    let lead_domain = fixture.lead_domain.clone();
    let peer_b_domain = fixture.peer_b_domain.clone();
    let moving_to_lead = fixture.moving_to_lead.clone();
    let moving_to_peer_b = fixture.moving_to_peer_b.clone();
    let lead_run = fixture.lead_run.clone();
    let departing_run = fixture.departing_run.clone();
    sim.client("driver", move |host: Host| {
        let driver_root = driver_root.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let lead_domain = lead_domain.clone();
        let peer_b_domain = peer_b_domain.clone();
        let moving_to_lead = moving_to_lead.clone();
        let moving_to_peer_b = moving_to_peer_b.clone();
        let lead_run = lead_run.clone();
        let departing_run = departing_run.clone();
        async move {
            host.clock().sleep(Duration::from_millis(25)).await;
            let seeds = vec![
                json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                json!({ "url": format!("https://{peer_b_domain}/1"), "label": "page" }),
                json!({ "url": format!("https://{moving_to_lead}/1"), "label": "page", "payload": { "n": 1 } }),
                json!({ "url": format!("https://{moving_to_lead}/2"), "label": "page", "payload": { "n": 2 } }),
                json!({ "url": format!("https://{moving_to_lead}/3"), "label": "page", "payload": { "n": 3 } }),
                json!({ "url": format!("https://{moving_to_peer_b}/1"), "label": "page", "payload": { "n": 4 } }),
                json!({ "url": format!("https://{moving_to_peer_b}/2"), "label": "page", "payload": { "n": 5 } }),
                json!({ "url": format!("https://{moving_to_peer_b}/3"), "label": "page", "payload": { "n": 6 } }),
            ];
            let params = build_crawl_start_params(
                crawl_id,
                3,
                &seeds,
                &[
                    lead_domain.as_str(),
                    peer_b_domain.as_str(),
                    moving_to_lead.as_str(),
                    moving_to_peer_b.as_str(),
                ],
                true,
            );
            let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                .await
                .map_err(|e| format!("crawl.start failed: {e}"))?;
            host.clock().sleep(Duration::from_millis(40)).await;

            attach_wall_state(&driver_root, WORKER_A, &departing_run, &moving_to_lead)?;
            attach_wall_state(&driver_root, WORKER_A, &departing_run, &moving_to_peer_b)?;
            let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                .map_err(|e| format!("open worker-a run-index: {e}"))?;
            for domain in [&moving_to_lead, &moving_to_peer_b] {
                idx.execute(
                    "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                     VALUES (?1, ?2, 'challenge', NULL, '2026-11-28T00:00:00Z')",
                    (domain.as_str(), departing_run.as_str()),
                )
                .map_err(|e| format!("plant refetch stop: {e}"))?;
            }
            drop(idx);

            // Inject a DELETE failure on Lead's `partition_domain_state` so move 1's
            // `PEER_HANDOFF_DOMAIN` (INSERT) acks cleanly while `PEER_ACTIVATE_DOMAIN`
            // (DELETE `__goodfetch_held_incoming`) fails mid-loop.
            let lead_run_file = per_major_runs(&driver_root, LEAD)
                .join(lead_run.as_str())
                .join("run.sqlite");
            let conn = Connection::open(&lead_run_file)
                .map_err(|e| format!("open lead run.sqlite: {e}"))?;
            conn.busy_timeout(Duration::from_secs(5))
                .map_err(|e| format!("busy_timeout: {e}"))?;
            conn.execute_batch(
                "CREATE TRIGGER fail_activate_delete
                 BEFORE DELETE ON partition_domain_state
                 BEGIN
                     SELECT RAISE(ABORT, 'injected activate unfence failure');
                 END;",
            )
            .map_err(|e| format!("create fail_activate_delete trigger: {e}"))?;
            drop(conn);

            trigger_drain.notify_one();
            done_drain.notified().await;
            Ok(())
        }
    });

    sim.run()
        .expect("mid-loop activate failure simulation completes");
    let resp = drain_resp
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("PEER_DRAIN_DOMAINS must return DrainDomainsResponse");
    assert_eq!(
        resp.handed_off,
        vec![fixture.moving_to_peer_b.clone()],
        "move 2 must succeed while move 1 (failed activate) is excluded from handed_off"
    );
    // Move 1 (`moving_to_lead`) failed activate -> source rows and refetch_stops must remain intact.
    assert_source_domain_rows_preserved(
        &root,
        WORKER_A,
        &fixture.departing_run,
        &fixture.moving_to_lead,
    );
    // Move 2 (`moving_to_peer_b`) succeeded -> installed on worker-b and removed from worker-a.
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(&root, WORKER_B),
            &fixture.peer_b_run,
        )
        .iter()
        .any(|s| s.domain == fixture.moving_to_peer_b && s.cause == "challenge"),
        "move 2 refetch_stop must reach surviving receiver worker-b"
    );
    let source_db = per_major_runs(&root, WORKER_A)
        .join(fixture.departing_run.as_str())
        .join("run.sqlite");
    let conn = Connection::open(&source_db).unwrap();
    assert_eq!(
        read_domain_state(&conn, &fixture.moving_to_peer_b, "wall_allowance").unwrap(),
        None,
        "move 2 domain state must be deleted from source after ack+activate"
    );
}

fn read_lead_crawl_record(root: &Path, crawl_id: &str) -> PartitionedCrawlRecord {
    let store_path = per_major_run_index(root, LEAD)
        .parent()
        .unwrap()
        .join("partitioned-crawls.sqlite");
    let conn = Connection::open_with_flags(
        &store_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .unwrap();
    let raw: String = conn
        .query_row(
            "SELECT record_json FROM partitioned_crawls WHERE crawl_id = ?1",
            [crawl_id],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

/// Regression for #4501 (a + b): `PartitionAdoptHook` archives the departed
/// Partition's committed report, usage, datasets, and records into Lead's
/// `record.departed`, deletes acked `refetch_stops` from the kept volume's
/// sibling `run-index.sqlite` (preserving other runs' stops), and stays
/// idempotent on repeat `runs adopt`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4501 runs adopt archival, aggregation, kept run-index cleanup, and idempotency simulation"
)]
fn adopt_archives_departed_partition_and_cleans_kept_run_index() {
    let crawl_id = "sim-4501-arch-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);

    let peer_first_done = Arc::new(Notify::new());
    let peer_first_done_cb = Arc::clone(&peer_first_done);
    let expected_first_url = format!("https://{}/1", fixture.peer_domain);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new({
            let lead_domain = fixture.lead_domain.clone();
            move |member, req_params| {
                let url = req_params["crawl_request"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                HandlePlan {
                    delay: if url.contains(&lead_domain) {
                        Duration::from_millis(800)
                    } else {
                        Duration::from_millis(10)
                    },
                    enqueue: Vec::new(),
                    record: json!({ "url": url, "member": member }),
                }
            }
        }),
    )
    .with_fetch_observers(
        Arc::new(|_, _, _| {}),
        Arc::new(move |member, _, url| {
            if member == WORKER_A && url == expected_first_url {
                peer_first_done_cb.notify_one();
            }
        }),
    );

    let trigger_adopt = Arc::new(Notify::new());
    let done_adopt = Arc::new(Notify::new());
    let first_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));
    let second_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));
    let final_report: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let final_dataset_list: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let final_dataset_page: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let final_usage: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));

    let mut sim = Simulation::new(env.seed(), start);
    {
        let dir = root.join(LEAD);
        let adopt_root = root.clone();
        let peer_cluster = cluster.clone();
        let seed = env.seed().wrapping_add(101);
        let peer_run = fixture.peer_run.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let first_outcome = Arc::clone(&first_outcome);
        let second_outcome = Arc::clone(&second_outcome);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let adopt_root = adopt_root.clone();
            let peer_cluster = peer_cluster.clone();
            let peer_run = peer_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let first_outcome = Arc::clone(&first_outcome);
            let second_outcome = Arc::clone(&second_outcome);
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_adopt.notified().await;
                let kept_folder = per_major_runs(&adopt_root, WORKER_A).join(peer_run.as_str());
                let hook = running
                    .adopt_hooks
                    .first()
                    .expect("PartitionAdoptHook registered");
                let first = hook
                    .try_adopt_folder(
                        kept_folder.clone(),
                        Some(WORKER_A.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("first try_adopt_folder failed: {e}"))?;
                *first_outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(first);
                let second = hook
                    .try_adopt_folder(
                        kept_folder,
                        Some(WORKER_A.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("repeat try_adopt_folder failed: {e}"))?;
                *second_outcome
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(second);
                done_adopt.notify_one();
                host.clock().sleep(Duration::from_millis(2000)).await;
                Ok(())
            }
        });
    }
    spawn_idle_member_host(
        &mut sim,
        WORKER_A,
        env.seed().wrapping_add(102),
        &root,
        &cluster,
        2500,
    );

    {
        let driver_root = root.clone();
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let peer_first_done = Arc::clone(&peer_first_done);
        let final_report = Arc::clone(&final_report);
        let final_dataset_list = Arc::clone(&final_dataset_list);
        let final_dataset_page = Arc::clone(&final_dataset_page);
        let final_usage = Arc::clone(&final_usage);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let peer_first_done = Arc::clone(&peer_first_done);
            let final_report = Arc::clone(&final_report);
            let final_dataset_list = Arc::clone(&final_dataset_list);
            let final_dataset_page = Arc::clone(&final_dataset_page);
            let final_usage = Arc::clone(&final_usage);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = json!({
                    "run_id": crawl_id,
                    "partitions": 2,
                    "seeds": [
                        { "url": format!("https://{lead_domain}/1"), "label": "page" },
                        { "url": format!("https://{peer_domain}/1"), "label": "page" },
                        { "url": format!("https://{peer_domain}/2"), "label": "page" },
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": false,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 500 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                // Wait deterministically until worker-a commits `/1`, while `/2` waits on the 500ms delay.
                peer_first_done.notified().await;
                host.clock().sleep(Duration::from_millis(40)).await;
                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": peer_run }),
                )
                .await
                .map_err(|e| format!("run.pause failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "stopped",
                    Duration::from_secs(2),
                )
                .await?;

                attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;
                {
                    let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                        .map_err(|e| format!("open worker-a run-index: {e}"))?;
                    idx.execute(
                        "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at) VALUES
                         (?1, ?2, 'challenge', NULL, '2026-12-09T00:00:00Z'),
                         (?1, 'other-run', 'challenge', NULL, '2026-12-09T00:00:00Z')",
                        (peer_domain.as_str(), peer_run.as_str()),
                    )
                    .map_err(|e| format!("plant refetch stops: {e}"))?;
                }

                trigger_adopt.notify_one();
                done_adopt.notified().await;

                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;
                let report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("run.report failed: {e}"))?;
                let usage = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.usage",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("run.usage failed: {e}"))?;
                let datasets = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "dataset.list",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("dataset.list failed: {e}"))?;
                let page = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "dataset.page",
                    json!({ "run_id": crawl_id, "dataset": "pages", "limit": 20 }),
                )
                .await
                .map_err(|e| format!("dataset.page failed: {e}"))?;
                *final_report.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
                *final_usage.lock().unwrap_or_else(PoisonError::into_inner) = Some(usage);
                *final_dataset_list
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(datasets);
                *final_dataset_page
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(page);
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4501 runs adopt archival + kept run-index cleanup simulation completes");

    let first = first_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("first adopt outcome");
    assert!(
        matches!(first, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.len() == 1 && skipped.is_empty()),
        "first adopt must succeed cleanly: {first:?}"
    );
    let second = second_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("second adopt outcome");
    assert!(
        matches!(second, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.is_empty() && skipped == &vec![fixture.peer_run.as_str().to_owned()]),
        "repeat adopt must be idempotent: {second:?}"
    );

    // Kept run-index.sqlite must have acked stop deleted and unrelated run kept.
    let kept_stops =
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, WORKER_A), &fixture.peer_run);
    assert!(
        kept_stops.is_empty(),
        "acked refetch_stops must be deleted from kept run-index.sqlite: {kept_stops:?}"
    );
    let other_stops = RunIndex::read_refetch_stops_file(
        &per_major_run_index(&root, WORKER_A),
        &RunId::parse("other-run").unwrap(),
    );
    assert_eq!(
        other_stops.len(),
        1,
        "unrelated run's refetch_stop in kept run-index.sqlite must stay intact"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, LEAD), &fixture.lead_run)
            .iter()
            .any(|s| s.domain == fixture.peer_domain),
        "Lead must receive transferred refetch_stop"
    );

    // Lead record.departed must hold the archived departed Partition with its committed record.
    let record = read_lead_crawl_record(&root, crawl_id);
    assert_eq!(
        record.departed.len(),
        1,
        "departed Partition must be archived exactly once"
    );
    assert_eq!(record.departed[0].run_id, fixture.peer_run);
    assert_eq!(
        record.departed[0].records.get("pages").map(Vec::len),
        Some(1),
        "archived departed Partition must retain its committed record"
    );

    // Aggregated RPCs include both archived worker-a work and Lead's adopted work.
    let report = final_report
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("run.report");
    assert_eq!(report["lifecycle"], "finished", "{report}");
    let usage = final_usage
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("run.usage");
    assert!(
        usage["requests"].as_u64().unwrap_or(0) >= 3,
        "aggregated usage must include departed + surviving requests: {usage}"
    );
    let ds_list = final_dataset_list
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("dataset.list");
    assert_eq!(
        ds_list["datasets"][0]["committed"].as_u64(),
        Some(3),
        "aggregated dataset.list must sum departed + surviving committed records: {ds_list}"
    );
    let ds_page = final_dataset_page
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("dataset.page");
    let page_entries: BTreeSet<(String, String)> = ds_page["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| {
            Some((
                r["value"]["member"].as_str()?.to_owned(),
                r["value"]["url"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(
        page_entries,
        BTreeSet::from([
            (
                LEAD.to_owned(),
                format!("https://{}/1", fixture.lead_domain)
            ),
            (
                WORKER_A.to_owned(),
                format!("https://{}/1", fixture.peer_domain)
            ),
            (
                LEAD.to_owned(),
                format!("https://{}/2", fixture.peer_domain)
            ),
        ]),
        "aggregated dataset.page must include worker-a's archived record and lead's adopted record"
    );
}

/// Regression for #4501 (c): when a domain's primary rendezvous owner is
/// already `Lifecycle::Finished` during `runs adopt`:
/// - `pending.is_empty()` -> `HandoffDomainHandler` performs offline install
///   (`visited` `handoff:<domain_key>`, `partition_domain_state`, `refetch_stops`)
///   directly into the finished owner's stores and returns `acked: true`.
/// - `!pending.is_empty()` -> `PEER_REROUTE_ADOPTED_DOMAIN` installs an
///   explicit `domain_overrides` entry at `map_epoch + 1` pointing to the next
///   live Partition (`worker-b`), which accepts, activates, and crawls the
///   pending work item.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "3-host simulation exercising both closed-owner offline-install and live-reroute branches"
)]
fn adopt_into_finished_owner_offline_installs_settled_and_reroutes_pending() {
    let crawl_id = "sim-4501-closed-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();

    let lead_slot = slot_for(0, LEAD, crawl_id);
    let departing_slot = slot_for(1, WORKER_A, crawl_id);
    let live_slot = slot_for(2, WORKER_B, crawl_id);
    let map_before = PartitionMap::new(
        1,
        vec![lead_slot.clone(), departing_slot.clone(), live_slot.clone()],
    );
    let map_after = map_without_member(&map_before, WORKER_A).unwrap();
    let mut lead_domain = None;
    let mut worker_b_domain = None;
    let mut to_lead_domains = Vec::new();
    for idx in 0..400_u32 {
        let candidate = format!("closed-{idx}.test");
        let before = map_before.owner_of(&candidate).member.as_str();
        let after = map_after.owner_of(&candidate).member.as_str();
        if before == LEAD && lead_domain.is_none() {
            lead_domain = Some(candidate);
        } else if before == WORKER_B && worker_b_domain.is_none() {
            worker_b_domain = Some(candidate);
        } else if before == WORKER_A && after == LEAD && to_lead_domains.len() < 2 {
            to_lead_domains.push(candidate);
        }
        if lead_domain.is_some() && worker_b_domain.is_some() && to_lead_domains.len() == 2 {
            break;
        }
    }
    let lead_domain = lead_domain.expect("lead domain");
    let worker_b_domain = worker_b_domain.expect("worker-b domain");
    let settled_domain = to_lead_domains[0].clone();
    let pending_domain = to_lead_domains[1].clone();

    let fetched_by_member: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let fetched_cb = Arc::clone(&fetched_by_member);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A, WORKER_B],
        Arc::new({
            let worker_b_domain = worker_b_domain.clone();
            move |member, req_params| {
                let url = req_params["crawl_request"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                HandlePlan {
                    delay: if url.contains(&worker_b_domain) {
                        Duration::from_millis(800)
                    } else {
                        Duration::from_millis(10)
                    },
                    enqueue: Vec::new(),
                    record: json!({ "url": url, "member": member }),
                }
            }
        }),
    )
    .with_fetch_observers(
        Arc::new(move |member, _, url| {
            fetched_cb
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((member.to_owned(), url.to_owned()));
        }),
        Arc::new(|_, _, _| {}),
    );

    let trigger_adopt = Arc::new(Notify::new());
    let done_adopt = Arc::new(Notify::new());
    let adopt_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let mut sim = Simulation::new(env.seed(), start);
    {
        let dir = root.join(LEAD);
        let adopt_root = root.clone();
        let peer_cluster = cluster.clone();
        let seed = env.seed().wrapping_add(111);
        let departing_run = departing_slot.run_id.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let adopt_outcome = Arc::clone(&adopt_outcome);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let adopt_root = adopt_root.clone();
            let peer_cluster = peer_cluster.clone();
            let departing_run = departing_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let adopt_outcome = Arc::clone(&adopt_outcome);
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_adopt.notified().await;
                let kept_folder =
                    per_major_runs(&adopt_root, WORKER_A).join(departing_run.as_str());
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
                *adopt_outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                done_adopt.notify_one();
                host.clock().sleep(Duration::from_millis(2000)).await;
                Ok(())
            }
        });
    }
    spawn_idle_member_host(
        &mut sim,
        WORKER_A,
        env.seed().wrapping_add(112),
        &root,
        &cluster,
        2500,
    );
    spawn_idle_member_host(
        &mut sim,
        WORKER_B,
        env.seed().wrapping_add(113),
        &root,
        &cluster,
        3000,
    );

    {
        let driver_root = root.clone();
        let lead_domain = lead_domain.clone();
        let worker_b_domain = worker_b_domain.clone();
        let settled_domain = settled_domain.clone();
        let pending_domain = pending_domain.clone();
        let lead_run = lead_slot.run_id.clone();
        let departing_run = departing_slot.run_id.clone();
        let live_run = live_slot.run_id.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let lead_domain = lead_domain.clone();
            let worker_b_domain = worker_b_domain.clone();
            let settled_domain = settled_domain.clone();
            let pending_domain = pending_domain.clone();
            let lead_run = lead_run.clone();
            let departing_run = departing_run.clone();
            let live_run = live_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = json!({
                    "run_id": crawl_id,
                    "partitions": 3,
                    "seeds": [
                        { "url": format!("https://{lead_domain}/1"), "label": "page" },
                        { "url": format!("https://{worker_b_domain}/1"), "label": "page" },
                        { "url": format!("https://{settled_domain}/done"), "label": "page" },
                        { "url": format!("https://{pending_domain}/1"), "label": "page" },
                        { "url": format!("https://{pending_domain}/2"), "label": "page" },
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": false,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 2 }
                        },
                        "network": {
                            "resolve": memory_resolve([
                                lead_domain.as_str(),
                                worker_b_domain.as_str(),
                                settled_domain.as_str(),
                                pending_domain.as_str(),
                            ])
                        },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 400 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;

                // Wait for Lead to finish completely (`Lifecycle::Finished`, terminal)
                // while worker-a settles `settled_domain/done` + `pending_domain/1`
                // and leaves `pending_domain/2` pending under the 400ms politeness delay.
                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;
                host.clock().sleep(Duration::from_millis(80)).await;
                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": departing_run }),
                )
                .await
                .map_err(|e| format!("run.pause failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    departing_run.as_str(),
                    "stopped",
                    Duration::from_secs(2),
                )
                .await?;

                attach_wall_state(&driver_root, WORKER_A, &departing_run, &settled_domain)?;
                attach_wall_state(&driver_root, WORKER_A, &departing_run, &pending_domain)?;
                {
                    let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                        .map_err(|e| format!("open worker-a run-index: {e}"))?;
                    for domain in [&settled_domain, &pending_domain] {
                        idx.execute(
                            "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                             VALUES (?1, ?2, 'challenge', NULL, '2026-12-09T00:00:00Z')",
                            (domain.as_str(), departing_run.as_str()),
                        )
                        .map_err(|e| format!("plant refetch stop: {e}"))?;
                    }
                }

                trigger_adopt.notify_one();
                done_adopt.notified().await;

                // Wait for live worker-b to finish both its own URL and the rerouted pending URL.
                wait_for_run_lifecycle(
                    &host,
                    WORKER_B,
                    live_run.as_str(),
                    "finished",
                    Duration::from_secs(3),
                )
                .await?;
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4501 closed-owner offline-install + live-reroute simulation completes");

    let outcome = adopt_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("adopt outcome");
    assert!(
        matches!(outcome, AdoptHookOutcome::Handled { ref skipped, .. } if skipped.is_empty()),
        "both settled (offline-installed) and pending (rerouted) domains must succeed: {outcome:?}"
    );

    // 1. Offline install into Lead's FINISHED run.sqlite + run-index.sqlite for `settled_domain`.
    let lead_run_file = per_major_runs(&root, LEAD)
        .join(lead_slot.run_id.as_str())
        .join("run.sqlite");
    let lead_conn =
        Connection::open_with_flags(&lead_run_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let expected_tag = format!("handoff:{settled_domain}");
    let visited_count: i64 = lead_conn
        .query_row(
            "SELECT COUNT(*) FROM visited WHERE crawl_request = ?1",
            [expected_tag.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        visited_count >= 1,
        "finished Lead must receive settled_domain seen_fingerprints tagged `{expected_tag}`"
    );
    assert_eq!(
        read_domain_state(&lead_conn, &settled_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "finished Lead must receive settled_domain partition_domain_state offline"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, LEAD), &lead_slot.run_id)
            .iter()
            .any(|s| s.domain == settled_domain),
        "finished Lead must receive settled_domain refetch_stop offline"
    );

    // 2. Rerouted `pending_domain` moved to live `worker-b` via `domain_overrides` at epoch+1.
    let expected_pending_url = format!("https://{pending_domain}/2");
    let fetched = fetched_by_member
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        fetched
            .iter()
            .any(|(member, url)| member == WORKER_B && url == &expected_pending_url),
        "rerouted live worker-b must crawl `{expected_pending_url}`: {fetched:?}"
    );
    let worker_b_run_file = per_major_runs(&root, WORKER_B)
        .join(live_slot.run_id.as_str())
        .join("run.sqlite");
    let worker_b_conn =
        Connection::open_with_flags(&worker_b_run_file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        read_domain_state(&worker_b_conn, &pending_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "rerouted live worker-b must receive pending_domain partition_domain_state"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(&root, WORKER_B),
            &live_slot.run_id,
        )
        .iter()
        .any(|s| s.domain == pending_domain),
        "rerouted live worker-b must receive pending_domain refetch_stop"
    );

    // 3. Lead persisted `domain_overrides[pending_domain] == 2` and archived worker-a;
    //    worker-a's kept `run-index.sqlite` has both stops deleted.
    let record = read_lead_crawl_record(&root, crawl_id);
    assert_eq!(
        record.map.domain_overrides.get(&pending_domain),
        Some(&live_slot.partition),
        "Lead map must record domain_override pinning pending_domain to worker-b"
    );
    assert!(
        record.map.map_epoch >= 3,
        "reroute must bump map_epoch beyond removal epoch: {}",
        record.map.map_epoch
    );
    assert_eq!(
        record
            .departed
            .iter()
            .map(|d| d.run_id.clone())
            .collect::<Vec<_>>(),
        vec![departing_slot.run_id.clone()],
        "departed worker-a must be archived once all domains ack"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(&root, WORKER_A),
            &departing_slot.run_id,
        )
        .is_empty(),
        "kept run-index.sqlite must delete all acked stops"
    );
}

/// Regression for #4501 (c): when a kept Partition has pending work items and
/// EVERY surviving Partition is already `Lifecycle::Finished`, `runs adopt`
/// fails closed (`skipped` includes the kept Partition's Run ID, pending rows,
/// `partition_domain_state`, and `refetch_stops` remain intact on the kept
/// volume, and `PEER_ARCHIVE_PARTITION` is skipped).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-host simulation verifying all-finished fail-closed runs adopt path"
)]
fn adopt_with_pending_fails_closed_when_all_surviving_owners_are_finished() {
    let crawl_id = "sim-4501-allclosed-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);

    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| HandlePlan {
            delay: Duration::from_millis(10),
            enqueue: Vec::new(),
            record: json!({ "url": req_params["crawl_request"]["url"], "member": member }),
        }),
    );

    let trigger_adopt = Arc::new(Notify::new());
    let done_adopt = Arc::new(Notify::new());
    let adopt_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let mut sim = Simulation::new(env.seed(), start);
    {
        let dir = root.join(LEAD);
        let adopt_root = root.clone();
        let peer_cluster = cluster.clone();
        let seed = env.seed().wrapping_add(121);
        let peer_run = fixture.peer_run.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let adopt_outcome = Arc::clone(&adopt_outcome);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let adopt_root = adopt_root.clone();
            let peer_cluster = peer_cluster.clone();
            let peer_run = peer_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let adopt_outcome = Arc::clone(&adopt_outcome);
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_adopt.notified().await;
                let kept_folder = per_major_runs(&adopt_root, WORKER_A).join(peer_run.as_str());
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
                *adopt_outcome.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                done_adopt.notify_one();
                host.clock().sleep(Duration::from_millis(400)).await;
                Ok(())
            }
        });
    }
    spawn_idle_member_host(
        &mut sim,
        WORKER_A,
        env.seed().wrapping_add(122),
        &root,
        &cluster,
        2000,
    );

    {
        let driver_root = root.clone();
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = json!({
                    "run_id": crawl_id,
                    "partitions": 2,
                    "seeds": [
                        { "url": format!("https://{lead_domain}/1"), "label": "page" },
                        { "url": format!("https://{peer_domain}/1"), "label": "page", "payload": { "n": 1 } },
                        { "url": format!("https://{peer_domain}/2"), "label": "page", "payload": { "n": 2 } },
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": false,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 500 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;
                host.clock().sleep(Duration::from_millis(50)).await;
                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": peer_run }),
                )
                .await
                .map_err(|e| format!("run.pause failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "stopped",
                    Duration::from_secs(2),
                )
                .await?;

                attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;
                {
                    let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                        .map_err(|e| format!("open worker-a run-index: {e}"))?;
                    idx.execute(
                        "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                         VALUES (?1, ?2, 'challenge', NULL, '2026-12-09T00:00:00Z')",
                        (peer_domain.as_str(), peer_run.as_str()),
                    )
                    .map_err(|e| format!("plant refetch stop: {e}"))?;
                }

                trigger_adopt.notify_one();
                done_adopt.notified().await;
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4501 all-closed fail-closed simulation completes");

    let outcome = adopt_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("adopt outcome");
    assert!(
        matches!(outcome, AdoptHookOutcome::Handled { ref adopted, ref skipped } if adopted.is_empty() && skipped == &vec![fixture.peer_run.as_str().to_owned()]),
        "all-closed surviving owners must fail closed into skipped: {outcome:?}"
    );
    assert_source_domain_rows_preserved(&root, WORKER_A, &fixture.peer_run, &fixture.peer_domain);
    assert!(
        read_lead_departed_runs(&root, crawl_id).is_empty(),
        "failed-closed adopt must not archive departed Partition"
    );
}

/// Regression for #4504: custom `run_state.location` + `per_install` layout
/// (`goodfetch-install` VFS) support `dataset.page` (`ReadRecordsHandler`),
/// ended-source `on_removal_drain` handoff + archival + post-ack cleanup, and
/// offline `runs adopt` from a custom `run_state.location` folder.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-host simulation exercising custom run_state.location + per_install VFS across dataset.page and ended-source removal drain"
)]
fn custom_run_state_location_and_per_install_support_ended_handoff_and_records() {
    use goodfetch_engine::home::RunStateLocation;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::run_state::install::{INSTALL_FILE, InstallDatabase};

    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let crawl_id = "sim-custom-loc-install";
    let fixture = pick_two_member_domains(crawl_id);
    let lead_custom_runs = root.join("custom-storage").join("lead-runs");
    let worker_a_custom_runs = root.join("custom-storage").join("worker-a-runs");
    let worker_a_per_major = root.join(WORKER_A).join("0.1");
    let lead_per_major = root.join(LEAD).join("0.1");

    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(|member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            HandlePlan {
                delay: Duration::from_millis(10),
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    );

    let trigger_drain = Arc::new(Notify::new());
    let done_drain = Arc::new(Notify::new());
    let trigger_shutdown = Arc::new(Notify::new());
    let pre_drain_records = Arc::new(Mutex::new(0usize));
    let post_drain_records = Arc::new(Mutex::new(0usize));

    let mut sim = Simulation::new(env.seed(), env.start_time());

    // Lead host: custom `run_state.location` + `per_install` layout.
    {
        let dir = root.join(LEAD);
        let custom_runs = lead_custom_runs.clone();
        let peer_cluster = cluster.clone();
        let trigger_shutdown = Arc::clone(&trigger_shutdown);
        let seed = env.seed().wrapping_add(131);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let custom_runs = custom_runs.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_shutdown = Arc::clone(&trigger_shutdown);
            async move {
                let running = start_member_host_with_storage(
                    LEAD,
                    seed,
                    dir,
                    &host,
                    peer_cluster,
                    RunStateLocation::Folder(custom_runs),
                    true,
                )
                .await
                .map_err(|e| format!("{e}"))?;
                trigger_shutdown.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    // Worker A host: custom `run_state.location` + `per_install` layout.
    {
        let dir = root.join(WORKER_A);
        let custom_runs = worker_a_custom_runs.clone();
        let peer_cluster = cluster.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let trigger_shutdown = Arc::clone(&trigger_shutdown);
        let seed = env.seed().wrapping_add(132);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let custom_runs = custom_runs.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let trigger_shutdown = Arc::clone(&trigger_shutdown);
            async move {
                let running = start_member_host_with_storage(
                    WORKER_A,
                    seed,
                    dir,
                    &host,
                    peer_cluster.clone(),
                    RunStateLocation::Folder(custom_runs),
                    true,
                )
                .await
                .map_err(|e| format!("{e}"))?;
                trigger_drain.notified().await;
                let ctx = running.membership_context(&host);
                let deadline = host.clock().now() + Duration::from_secs(3);
                for hook in running.hooks.iter() {
                    let _ = hook
                        .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                        .await;
                }
                peer_cluster.remove_member(WORKER_A);
                done_drain.notify_one();
                trigger_shutdown.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    // Driver: start crawl, wait for worker-a to finish while lead stays live,
    // verify `dataset.page` over `per_install` + custom location, plant domain
    // state & refetch stop on worker-a's ended Partition, drain worker-a, then
    // finish and verify report & transferred state.
    {
        let driver_root = root.clone();
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let peer_run = fixture.peer_run.clone();
        let worker_a_runs = worker_a_custom_runs.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let trigger_shutdown = Arc::clone(&trigger_shutdown);
        let pre_drain_records = Arc::clone(&pre_drain_records);
        let post_drain_records = Arc::clone(&post_drain_records);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let peer_run = peer_run.clone();
            let worker_a_runs = worker_a_runs.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let trigger_shutdown = Arc::clone(&trigger_shutdown);
            let pre_drain_records = Arc::clone(&pre_drain_records);
            let post_drain_records = Arc::clone(&post_drain_records);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = json!({
                    "run_id": crawl_id,
                    "partitions": 2,
                    "seeds": [
                        { "url": format!("https://{lead_domain}/1"), "label": "page" },
                        { "url": format!("https://{lead_domain}/2"), "label": "page" },
                        { "url": format!("https://{peer_domain}/1"), "label": "page" },
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": false,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 500 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;

                // Worker A has 1 seed -> finishes quickly while Lead stays live
                // waiting 500ms before fetching its second seed.
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;

                // Read union records via `dataset.page` (`ReadRecordsHandler`)
                // while both Partitions use custom `run_state.location` + `per_install`.
                let page_before = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "dataset.page",
                    json!({ "run_id": crawl_id, "dataset": "pages" }),
                )
                .await
                .map_err(|e| format!("dataset.page before drain failed: {e}"))?;
                let before_count = page_before["records"].as_array().map_or(0, Vec::len);
                *pre_drain_records
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = before_count;

                // Plant `partition_domain_state` directly inside Worker A's live
                // `per_install` VFS and `refetch_stops` in Worker A's `run-index.sqlite`.
                {
                    let worker_a_run_file = worker_a_runs.join(peer_run.as_str()).join("run.sqlite");
                    let conn = Connection::open_with_flags_and_vfs(
                        &worker_a_run_file,
                        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                        "goodfetch-install",
                    )
                    .map_err(|e| format!("open worker-a per_install run.sqlite: {e}"))?;
                    attach_domain_state(
                        &conn,
                        &peer_domain,
                        "wall_allowance",
                        &json!({ "refetch_stopped": true, "source": "per_install_custom" }),
                    )
                    .map_err(|e| format!("attach_domain_state failed: {e}"))?;
                }
                {
                    let idx = Connection::open(per_major_run_index(&driver_root, WORKER_A))
                        .map_err(|e| format!("open worker-a run-index: {e}"))?;
                    idx.execute(
                        "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                         VALUES (?1, ?2, 'challenge', NULL, '2026-12-09T00:00:00Z')",
                        (peer_domain.as_str(), peer_run.as_str()),
                    )
                    .map_err(|e| format!("plant refetch stop: {e}"))?;
                }

                // Trigger ended-source `on_removal_drain` on Worker A.
                trigger_drain.notify_one();
                done_drain.notified().await;

                // Wait for the Partitioned crawl to finish on Lead.
                let report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("run.report failed: {e}"))?;
                if report["lifecycle"] != "finished" {
                    return Err(format!("expected finished report, got {report}").into());
                }
                let page_after = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "dataset.page",
                    json!({ "run_id": crawl_id, "dataset": "pages" }),
                )
                .await
                .map_err(|e| format!("dataset.page after drain failed: {e}"))?;
                let after_count = page_after["records"].as_array().map_or(0, Vec::len);
                *post_drain_records
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = after_count;

                trigger_shutdown.notify_waiters();
                host.clock().sleep(Duration::from_millis(100)).await;
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4504 custom run_state.location + per_install simulation completes");

    // Verify neither default nor custom paths hold on-disk `run.sqlite` files;
    // both live in `<per_major>/run-state.sqlite`.
    assert!(
        !per_major_runs(&root, WORKER_A)
            .join(fixture.peer_run.as_str())
            .join("run.sqlite")
            .exists(),
        "default runs dir must not hold worker-a run.sqlite"
    );
    assert!(
        !worker_a_custom_runs
            .join(fixture.peer_run.as_str())
            .join("run.sqlite")
            .exists(),
        "per_install custom runs dir must not hold on-disk run.sqlite"
    );
    assert!(worker_a_per_major.join(INSTALL_FILE).is_file());
    assert!(lead_per_major.join(INSTALL_FILE).is_file());

    let pre = *pre_drain_records
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let post = *post_drain_records
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(
        pre >= 2,
        "dataset.page before drain must read records from both custom-location per_install Partitions (got {pre})"
    );
    assert_eq!(
        post, 3,
        "dataset.page after drain must preserve worker-a archived records plus lead records"
    );

    // Verify Lead's `per_install` database holds transferred `partition_domain_state`
    // and Lead's `run-index.sqlite` holds transferred `refetch_stops`.
    let lead_stops =
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, LEAD), &fixture.lead_run);
    assert!(
        lead_stops
            .iter()
            .any(|s| s.domain == fixture.peer_domain && s.cause == "challenge"),
        "transferred refetch stop must land on Lead: {lead_stops:?}"
    );
    {
        let lead_install = InstallDatabase::open(
            &lead_per_major.join(INSTALL_FILE),
            &lead_custom_runs,
            &RunStateOptions::default(),
        )
        .expect("reopen lead InstallDatabase");
        let conn = Connection::open_with_flags_and_vfs(
            lead_custom_runs
                .join(fixture.lead_run.as_str())
                .join("run.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            lead_install.vfs(),
        )
        .expect("open lead run.sqlite in per_install");
        let state = read_domain_state(&conn, &fixture.peer_domain, "wall_allowance")
            .expect("read transferred state");
        assert_eq!(
            state,
            Some(json!({ "refetch_stopped": true, "source": "per_install_custom" })),
            "ended-source per_install handoff must transfer partition_domain_state to Lead"
        );
    }

    // Verify Worker A's `per_install` database cleaned up transferred `partition_domain_state`
    // after Lead acked.
    {
        let worker_install = InstallDatabase::open(
            &worker_a_per_major.join(INSTALL_FILE),
            &worker_a_custom_runs,
            &RunStateOptions::default(),
        )
        .expect("reopen worker-a InstallDatabase");
        let conn = Connection::open_with_flags_and_vfs(
            worker_a_custom_runs
                .join(fixture.peer_run.as_str())
                .join("run.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            worker_install.vfs(),
        )
        .expect("open worker-a run.sqlite in per_install");
        let remaining = read_domain_state(&conn, &fixture.peer_domain, "wall_allowance")
            .expect("read cleaned state");
        assert_eq!(
            remaining, None,
            "transferred partition_domain_state must be deleted from worker-a per_install DB after ack"
        );
    }
}

/// Regression for #4504: offline `runs adopt` succeeds when a removed member's
/// kept Partition folder lives under a custom `run_state.location` outside
/// `<per_major>/runs`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-host simulation exercising offline runs adopt on a custom run_state.location folder"
)]
fn custom_run_state_location_supports_offline_runs_adopt() {
    use goodfetch_engine::home::RunStateLocation;

    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let custom_adopt_crawl = "sim-custom-loc-adopt";
    let adopt_fixture = pick_two_member_domains(custom_adopt_crawl);
    let custom_adopt_runs = root.join("custom-storage").join("adopt-worker-a");
    let adopt_cluster = SimCluster::new(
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
    let ready_adopt = Arc::new(Notify::new());
    let done_adopt = Arc::new(Notify::new());
    let stop_adopt = Arc::new(Notify::new());
    let adopt_result: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let mut adopt_sim = Simulation::new(env.seed().wrapping_add(140), env.start_time());
    {
        let dir = root.join("adopt-lead");
        let adopt_folder = custom_adopt_runs.join(adopt_fixture.peer_run.as_str());
        let peer_cluster = adopt_cluster.clone();
        let ready = Arc::clone(&ready_adopt);
        let done = Arc::clone(&done_adopt);
        let stop = Arc::clone(&stop_adopt);
        let result_slot = Arc::clone(&adopt_result);
        let seed = env.seed().wrapping_add(141);
        adopt_sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let adopt_folder = adopt_folder.clone();
            let peer_cluster = peer_cluster.clone();
            let ready = Arc::clone(&ready);
            let done = Arc::clone(&done);
            let stop = Arc::clone(&stop);
            let result_slot = Arc::clone(&result_slot);
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                ready.notified().await;
                let hook = running
                    .adopt_hooks
                    .first()
                    .expect("PartitionAdoptHook registered");
                let outcome = hook
                    .try_adopt_folder(
                        adopt_folder,
                        Some(WORKER_A.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("custom-location try_adopt_folder failed: {e}"))?;
                *result_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
                done.notify_one();
                stop.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }
    {
        let dir = root.join("adopt-worker-a");
        let custom_runs = custom_adopt_runs.clone();
        let peer_cluster = adopt_cluster.clone();
        let stop = Arc::clone(&stop_adopt);
        let seed = env.seed().wrapping_add(142);
        adopt_sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let custom_runs = custom_runs.clone();
            let peer_cluster = peer_cluster.clone();
            let stop = Arc::clone(&stop);
            async move {
                let running = start_member_host_with_storage(
                    WORKER_A,
                    seed,
                    dir,
                    &host,
                    peer_cluster,
                    RunStateLocation::Folder(custom_runs),
                    false,
                )
                .await
                .map_err(|e| format!("{e}"))?;
                stop.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }
    {
        let lead_domain = adopt_fixture.lead_domain.clone();
        let peer_domain = adopt_fixture.peer_domain.clone();
        let peer_run = adopt_fixture.peer_run.clone();
        let ready = Arc::clone(&ready_adopt);
        let done = Arc::clone(&done_adopt);
        let stop = Arc::clone(&stop_adopt);
        adopt_sim.client("driver", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let peer_run = peer_run.clone();
            let ready = Arc::clone(&ready);
            let done = Arc::clone(&done);
            let stop = Arc::clone(&stop);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let params = json!({
                    "run_id": custom_adopt_crawl,
                    "partitions": 2,
                    "seeds": [
                        { "url": format!("https://{lead_domain}/1"), "label": "page" },
                        { "url": format!("https://{peer_domain}/1"), "label": "page" },
                        { "url": format!("https://{peer_domain}/2"), "label": "page" },
                    ],
                    "labels": { "page": {} },
                    "datasets": [{ "name": "pages" }],
                    "settings": {
                        "fetch": { "tier": "http" },
                        "frontier": { "learning": false },
                        "run_state": { "durability": "full" },
                        "crawl": {
                            "keep_alive": true,
                            "scope": { "strategy": "all" },
                            "handler": { "concurrency": 1 }
                        },
                        "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 500 }
                        }
                    }
                });
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(50)).await;
                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": peer_run }),
                )
                .await
                .map_err(|e| format!("run.pause failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "stopped",
                    Duration::from_secs(2),
                )
                .await?;
                ready.notify_one();
                done.notified().await;
                stop.notify_waiters();
                host.clock().sleep(Duration::from_millis(50)).await;
                Ok(())
            }
        });
    }

    adopt_sim
        .run()
        .expect("#4504 custom run_state.location offline runs adopt simulation completes");
    assert!(
        custom_adopt_runs
            .join(adopt_fixture.peer_run.as_str())
            .join("run.sqlite")
            .is_file(),
        "custom run_state.location folder must hold worker-a run.sqlite"
    );
    let outcome = adopt_result
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("custom-location adopt outcome");
    assert!(
        matches!(outcome, AdoptHookOutcome::Handled { ref adopted, ref skipped } if !adopted.is_empty() && skipped.is_empty()),
        "custom run_state.location offline runs adopt must succeed cleanly: {outcome:?}"
    );
}

#[derive(Clone)]
struct UnackedDrainAdoptSignals {
    trigger_leave: Arc<Notify>,
    done_leave: Arc<Notify>,
    trigger_adopt: Arc<Notify>,
    done_adopt: Arc<Notify>,
    stop: Arc<Notify>,
}

/// Regression for #4505: when `on_removal_drain` emits `fence_domain` ->
/// `drain_inflight` -> `send_handoff` and a closed receiver (`worker-b`) returns
/// `acked: false`, a subsequent `runs adopt` completes the un-acked domain via
/// `adopt_handoff` -> `admit_domain` directly from `"sent"` (without re-emitting
/// `fence_domain`, and without re-emitting transitions for domains already
/// acked & admitted on `lead`). The full production NDJSON trace validates
/// end-to-end against `TracePartitionHandoff.tla`.
#[test]
fn unacked_removal_drain_followed_by_runs_adopt_matches_tla_trace() {
    let crawl_id = "sim-4505-unacked-adopt-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_three_member_partial_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let adopt_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A, WORKER_B],
            Arc::new(|member, req_params| HandlePlan {
                delay: if member == LEAD {
                    Duration::from_millis(300)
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
        let signals = UnackedDrainAdoptSignals {
            trigger_leave: Arc::new(Notify::new()),
            done_leave: Arc::new(Notify::new()),
            trigger_adopt: Arc::new(Notify::new()),
            done_adopt: Arc::new(Notify::new()),
            stop: Arc::new(Notify::new()),
        };

        // Lead host: stays live during `on_removal_drain`, then runs
        // `PartitionAdoptHook::try_adopt_folder` on Worker A's kept volume.
        {
            let dir = root.join(LEAD);
            let kept_folder = per_major_runs(&root, WORKER_A).join(fixture.departing_run.as_str());
            let peer_cluster = cluster.clone();
            let sig = signals.clone();
            let result_slot = Arc::clone(&adopt_outcome);
            let seed = env.seed().wrapping_add(151);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let kept_folder = kept_folder.clone();
                let peer_cluster = peer_cluster.clone();
                let sig = sig.clone();
                let result_slot = Arc::clone(&result_slot);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    sig.trigger_adopt.notified().await;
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
                    *result_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                    sig.done_adopt.notify_one();
                    sig.stop.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        // Worker B host: finishes its seed before `on_removal_drain` so it
        // declines live handoff (`acked: false`), then stays online as an ended
        // Partition so `runs adopt` installs offline (`pending.is_empty()`).
        {
            let dir = root.join(WORKER_B);
            let peer_cluster = cluster.clone();
            let sig = signals.clone();
            let seed = env.seed().wrapping_add(153);
            sim.host(WORKER_B, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let sig = sig.clone();
                async move {
                    let running = start_member_host(WORKER_B, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    sig.stop.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        // Worker A host: runs `on_removal_drain` (1/2 acked on Lead, 1/2
        // un-acked on Worker B), then shuts down cleanly leaving its kept volume.
        {
            let dir = root.join(WORKER_A);
            let peer_cluster = cluster.clone();
            let sig = signals.clone();
            let run_id = fixture.departing_run.clone();
            let stops_to_plant = vec![
                fixture.moving_to_lead.clone(),
                fixture.moving_to_peer_b.clone(),
            ];
            let seed = env.seed().wrapping_add(152);
            sim.host(WORKER_A, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let sig = sig.clone();
                let run_id = run_id.clone();
                let stops_to_plant = stops_to_plant.clone();
                async move {
                    let running =
                        start_member_host(WORKER_A, seed, dir, &host, peer_cluster.clone())
                            .await
                            .map_err(|e| format!("{e}"))?;
                    sig.trigger_leave.notified().await;
                    for domain in stops_to_plant {
                        running
                            .run_index
                            .record_transferred_refetch_stop(RefetchStopped {
                                domain,
                                first_stopped: start,
                                last_run: run_id.clone(),
                                cause: "challenge".to_owned(),
                                project_file: None,
                            })
                            .await
                            .map_err(|e| format!("plant refetch stop failed: {e}"))?;
                    }
                    let ctx = running.membership_context(&host);
                    let deadline = host.clock().now() + Duration::from_secs(2);
                    for hook in running.hooks.iter() {
                        let _ = hook
                            .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                            .await;
                    }
                    peer_cluster.remove_member(WORKER_A);
                    running.shutdown().await;
                    sig.done_leave.notify_one();
                    Ok(())
                }
            });
        }

        // Driver client: starts the 3-member crawl, triggers `on_removal_drain`,
        // then triggers `runs adopt`, then waits for Lead to finish.
        {
            let driver_spec = ThreeMemberDriverSpec {
                root: root.clone(),
                crawl_id: crawl_id.to_owned(),
                lead_domain: fixture.lead_domain.clone(),
                peer_b_domain: fixture.peer_b_domain.clone(),
                moving_to_lead: fixture.moving_to_lead.clone(),
                moving_to_peer_b: fixture.moving_to_peer_b.clone(),
                lead_run: fixture.lead_run.clone(),
                departing_run: fixture.departing_run.clone(),
                peer_b_run: fixture.peer_b_run.clone(),
                trigger_leave: Arc::clone(&signals.trigger_leave),
                done_leave: Arc::clone(&signals.done_leave),
            };
            let trigger_adopt = Arc::clone(&signals.trigger_adopt);
            let done_adopt = Arc::clone(&signals.done_adopt);
            let stop = Arc::clone(&signals.stop);
            sim.client("driver", move |host: Host| {
                let spec = driver_spec.clone();
                let trigger_adopt = Arc::clone(&trigger_adopt);
                let done_adopt = Arc::clone(&done_adopt);
                let stop = Arc::clone(&stop);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = vec![
                        json!({ "url": format!("https://{}/only-page", spec.moving_to_lead), "label": "page" }),
                        json!({ "url": format!("https://{}/only-page", spec.moving_to_peer_b), "label": "page" }),
                        json!({ "url": format!("https://{}/only-page", spec.peer_b_domain), "label": "page" }),
                    ];
                    for page in 1..=6_u32 {
                        seeds.push(json!({
                            "url": format!("https://{}/page-{page}", spec.lead_domain),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        &spec.crawl_id,
                        3,
                        &seeds,
                        &[
                            spec.lead_domain.as_str(),
                            spec.peer_b_domain.as_str(),
                            spec.moving_to_lead.as_str(),
                            spec.moving_to_peer_b.as_str(),
                        ],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    wait_for_run_lifecycle(
                        &host,
                        WORKER_A,
                        spec.departing_run.as_str(),
                        "finished",
                        Duration::from_secs(2),
                    )
                    .await?;
                    wait_for_run_lifecycle(
                        &host,
                        WORKER_B,
                        spec.peer_b_run.as_str(),
                        "finished",
                        Duration::from_secs(2),
                    )
                    .await?;
                    attach_wall_state(
                        &spec.root,
                        WORKER_A,
                        &spec.departing_run,
                        &spec.moving_to_lead,
                    )?;
                    attach_wall_state(
                        &spec.root,
                        WORKER_A,
                        &spec.departing_run,
                        &spec.moving_to_peer_b,
                    )?;
                    spec.trigger_leave.notify_one();
                    spec.done_leave.notified().await;
                    trigger_adopt.notify_one();
                    done_adopt.notified().await;
                    wait_for_run_lifecycle(
                        &host,
                        LEAD,
                        spec.lead_run.as_str(),
                        "finished",
                        Duration::from_secs(3),
                    )
                    .await?;
                    stop.notify_waiters();
                    Ok(())
                }
            });
        }

        sim.run()
    });
    outcome.expect("#4505 un-acked removal drain + runs adopt simulation succeeds");

    let trace = String::from_utf8(captured.written()).unwrap();
    let adopt_res = adopt_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("runs adopt outcome");
    assert!(
        matches!(adopt_res, AdoptHookOutcome::Handled { ref adopted, ref skipped } if !adopted.is_empty() && skipped.is_empty()),
        "runs adopt must complete remaining un-acked domain cleanly: {adopt_res:?}"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(&root, WORKER_B),
            &fixture.peer_b_run
        )
        .iter()
        .any(|stop| stop.domain == fixture.moving_to_peer_b && stop.cause == "challenge"),
        "closed receiver must receive refetch stop during runs adopt"
    );
    assert!(
        RunIndex::read_refetch_stops_file(
            &per_major_run_index(&root, WORKER_A),
            &fixture.departing_run
        )
        .is_empty(),
        "departed kept run-index.sqlite must have all refetch stops cleared after runs adopt"
    );
    let peer_b_db = Connection::open(
        per_major_runs(&root, WORKER_B)
            .join(fixture.peer_b_run.as_str())
            .join("run.sqlite"),
    )
    .unwrap();
    assert_eq!(
        read_domain_state(&peer_b_db, &fixture.moving_to_peer_b, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "closed receiver must receive partition_domain_state during runs adopt"
    );
    assert!(
        read_lead_departed_runs(&root, crawl_id).contains(&fixture.departing_run),
        "runs adopt must archive departing Partition once un-acked domain completes"
    );

    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.moving_to_lead, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "ack_handoff",
            "admit_domain",
        ],
        "already-acked domain must not emit duplicate transitions during runs adopt: {trace}"
    );
    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.moving_to_peer_b, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "adopt_handoff",
            "admit_domain",
        ],
        "un-acked domain must transition directly from sent via adopt_handoff without duplicate fence_domain: {trace}"
    );

    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!("{SCENARIO}-unacked-drain-adopt-seed-{}.ndjson", env.seed()),
            &trace,
        );
    }
}

/// Regression for #4505 (Disprove #1): when two departed members (`worker-a`
/// carrying only settled `work_items` for domain `d`, and `worker-b` carrying
/// pending `work_items`, `partition_domain_state`, and `refetch_stops` for the
/// same domain `d`) are adopted at the **same** `map_epoch`, adopting `worker-a`
/// first MUST NOT short-circuit `worker-b`'s `HandoffDomainRequest` via
/// `already_activated: true` and silently drop `worker-b`'s pending work.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "3-member multi-departure simulation exercising same-epoch sequential runs adopt from two departed volumes"
)]
#[expect(
    clippy::similar_names,
    reason = "worker_a and worker_b are the two distinct departing Group members"
)]
fn multi_departure_same_epoch_runs_adopt_installs_second_source_pending_work() {
    let crawl_id = "sim-4505-multi-dep-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_three_member_partial_domains(crawl_id);
    // Pick a domain owned by WORKER_B in the 3-member map (`peer_b_domain`),
    // while WORKER_A retains a settled `work_items` row for the same domain
    // (as happens when a domain previously belonged to WORKER_A before moving
    // to WORKER_B on an earlier membership epoch).
    let shared_domain = fixture.peer_b_domain.clone();
    let lead_domain = fixture.lead_domain.clone();
    let lead_run = fixture.lead_run.clone();
    let worker_a_run = fixture.departing_run.clone();
    let worker_b_run = fixture.peer_b_run.clone();

    let fetched_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fetched_cb = Arc::clone(&fetched_urls);

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A, WORKER_B],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            fetched_cb
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("{member}:{url}"));
            HandlePlan {
                delay: match member {
                    WORKER_A => Duration::from_millis(5),
                    WORKER_B => Duration::from_millis(250),
                    _ => Duration::from_millis(800),
                },
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    );

    let crash_workers = Arc::new(Notify::new());
    let worker_a_down = Arc::new(Notify::new());
    let worker_b_down = Arc::new(Notify::new());
    let trigger_adopt = Arc::new(Notify::new());
    let done_adopt = Arc::new(Notify::new());
    let stop_lead = Arc::new(Notify::new());

    // Lead host: removes both crashed workers (advancing map to `[LEAD]` at a
    // single epoch), then runs `runs adopt` on WORKER_A first, then WORKER_B
    // at the exact same `map_epoch`.
    {
        let dir = root.join(LEAD);
        let kept_a = per_major_runs(&root, WORKER_A).join(worker_a_run.as_str());
        let kept_b = per_major_runs(&root, WORKER_B).join(worker_b_run.as_str());
        let peer_cluster = cluster.clone();
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let stop_lead = Arc::clone(&stop_lead);
        let seed = env.seed().wrapping_add(161);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let kept_a = kept_a.clone();
            let kept_b = kept_b.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop_lead = Arc::clone(&stop_lead);
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_adopt.notified().await;
                let ctx = running.membership_context(&host);
                for departed in [WORKER_A, WORKER_B] {
                    peer_cluster.remove_member(departed);
                    for hook in running.hooks.iter() {
                        hook.on_member_removed(departed.to_owned(), ctx.clone())
                            .await;
                    }
                }
                let hook = running
                    .adopt_hooks
                    .first()
                    .expect("PartitionAdoptHook registered");
                // Adopt WORKER_A first (has settled row for `shared_domain`, pending: []).
                let out_a = hook
                    .try_adopt_folder(
                        kept_a,
                        Some(WORKER_A.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("adopt worker-a failed: {e}"))?;
                assert!(
                    matches!(out_a, AdoptHookOutcome::Handled { ref skipped, .. } if skipped.is_empty()),
                    "worker-a adopt must succeed: {out_a:?}"
                );
                // Adopt WORKER_B second at the exact SAME `map_epoch` (has pending URLs + state + stop).
                let out_b = hook
                    .try_adopt_folder(
                        kept_b,
                        Some(WORKER_B.to_owned()),
                        Arc::clone(&running.peer) as Arc<dyn AdoptPeerClient>,
                    )
                    .await
                    .map_err(|e| format!("adopt worker-b failed: {e}"))?;
                assert!(
                    matches!(out_b, AdoptHookOutcome::Handled { ref skipped, .. } if skipped.is_empty()),
                    "worker-b adopt must succeed: {out_b:?}"
                );
                done_adopt.notify_one();
                stop_lead.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    // Worker A host: shuts down when `crash_workers` fires.
    {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let crash_workers = Arc::clone(&crash_workers);
        let worker_a_down = Arc::clone(&worker_a_down);
        let seed = env.seed().wrapping_add(162);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let crash_workers = Arc::clone(&crash_workers);
            let worker_a_down = Arc::clone(&worker_a_down);
            async move {
                let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                crash_workers.notified().await;
                running.shutdown().await;
                worker_a_down.notify_one();
                Ok(())
            }
        });
    }

    // Worker B host: shuts down while holding pending work on `shared_domain`.
    {
        let dir = root.join(WORKER_B);
        let peer_cluster = cluster.clone();
        let crash_workers = Arc::clone(&crash_workers);
        let worker_b_down = Arc::clone(&worker_b_down);
        let seed = env.seed().wrapping_add(163);
        sim.host(WORKER_B, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let crash_workers = Arc::clone(&crash_workers);
            let worker_b_down = Arc::clone(&worker_b_down);
            async move {
                let running = start_member_host(WORKER_B, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                crash_workers.notified().await;
                running.shutdown().await;
                worker_b_down.notify_one();
                Ok(())
            }
        });
    }

    // Driver client: starts the 3-member crawl, plants WORKER_A's retained
    // settled `work_items` row for `shared_domain` plus WORKER_B's domain state
    // and refetch stop, shuts down both workers, runs sequential `runs adopt`,
    // and verifies Lead fetches WORKER_B's pending URLs.
    {
        let driver_root = root.clone();
        let shared_domain_d = shared_domain.clone();
        let lead_domain_d = lead_domain.clone();
        let worker_a_domain = fixture.moving_to_lead.clone();
        let lead_run_d = lead_run.clone();
        let worker_a_run_d = worker_a_run.clone();
        let worker_b_run_d = worker_b_run.clone();
        let crash_workers = Arc::clone(&crash_workers);
        let worker_a_down = Arc::clone(&worker_a_down);
        let worker_b_down = Arc::clone(&worker_b_down);
        let trigger_adopt = Arc::clone(&trigger_adopt);
        let done_adopt = Arc::clone(&done_adopt);
        let stop_lead = Arc::clone(&stop_lead);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let shared_domain_d = shared_domain_d.clone();
            let lead_domain_d = lead_domain_d.clone();
            let worker_a_domain = worker_a_domain.clone();
            let lead_run_d = lead_run_d.clone();
            let worker_a_run_d = worker_a_run_d.clone();
            let worker_b_run_d = worker_b_run_d.clone();
            let crash_workers = Arc::clone(&crash_workers);
            let worker_a_down = Arc::clone(&worker_a_down);
            let worker_b_down = Arc::clone(&worker_b_down);
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop_lead = Arc::clone(&stop_lead);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let mut seeds = vec![
                    json!({ "url": format!("https://{worker_a_domain}/a0"), "label": "page" }),
                    json!({ "url": format!("https://{worker_a_domain}/a1"), "label": "page" }),
                    json!({ "url": format!("https://{shared_domain_d}/u1"), "label": "page" }),
                    json!({ "url": format!("https://{shared_domain_d}/u2"), "label": "page" }),
                    json!({ "url": format!("https://{shared_domain_d}/u3"), "label": "page" }),
                ];
                for page in 1..=4_u32 {
                    seeds.push(json!({
                        "url": format!("https://{lead_domain_d}/lead-{page}"),
                        "label": "page"
                    }));
                }
                let params = build_crawl_start_params(
                    crawl_id,
                    3,
                    &seeds,
                    &[
                        lead_domain_d.as_str(),
                        worker_a_domain.as_str(),
                        shared_domain_d.as_str(),
                    ],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                // Let WORKER_A finish its seed while WORKER_B still has `/u2` & `/u3` pending.
                host.clock().sleep(Duration::from_millis(60)).await;
                crash_workers.notify_waiters();
                worker_a_down.notified().await;
                worker_b_down.notified().await;

                // Simulate retained settled `work_items` for `shared_domain` on WORKER_A
                // (from an earlier epoch before `shared_domain` moved A -> B), while
                // WORKER_B holds pending `/u2`, `/u3`, `partition_domain_state`, and `refetch_stops`.
                let worker_a_db = per_major_runs(&driver_root, WORKER_A)
                    .join(worker_a_run_d.as_str())
                    .join("run.sqlite");
                let conn_a = Connection::open(&worker_a_db)
                    .map_err(|e| format!("open worker-a run.sqlite: {e}"))?;
                conn_a
                    .execute(
                        "UPDATE work_items SET domain_key = ?1, url = ?2 WHERE url LIKE '%/a1'",
                        (shared_domain_d.as_str(), format!("https://{shared_domain_d}/u0")),
                    )
                    .map_err(|e| format!("update settled row on worker-a: {e}"))?;
                conn_a
                    .execute(
                        "INSERT OR IGNORE INTO visited (identity, crawl_request)
                         SELECT ?1, id FROM work_items WHERE domain_key = ?2 LIMIT 1",
                        (format!("GET https://{shared_domain_d}/u0"), shared_domain_d.as_str()),
                    )
                    .map_err(|e| format!("insert settled visited on worker-a: {e}"))?;
                drop(conn_a);

                attach_wall_state(&driver_root, WORKER_B, &worker_b_run_d, &shared_domain_d)?;
                let idx_b = Connection::open(per_major_run_index(&driver_root, WORKER_B))
                    .map_err(|e| format!("open worker-b run-index: {e}"))?;
                idx_b
                    .execute(
                        "INSERT OR REPLACE INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
                         VALUES (?1, ?2, 'challenge', NULL, '2026-11-28T00:00:00Z')",
                        (shared_domain_d.as_str(), worker_b_run_d.as_str()),
                    )
                    .map_err(|e| format!("plant refetch stop on worker-b: {e}"))?;
                drop(idx_b);

                trigger_adopt.notify_one();
                done_adopt.notified().await;
                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run_d.as_str(),
                    "finished",
                    Duration::from_secs(15),
                )
                .await?;
                stop_lead.notify_one();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("multi-departure same-epoch runs adopt simulation completes");

    let fetched = fetched_urls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(
        fetched
            .iter()
            .any(|entry| entry == &format!("{LEAD}:https://{shared_domain}/u2")),
        "LEAD must fetch worker-b's pending `/u2` after worker-a adopted settled rows at the same epoch; fetched={fetched:?}"
    );
    assert!(
        fetched
            .iter()
            .any(|entry| entry == &format!("{LEAD}:https://{shared_domain}/u3")),
        "LEAD must fetch worker-b's pending `/u3` after worker-a adopted settled rows at the same epoch; fetched={fetched:?}"
    );
    let lead_db = Connection::open(
        per_major_runs(&root, LEAD)
            .join(lead_run.as_str())
            .join("run.sqlite"),
    )
    .expect("open lead run.sqlite");
    assert_eq!(
        read_domain_state(&lead_db, &shared_domain, "wall_allowance").unwrap(),
        Some(json!({ "refetch_stopped": true })),
        "LEAD must receive worker-b's partition_domain_state for shared_domain"
    );
    assert!(
        RunIndex::read_refetch_stops_file(&per_major_run_index(&root, LEAD), &lead_run)
            .iter()
            .any(|stop| stop.domain == shared_domain && stop.cause == "challenge"),
        "LEAD must receive worker-b's refetch_stops for shared_domain"
    );
}

/// Regression for #4475 / #4502 (Disprove #2): when a live source persists
/// durable `__goodfetch_draining_out` before receiver activation and then fails
/// `commit_drained_domain` (or crashes before source deletion), (a)
/// `commit_drained_domain` failure is NOT swallowed into `handed_off`, and (b)
/// a subsequent `run.resume` on the source reloads `__goodfetch_draining_out`
/// and NEVER concurrently fetches the domain already activated on the receiver.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-member simulation testing commit_drained_domain failure + source pause/resume NoConcurrentFetch"
)]
fn live_source_resume_after_activate_before_cleanup_never_fetches_drained_domain() {
    let crawl_id = "sim-4475-draining-resume-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let drain_resp: Arc<Mutex<Option<DrainDomainsResponse>>> = Arc::new(Mutex::new(None));
    let fetches_after_drain: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let drain_completed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fetches_cb = Arc::clone(&fetches_after_drain);
    let drain_flag = Arc::clone(&drain_completed);

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if drain_flag.load(std::sync::atomic::Ordering::Acquire) {
                fetches_cb
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(format!("{member}:{url}"));
            }
            HandlePlan {
                delay: if member == WORKER_A {
                    Duration::from_millis(250)
                } else {
                    Duration::from_millis(200)
                },
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    );
    let trigger_drain = Arc::new(Notify::new());
    let done_drain = Arc::new(Notify::new());
    let stop_all = Arc::new(Notify::new());

    {
        let dir = root.join(LEAD);
        let peer_cluster = cluster.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let stop_all = Arc::clone(&stop_all);
        let drain_resp = Arc::clone(&drain_resp);
        let peer_domain = fixture.peer_domain.clone();
        let peer_run = fixture.peer_run.clone();
        let lead_run = fixture.lead_run.clone();
        let seed = env.seed().wrapping_add(171);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let stop_all = Arc::clone(&stop_all);
            let drain_resp = Arc::clone(&drain_resp);
            let peer_domain = peer_domain.clone();
            let peer_run = peer_run.clone();
            let lead_run = lead_run.clone();
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_drain.notified().await;
                let req = DrainDomainsRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    source_run_id: peer_run.clone(),
                    source_partition: 1,
                    map_epoch: 2,
                    moves: vec![DomainMove {
                        domain_key: peer_domain,
                        from_partition: 1,
                        from_member: WORKER_A.to_owned(),
                        from_run_id: peer_run,
                        to_partition: 0,
                        to_member: LEAD.to_owned(),
                        to_run_id: lead_run,
                        to_peer_address: format!("{LEAD}:{PEER_PORT}"),
                        map_epoch: 2,
                    }],
                    reconcile_withdrawn_target: false,
                };
                let raw = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    WORKER_A.to_owned(),
                    format!("{WORKER_A}:{PEER_PORT}"),
                    PEER_DRAIN_DOMAINS.to_owned(),
                    serde_json::to_value(req).unwrap(),
                )
                .await
                .map_err(|e| format!("PEER_DRAIN_DOMAINS failed: {e}"))?;
                let resp: DrainDomainsResponse = serde_json::from_value(raw)
                    .map_err(|e| format!("decode DrainDomainsResponse: {e}"))?;
                *drain_resp.lock().unwrap_or_else(PoisonError::into_inner) = Some(resp);
                done_drain.notify_one();
                stop_all.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }
    {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let stop_all = Arc::clone(&stop_all);
        let seed = env.seed().wrapping_add(172);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let stop_all = Arc::clone(&stop_all);
            async move {
                let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_all.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    {
        let driver_root = root.clone();
        let driver_cluster = cluster.clone();
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let stop_all = Arc::clone(&stop_all);
        let drain_completed = Arc::clone(&drain_completed);
        sim.client("driver", move |host: Host| {
            let driver_root = driver_root.clone();
            let driver_cluster = driver_cluster.clone();
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let stop_all = Arc::clone(&stop_all);
            let drain_completed = Arc::clone(&drain_completed);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let seeds = vec![
                    json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/2"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/3"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/4"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/1"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/2"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/3"), "label": "page" }),
                ];
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &seeds,
                    &[lead_domain.as_str(), peer_domain.as_str()],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                host.clock().sleep(Duration::from_millis(40)).await;

                // Fail `commit_drained_domain` (`DELETE FROM work_items`) on WORKER_A
                // so `PEER_ACTIVATE_DOMAIN` succeeds on LEAD while WORKER_A still
                // retains its pending `work_items` rows in SQLite.
                let worker_a_db = per_major_runs(&driver_root, WORKER_A)
                    .join(peer_run.as_str())
                    .join("run.sqlite");
                let conn = Connection::open(&worker_a_db)
                    .map_err(|e| format!("open worker-a run.sqlite: {e}"))?;
                conn.busy_timeout(Duration::from_secs(5))
                    .map_err(|e| format!("busy_timeout: {e}"))?;
                conn.execute_batch(
                    "CREATE TRIGGER fail_source_cleanup_delete
                     BEFORE DELETE ON work_items
                     BEGIN
                         SELECT RAISE(ABORT, 'injected commit_drained_domain failure');
                     END;",
                )
                .map_err(|e| format!("create trigger: {e}"))?;
                drop(conn);

                trigger_drain.notify_one();
                done_drain.notified().await;
                drain_completed.store(true, std::sync::atomic::Ordering::Release);

                // Drop the trigger, pause WORKER_A, and resume it via `run.resume`:
                // WORKER_A MUST keep `peer_domain` fenced via durable
                // `__goodfetch_draining_out` and NEVER fetch `/2` or `/3` while LEAD owns it.
                let conn = Connection::open(&worker_a_db)
                    .map_err(|e| format!("reopen worker-a run.sqlite: {e}"))?;
                conn.execute_batch("DROP TRIGGER fail_source_cleanup_delete;")
                    .map_err(|e| format!("drop trigger: {e}"))?;
                drop(conn);

                let _ = unary_member_rpc(
                    host.owner(),
                    WORKER_A,
                    "run.pause",
                    json!({ "run_id": peer_run }),
                )
                .await
                .map_err(|e| format!("run.pause worker-a failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "stopped",
                    Duration::from_secs(3),
                )
                .await?;
                let _ = resume_and_serve_member_crawl_rpc(
                    host.owner(),
                    WORKER_A,
                    json!({
                        "run_id": peer_run,
                        "settings": {
                            "fetch": { "tier": "http" },
                            "frontier": { "learning": false },
                            "run_state": { "durability": "full" },
                            "crawl": {
                                "keep_alive": false,
                                "scope": { "strategy": "all" },
                                "handler": { "concurrency": 1 }
                            },
                            "network": { "resolve": memory_resolve([lead_domain.as_str(), peer_domain.as_str()]) },
                            "politeness": {
                                "sharing": "run",
                                "domain": { "concurrency": 1, "delay": 0 }
                            }
                        }
                    }),
                    peer_run.as_str(),
                    driver_cluster,
                )
                .await
                .map_err(|e| format!("run.resume + crawl.serve worker-a failed: {e}"))?;

                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(5),
                )
                .await?;
                host.clock().sleep(Duration::from_millis(600)).await;
                stop_all.notify_waiters();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("draining_out crash/resume simulation completes");

    let resp = drain_resp
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("DrainDomainsResponse recorded");
    assert!(
        resp.handed_off.is_empty(),
        "failed commit_drained_domain must NOT be swallowed into handed_off: {resp:?}"
    );
    let post_fetches = fetches_after_drain
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let worker_a_post_fetches: Vec<_> = post_fetches
        .iter()
        .filter(|entry| entry.starts_with(&format!("{WORKER_A}:https://{}/", fixture.peer_domain)))
        .collect();
    assert!(
        worker_a_post_fetches.is_empty(),
        "resumed source must NEVER fetch a domain already activated on receiver: {worker_a_post_fetches:?}"
    );
}

/// Regression for #4475 (Disprove #3): when a surviving live source attempts a
/// live handoff (`PEER_DRAIN_DOMAINS`) and the receiver returns `acked: false`
/// (or fails), the source rolls back `draining_out`, unblocks its delivery loop,
/// fetches the domain's remaining work items, and finishes cleanly instead of
/// deadlocking in `Lifecycle::Running` (`any_pending() == true`) forever.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-member simulation proving surviving live source rolls back draining_out and finishes after unacked handoff"
)]
fn surviving_live_source_completes_after_unacked_handoff() {
    let crawl_id = "sim-4475-surviving-rollback-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let fetched_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let fetched_cb = Arc::clone(&fetched_urls);

    let mut sim = Simulation::new(env.seed(), start);
    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            fetched_cb
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(format!("{member}:{url}"));
            HandlePlan {
                delay: if member == LEAD {
                    Duration::from_millis(200)
                } else {
                    Duration::from_millis(5)
                },
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    );
    let trigger_drain = Arc::new(Notify::new());
    let done_drain = Arc::new(Notify::new());
    let stop_all = Arc::new(Notify::new());

    {
        let dir = root.join(LEAD);
        let peer_cluster = cluster.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let stop_all = Arc::clone(&stop_all);
        let lead_domain = fixture.lead_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let seed = env.seed().wrapping_add(181);
        sim.host(LEAD, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let stop_all = Arc::clone(&stop_all);
            let lead_domain = lead_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            async move {
                let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                trigger_drain.notified().await;
                // Drain `lead_domain` from surviving live LEAD -> already-finished WORKER_A
                // (returns `acked: false`).
                let req = DrainDomainsRequest {
                    crawl_id: RunId::parse(crawl_id).unwrap(),
                    source_run_id: lead_run.clone(),
                    source_partition: 0,
                    map_epoch: 2,
                    moves: vec![DomainMove {
                        domain_key: lead_domain,
                        from_partition: 0,
                        from_member: LEAD.to_owned(),
                        from_run_id: lead_run,
                        to_partition: 1,
                        to_member: WORKER_A.to_owned(),
                        to_run_id: peer_run,
                        to_peer_address: format!("{WORKER_A}:{PEER_PORT}"),
                        map_epoch: 2,
                    }],
                    reconcile_withdrawn_target: false,
                };
                let raw = GroupPeer::call_member_extension(
                    running.peer.as_ref(),
                    LEAD.to_owned(),
                    format!("{LEAD}:{PEER_PORT}"),
                    PEER_DRAIN_DOMAINS.to_owned(),
                    serde_json::to_value(req).unwrap(),
                )
                .await
                .map_err(|e| format!("PEER_DRAIN_DOMAINS failed: {e}"))?;
                let resp: DrainDomainsResponse = serde_json::from_value(raw)
                    .map_err(|e| format!("decode DrainDomainsResponse: {e}"))?;
                assert!(
                    resp.handed_off.is_empty(),
                    "unacked move must not be in handed_off"
                );
                done_drain.notify_one();
                stop_all.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }
    {
        let dir = root.join(WORKER_A);
        let peer_cluster = cluster.clone();
        let stop_all = Arc::clone(&stop_all);
        let seed = env.seed().wrapping_add(182);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let peer_cluster = peer_cluster.clone();
            let stop_all = Arc::clone(&stop_all);
            async move {
                let running = start_member_host(WORKER_A, seed, dir, &host, peer_cluster)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_all.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    {
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let trigger_drain = Arc::clone(&trigger_drain);
        let done_drain = Arc::clone(&done_drain);
        let stop_all = Arc::clone(&stop_all);
        sim.client("driver", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let trigger_drain = Arc::clone(&trigger_drain);
            let done_drain = Arc::clone(&done_drain);
            let stop_all = Arc::clone(&stop_all);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let seeds = vec![
                    json!({ "url": format!("https://{peer_domain}/only"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/1"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/2"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/3"), "label": "page" }),
                ];
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &seeds,
                    &[lead_domain.as_str(), peer_domain.as_str()],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                // Wait for WORKER_A to finish so it returns `acked: false`.
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "finished",
                    Duration::from_secs(2),
                )
                .await?;
                trigger_drain.notify_one();
                done_drain.notified().await;
                // Surviving LEAD must NOT deadlock in `Lifecycle::Running` forever.
                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(5),
                )
                .await?;
                stop_all.notify_waiters();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("surviving live source rollback simulation completes");
    let fetched = fetched_urls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    for page in 1..=3_u32 {
        assert!(
            fetched
                .iter()
                .any(|entry| entry == &format!("{LEAD}:https://{}/{page}", fixture.lead_domain)),
            "surviving source must fetch rolled-back page {page}; fetched={fetched:?}"
        );
    }
}

/// Regression for #4504 (Disprove #6b): after a Worker Daemon restarts cleanly
/// with ZERO local RPCs yet dispatched to it, `dataset.page` / `run.records` on
/// Lead MUST still return all committed Dataset records from the restarted
/// Worker's Partition (never silently dropping them as `records: []`).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "two-boot simulation exercising real Worker Daemon restart + Lead dataset.page before any local Worker RPC"
)]
fn restarted_worker_returns_committed_records_before_first_local_rpc() {
    let crawl_id = "sim-4504-worker-restart-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);

    // Boot 1: run the 2-member Partitioned crawl to `finished` and shut down
    // both Daemons cleanly so all committed Dataset records + `partitioned-crawls.sqlite`
    // + `run-index.sqlite` live purely on disk.
    {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| {
                let url = req_params["crawl_request"]["url"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                HandlePlan {
                    delay: Duration::from_millis(5),
                    enqueue: Vec::new(),
                    record: json!({ "url": url, "member": member }),
                }
            }),
        );
        let stop_all = Arc::new(Notify::new());
        for (member, seed_offset) in [(LEAD, 191_u64), (WORKER_A, 192_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_all = Arc::clone(&stop_all);
            let seed = env.seed().wrapping_add(seed_offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_all = Arc::clone(&stop_all);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_all.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        let lead_domain = fixture.lead_domain.clone();
        let peer_domain = fixture.peer_domain.clone();
        let lead_run = fixture.lead_run.clone();
        let peer_run = fixture.peer_run.clone();
        let stop_driver = Arc::clone(&stop_all);
        sim.client("driver-boot1", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let peer_domain = peer_domain.clone();
            let lead_run = lead_run.clone();
            let peer_run = peer_run.clone();
            let stop_driver = Arc::clone(&stop_driver);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let seeds = vec![
                    json!({ "url": format!("https://{lead_domain}/l1"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/l2"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/w1"), "label": "page" }),
                    json!({ "url": format!("https://{peer_domain}/w2"), "label": "page" }),
                ];
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &seeds,
                    &[lead_domain.as_str(), peer_domain.as_str()],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                wait_for_run_lifecycle(
                    &host,
                    LEAD,
                    lead_run.as_str(),
                    "finished",
                    Duration::from_secs(3),
                )
                .await?;
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    peer_run.as_str(),
                    "finished",
                    Duration::from_secs(3),
                )
                .await?;
                stop_driver.notify_waiters();
                Ok(())
            }
        });
        sim.run().expect("boot 1 crawl finishes cleanly");
    }

    // Boot 2: fresh Daemons on the EXACT SAME `root` directories (fresh `State`
    // with `HostHandles = None`). Send ZERO local RPCs to WORKER_A before
    // querying `dataset.page` on LEAD!
    let returned_urls: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    {
        let mut sim = Simulation::new(env.seed().wrapping_add(1), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|_, _| HandlePlan::default()),
        );
        let stop_all = Arc::new(Notify::new());
        for (member, seed_offset) in [(LEAD, 193_u64), (WORKER_A, 194_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_all = Arc::clone(&stop_all);
            let seed = env.seed().wrapping_add(seed_offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_all = Arc::clone(&stop_all);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_all.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        let returned_urls_c = Arc::clone(&returned_urls);
        let stop_driver = Arc::clone(&stop_all);
        sim.client("driver-boot2", move |host: Host| {
            let returned_urls_c = Arc::clone(&returned_urls_c);
            let stop_driver = Arc::clone(&stop_driver);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let page = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "dataset.page",
                    json!({ "run_id": crawl_id, "dataset": "pages", "limit": 100 }),
                )
                .await
                .map_err(|e| format!("dataset.page failed after worker restart: {e}"))?;
                let urls: Vec<String> = page["records"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|rec| rec["value"]["url"].as_str().map(str::to_owned))
                    .collect();
                *returned_urls_c
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = urls;
                stop_driver.notify_waiters();
                Ok(())
            }
        });
        sim.run()
            .expect("boot 2 restarted worker dataset.page simulation completes");
    }

    let urls = returned_urls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(
        urls.len(),
        4,
        "Lead dataset.page must return all 4 committed records after Worker restart (never silently dropping Worker records): {urls:?}"
    );
    assert!(
        urls.iter()
            .any(|u| u == &format!("https://{}/w1", fixture.peer_domain)),
        "restarted Worker record /w1 missing: {urls:?}"
    );
    assert!(
        urls.iter()
            .any(|u| u == &format!("https://{}/w2", fixture.peer_domain)),
        "restarted Worker record /w2 missing: {urls:?}"
    );
}

/// Regression for #4505 (Disprove #7a): when `on_removal_drain` receives
/// `ack_handoff` from the receiver (`handoffState[d] = "acked"`) and then
/// `activate_domain` fails before `admit_domain`, a subsequent `runs adopt`
/// must NOT emit `adopt_handoff` from `"acked"` (which violates
/// `PartitionHandoff.tla`), and must instead go straight to `activate_domain`
/// (`admit_domain`) so the full trace validates against `TracePartitionHandoff.tla`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-member simulation exercising acked-but-unactivated removal drain followed by runs adopt and full TLA+ trace check"
)]
fn acked_unactivated_removal_drain_followed_by_runs_adopt_matches_tla_trace() {
    let crawl_id = "sim-4505-acked-unactivated-adopt-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let adopt_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: if member == LEAD {
                    Duration::from_millis(300)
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
        let trigger_leave = Arc::new(Notify::new());
        let done_leave = Arc::new(Notify::new());
        let trigger_adopt = Arc::new(Notify::new());
        let done_adopt = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());

        // Lead host: stays live during `on_removal_drain` (with DELETE trigger
        // failing `PEER_ACTIVATE_DOMAIN` after `PEER_HANDOFF_DOMAIN` acks),
        // then runs `PartitionAdoptHook::try_adopt_folder` once the fault clears.
        {
            let dir = root.join(LEAD);
            let kept_folder = per_major_runs(&root, WORKER_A).join(fixture.peer_run.as_str());
            let peer_cluster = cluster.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop = Arc::clone(&stop);
            let result_slot = Arc::clone(&adopt_outcome);
            let seed = env.seed().wrapping_add(161);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let kept_folder = kept_folder.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_adopt = Arc::clone(&trigger_adopt);
                let done_adopt = Arc::clone(&done_adopt);
                let stop = Arc::clone(&stop);
                let result_slot = Arc::clone(&result_slot);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger_adopt.notified().await;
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
                    *result_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                    done_adopt.notify_one();
                    stop.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        // Worker A host: runs `on_removal_drain` (`ack_handoff` succeeds on
        // Lead, `activate_domain` fails on the injected trigger), then shuts
        // down cleanly leaving its kept volume for `runs adopt`.
        {
            let dir = root.join(WORKER_A);
            let peer_cluster = cluster.clone();
            let trigger_leave = Arc::clone(&trigger_leave);
            let done_leave = Arc::clone(&done_leave);
            let seed = env.seed().wrapping_add(162);
            sim.host(WORKER_A, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_leave = Arc::clone(&trigger_leave);
                let done_leave = Arc::clone(&done_leave);
                async move {
                    let running =
                        start_member_host(WORKER_A, seed, dir, &host, peer_cluster.clone())
                            .await
                            .map_err(|e| format!("{e}"))?;
                    trigger_leave.notified().await;
                    let ctx = running.membership_context(&host);
                    let deadline = host.clock().now() + Duration::from_secs(2);
                    for hook in running.hooks.iter() {
                        let _ = hook
                            .on_removal_drain(WORKER_A.to_owned(), deadline, ctx.clone())
                            .await;
                    }
                    peer_cluster.remove_member(WORKER_A);
                    running.shutdown().await;
                    done_leave.notify_one();
                    Ok(())
                }
            });
        }

        // Driver client.
        {
            let driver_root = root.clone();
            let lead_domain = fixture.lead_domain.clone();
            let peer_domain = fixture.peer_domain.clone();
            let lead_run = fixture.lead_run.clone();
            let peer_run = fixture.peer_run.clone();
            let trigger_leave = Arc::clone(&trigger_leave);
            let done_leave = Arc::clone(&done_leave);
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let driver_root = driver_root.clone();
                let lead_domain = lead_domain.clone();
                let peer_domain = peer_domain.clone();
                let lead_run = lead_run.clone();
                let peer_run = peer_run.clone();
                let trigger_leave = Arc::clone(&trigger_leave);
                let done_leave = Arc::clone(&done_leave);
                let trigger_adopt = Arc::clone(&trigger_adopt);
                let done_adopt = Arc::clone(&done_adopt);
                let stop = Arc::clone(&stop);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = vec![json!({
                        "url": format!("https://{peer_domain}/only-page"),
                        "label": "page"
                    })];
                    for page in 1..=6_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        crawl_id,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), peer_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    wait_for_run_lifecycle(
                        &host,
                        WORKER_A,
                        peer_run.as_str(),
                        "finished",
                        Duration::from_secs(2),
                    )
                    .await?;
                    attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;

                    // Fail `PEER_ACTIVATE_DOMAIN`'s DELETE of `__goodfetch_held_incoming`
                    // on Lead so `ack_handoff` succeeds while `activate_domain` fails.
                    let lead_run_file = per_major_runs(&driver_root, LEAD)
                        .join(lead_run.as_str())
                        .join("run.sqlite");
                    {
                        let conn = Connection::open(&lead_run_file)
                            .map_err(|e| format!("open lead run.sqlite: {e}"))?;
                        conn.busy_timeout(Duration::from_secs(5))
                            .map_err(|e| format!("busy_timeout: {e}"))?;
                        conn.execute_batch(
                            "CREATE TRIGGER fail_activate_delete
                             BEFORE DELETE ON partition_domain_state
                             BEGIN
                                 SELECT RAISE(ABORT, 'injected activate unfence failure');
                             END;",
                        )
                        .map_err(|e| format!("create fail_activate_delete trigger: {e}"))?;
                    }

                    trigger_leave.notify_one();
                    done_leave.notified().await;

                    // Clear the fault before `runs adopt` runs.
                    {
                        let conn = Connection::open(&lead_run_file)
                            .map_err(|e| format!("open lead run.sqlite: {e}"))?;
                        conn.busy_timeout(Duration::from_secs(5))
                            .map_err(|e| format!("busy_timeout: {e}"))?;
                        conn.execute_batch("DROP TRIGGER fail_activate_delete;")
                            .map_err(|e| format!("drop fail_activate_delete trigger: {e}"))?;
                    }

                    trigger_adopt.notify_one();
                    done_adopt.notified().await;
                    wait_for_run_lifecycle(
                        &host,
                        LEAD,
                        lead_run.as_str(),
                        "finished",
                        Duration::from_secs(3),
                    )
                    .await?;
                    stop.notify_waiters();
                    Ok(())
                }
            });
        }

        sim.run()
    });
    outcome.expect("#4505 acked-unactivated removal drain + runs adopt simulation succeeds");

    let trace = String::from_utf8(captured.written()).unwrap();
    let adopt_res = adopt_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("runs adopt outcome");
    assert!(
        matches!(adopt_res, AdoptHookOutcome::Handled { ref adopted, ref skipped } if !adopted.is_empty() && skipped.is_empty()),
        "runs adopt must complete activation of acked-but-unactivated domain: {adopt_res:?}"
    );
    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.peer_domain, 2),
        vec![
            "fence_domain",
            "drain_inflight",
            "send_handoff",
            "ack_handoff",
            "admit_domain",
        ],
        "acked-but-unactivated domain must recover via admit_domain directly from acked (never emitting adopt_handoff from acked): {trace}"
    );
    assert!(
        read_lead_departed_runs(&root, crawl_id).contains(&fixture.peer_run),
        "runs adopt must archive departing Partition once activation completes"
    );

    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!(
                "{SCENARIO}-acked-unactivated-adopt-seed-{}.ndjson",
                env.seed()
            ),
            &trace,
        );
    }
}

/// Regression for #4505 (Disprove #7b): if a departing member sends
/// `partition.remove_member_map` (`from_removal_drain: true`) and then crashes
/// BEFORE running `fence_live_domains` / `trace_fence_domain`, Lead must NOT
/// have prematurely recorded `fenced_removals`. A subsequent `runs adopt` must
/// emit `fence_domain` -> `adopt_handoff` -> `admit_domain` so the full trace
/// validates against `TracePartitionHandoff.tla`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "2-member simulation exercising crash after remove_member_map before fence_domain followed by runs adopt and TLA+ trace check"
)]
fn crash_after_removal_map_before_fence_followed_by_runs_adopt_matches_tla_trace() {
    let crawl_id = "sim-4505-crash-before-fence-adopt-1";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_two_member_domains(crawl_id);
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let adopt_outcome: Arc<Mutex<Option<AdoptHookOutcome>>> = Arc::new(Mutex::new(None));

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: if member == LEAD {
                    Duration::from_millis(300)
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
        let trigger_crash = Arc::new(Notify::new());
        let done_crash = Arc::new(Notify::new());
        let trigger_adopt = Arc::new(Notify::new());
        let done_adopt = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());

        // Lead host: receives `partition.remove_member_map`, then runs
        // `PartitionAdoptHook::try_adopt_folder` on Worker A's kept volume.
        {
            let dir = root.join(LEAD);
            let kept_folder = per_major_runs(&root, WORKER_A).join(fixture.peer_run.as_str());
            let peer_cluster = cluster.clone();
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop = Arc::clone(&stop);
            let result_slot = Arc::clone(&adopt_outcome);
            let seed = env.seed().wrapping_add(171);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let kept_folder = kept_folder.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_adopt = Arc::clone(&trigger_adopt);
                let done_adopt = Arc::clone(&done_adopt);
                let stop = Arc::clone(&stop);
                let result_slot = Arc::clone(&result_slot);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger_adopt.notified().await;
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
                    *result_slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(res);
                    done_adopt.notify_one();
                    stop.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        // Worker A host: sends `partition.remove_member_map` (`from_removal_drain: true`)
        // as `request_removal_map` does, then shuts down immediately BEFORE
        // calling `fence_live_domains` or `trace_fence_domain`.
        {
            let dir = root.join(WORKER_A);
            let peer_cluster = cluster.clone();
            let trigger_crash = Arc::clone(&trigger_crash);
            let done_crash = Arc::clone(&done_crash);
            let peer_domain = fixture.peer_domain.clone();
            let seed = env.seed().wrapping_add(172);
            sim.host(WORKER_A, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_crash = Arc::clone(&trigger_crash);
                let done_crash = Arc::clone(&done_crash);
                let peer_domain = peer_domain.clone();
                async move {
                    let running =
                        start_member_host(WORKER_A, seed, dir, &host, peer_cluster.clone())
                            .await
                            .map_err(|e| format!("{e}"))?;
                    trigger_crash.notified().await;
                    let _ = GroupPeer::call_lead_extension(
                        running.peer.as_ref(),
                        PEER_REMOVE_MEMBER_MAP.to_owned(),
                        json!({
                            "crawl_id": crawl_id,
                            "member": WORKER_A,
                            "hold_by_member": { (LEAD): [peer_domain] },
                            "moving_domains": [peer_domain],
                            "from_removal_drain": true,
                        }),
                    )
                    .await
                    .map_err(|e| format!("remove_member_map failed: {e}"))?;
                    // Crash before fencing or emitting `trace_fence_domain`.
                    peer_cluster.remove_member(WORKER_A);
                    running.shutdown().await;
                    done_crash.notify_one();
                    Ok(())
                }
            });
        }

        // Driver client.
        {
            let driver_root = root.clone();
            let lead_domain = fixture.lead_domain.clone();
            let peer_domain = fixture.peer_domain.clone();
            let lead_run = fixture.lead_run.clone();
            let peer_run = fixture.peer_run.clone();
            let trigger_crash = Arc::clone(&trigger_crash);
            let done_crash = Arc::clone(&done_crash);
            let trigger_adopt = Arc::clone(&trigger_adopt);
            let done_adopt = Arc::clone(&done_adopt);
            let stop = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let driver_root = driver_root.clone();
                let lead_domain = lead_domain.clone();
                let peer_domain = peer_domain.clone();
                let lead_run = lead_run.clone();
                let peer_run = peer_run.clone();
                let trigger_crash = Arc::clone(&trigger_crash);
                let done_crash = Arc::clone(&done_crash);
                let trigger_adopt = Arc::clone(&trigger_adopt);
                let done_adopt = Arc::clone(&done_adopt);
                let stop = Arc::clone(&stop);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = vec![json!({
                        "url": format!("https://{peer_domain}/only-page"),
                        "label": "page"
                    })];
                    for page in 1..=6_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        crawl_id,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), peer_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    wait_for_run_lifecycle(
                        &host,
                        WORKER_A,
                        peer_run.as_str(),
                        "finished",
                        Duration::from_secs(2),
                    )
                    .await?;
                    attach_wall_state(&driver_root, WORKER_A, &peer_run, &peer_domain)?;

                    trigger_crash.notify_one();
                    done_crash.notified().await;
                    trigger_adopt.notify_one();
                    done_adopt.notified().await;
                    wait_for_run_lifecycle(
                        &host,
                        LEAD,
                        lead_run.as_str(),
                        "finished",
                        Duration::from_secs(3),
                    )
                    .await?;
                    stop.notify_waiters();
                    Ok(())
                }
            });
        }

        sim.run()
    });
    outcome.expect("#4505 crash-before-fence + runs adopt simulation succeeds");

    let trace = String::from_utf8(captured.written()).unwrap();
    let adopt_res = adopt_outcome
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("runs adopt outcome");
    assert!(
        matches!(adopt_res, AdoptHookOutcome::Handled { ref adopted, ref skipped } if !adopted.is_empty() && skipped.is_empty()),
        "runs adopt must adopt unfenced departing Partition cleanly: {adopt_res:?}"
    );
    assert_eq!(
        domain_transitions_at_epoch(&trace, &fixture.peer_domain, 2),
        vec!["fence_domain", "adopt_handoff", "admit_domain"],
        "crash after remove_member_map before fence_domain must NOT cause runs adopt to skip fence_domain: {trace}"
    );
    assert!(
        read_lead_departed_runs(&root, crawl_id).contains(&fixture.peer_run),
        "runs adopt must archive departing Partition cleanly"
    );

    if let Some(folder) = model_traces() {
        keep(
            &folder.join(MODEL),
            &format!(
                "{SCENARIO}-crash-before-fence-adopt-seed-{}.ndjson",
                env.seed()
            ),
            &trace,
        );
    }
}

struct AddedReconcileOutcome {
    trace: String,
    concurrent_fetch_violations: u64,
    duplicate_fetches: u64,
    fetched_urls: BTreeMap<String, u64>,
    moving_domain: String,
}

#[expect(
    clippy::too_many_lines,
    reason = "shared turmoil simulation driver for #4512 on_member_added drain/activate fault recovery"
)]
fn run_member_added_reconcile_simulation(
    crawl_id: &str,
    fault_hook: PeerExtensionFaultHook,
) -> Result<AddedReconcileOutcome, String> {
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_added_member_domains(crawl_id);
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
        Arc::new(|member, req_params| HandlePlan {
            delay: Duration::from_millis(80),
            enqueue: Vec::new(),
            record: json!({
                "url": req_params["crawl_request"]["url"],
                "member": member
            }),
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
    )
    .with_peer_extension_fault(fault_hook);

    let trigger_add = Arc::new(Notify::new());
    let done_add = Arc::new(Notify::new());
    let stop = Arc::new(Notify::new());

    let outcome = tracing::subscriber::with_default(subscriber, || {
        let mut sim = Simulation::new(env.seed(), start);

        {
            let dir = root.join(LEAD);
            let peer_cluster = cluster.clone();
            let trigger = Arc::clone(&trigger_add);
            let finished = Arc::clone(&done_add);
            let stop_lead = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(71);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger = Arc::clone(&trigger);
                let finished = Arc::clone(&finished);
                let stop_lead = Arc::clone(&stop_lead);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger.notified().await;
                    peer_cluster.add_member(WORKER_B);
                    let ctx = running.membership_context(&host);
                    for hook in running.hooks.iter() {
                        hook.on_member_added(
                            WORKER_B.to_owned(),
                            format!("{WORKER_B}:{PEER_PORT}"),
                            ctx.clone(),
                        )
                        .await;
                    }
                    finished.notify_one();
                    stop_lead.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        for (member, offset) in [(WORKER_A, 72_u64), (WORKER_B, 73_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_member = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_member = Arc::clone(&stop_member);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_member.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }

        {
            let crawl_id_owned = crawl_id.to_owned();
            let lead_domain = fixture.lead_domain.clone();
            let moving_domain = fixture.moving_domain.clone();
            let worker_b_run = format!("{crawl_id}-p2");
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let stop_driver = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let crawl_id_owned = crawl_id_owned.clone();
                let lead_domain = lead_domain.clone();
                let moving_domain = moving_domain.clone();
                let worker_b_run = worker_b_run.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let stop_driver = Arc::clone(&stop_driver);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = Vec::new();
                    for page in 1..=4_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                        seeds.push(json!({
                            "url": format!("https://{moving_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        &crawl_id_owned,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), moving_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    host.clock().sleep(Duration::from_millis(20)).await;
                    trigger_add.notify_one();
                    done_add.notified().await;

                    let finish_res = async {
                        wait_for_run_lifecycle(
                            &host,
                            WORKER_B,
                            &worker_b_run,
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await?;
                        wait_for_run_lifecycle(
                            &host,
                            LEAD,
                            &crawl_id_owned,
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await
                    }
                    .await;
                    stop_driver.notify_waiters();
                    finish_res?;
                    Ok(())
                }
            });
        }

        sim.run()
    });
    outcome.map_err(|e| format!("{e}"))?;

    let (concurrent_fetch_violations, duplicate_fetches, fetched_urls) = {
        let guard = tracker.lock().unwrap_or_else(PoisonError::into_inner);
        let dups = guard
            .fetched_urls
            .values()
            .filter(|&&count| count > 1)
            .count() as u64;
        (
            guard.concurrent_fetch_violations,
            dups,
            guard.fetched_urls.clone(),
        )
    };
    Ok(AddedReconcileOutcome {
        trace: String::from_utf8(captured.written()).unwrap(),
        concurrent_fetch_violations,
        duplicate_fetches,
        fetched_urls,
        moving_domain: fixture.moving_domain,
    })
}

/// Regression for #4512: a transient `PEER_DRAIN_DOMAINS` RPC failure OR a lost
/// `PEER_DRAIN_DOMAINS` reply after the source already drained and activated
/// must be reconciled so the added Partition un-fences `held_incoming`, admits
/// every held URL exactly once, and reaches `Lifecycle::Finished`.
#[test]
fn member_added_transient_drain_failure_and_lost_reply_reconcile_to_finish() {
    // 1. Pre-exec failure on the first 2 `PEER_DRAIN_DOMAINS` calls.
    {
        let drain_attempts = Arc::new(Mutex::new(0_u32));
        let attempts_hook = Arc::clone(&drain_attempts);
        let run = run_member_added_reconcile_simulation(
            "sim-4512-drain-pre",
            Arc::new(move |_, target, method| {
                if target == WORKER_A && method == PEER_DRAIN_DOMAINS {
                    let mut count = attempts_hook.lock().unwrap_or_else(PoisonError::into_inner);
                    *count += 1;
                    if *count <= 2 {
                        return Some(PeerExtensionFault::FailBeforeExec);
                    }
                }
                None
            }),
        )
        .expect("transient pre-exec drain failure must reconcile and reach Lifecycle::Finished");

        assert!(
            *drain_attempts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                >= 3,
            "reconciler must retry PEER_DRAIN_DOMAINS after transient failures"
        );
        assert_eq!(run.concurrent_fetch_violations, 0);
        assert_eq!(run.duplicate_fetches, 0);
        for page in 1..=4_u32 {
            let url = format!("https://{}/page-{page}", run.moving_domain);
            assert_eq!(
                run.fetched_urls.get(&url).copied(),
                Some(1),
                "expected `{url}` fetched once; got {:?}",
                run.fetched_urls
            );
        }
        assert_eq!(
            domain_transitions_at_epoch(&run.trace, &run.moving_domain, 2),
            vec![
                "fence_domain",
                "drain_inflight",
                "send_handoff",
                "ack_handoff",
                "admit_domain",
            ],
            "reconciled drain must match PartitionHandoff.tla exact sequence: {}",
            run.trace
        );
    }

    // 2. Lost reply AFTER `PEER_DRAIN_DOMAINS` already succeeded on `WORKER_A`.
    {
        let drain_attempts = Arc::new(Mutex::new(0_u32));
        let attempts_hook = Arc::clone(&drain_attempts);
        let run = run_member_added_reconcile_simulation(
            "sim-4512-drain-lost-reply",
            Arc::new(move |_, target, method| {
                if target == WORKER_A && method == PEER_DRAIN_DOMAINS {
                    let mut count = attempts_hook.lock().unwrap_or_else(PoisonError::into_inner);
                    *count += 1;
                    if *count == 1 {
                        return Some(PeerExtensionFault::DropReplyAfterExec);
                    }
                }
                None
            }),
        )
        .expect("lost drain reply after remote success must reconcile idempotently and finish");

        assert_eq!(run.concurrent_fetch_violations, 0);
        assert_eq!(run.duplicate_fetches, 0);
        for page in 1..=4_u32 {
            let url = format!("https://{}/page-{page}", run.moving_domain);
            assert_eq!(run.fetched_urls.get(&url).copied(), Some(1));
        }
        assert_eq!(
            domain_transitions_at_epoch(&run.trace, &run.moving_domain, 2),
            vec![
                "fence_domain",
                "drain_inflight",
                "send_handoff",
                "ack_handoff",
                "admit_domain",
            ],
            "repeated PEER_DRAIN_DOMAINS after lost reply must NOT duplicate TLA transitions: {}",
            run.trace
        );
    }
}

/// Regression for #4512: a transient `PEER_ACTIVATE_DOMAIN` failure exceeding
/// `activate_acked_domain`'s inline retries (both pre-exec failure leaving
/// `worker-b` stuck in `held_incoming` AND lost reply after `worker-b` already
/// activated leaving `worker-a` stuck in `draining_out`) must reconcile cleanly
/// to `Lifecycle::Finished` with zero duplicate fetches or TLA transitions.
#[test]
fn member_added_transient_activate_failure_and_lost_reply_reconcile_to_finish() {
    // 1. Pre-exec failure across all 5 inline `activate_acked_domain` attempts,
    //    then succeeding on the reconciled retry.
    {
        let activate_attempts = Arc::new(Mutex::new(0_u32));
        let attempts_hook = Arc::clone(&activate_attempts);
        let run = run_member_added_reconcile_simulation(
            "sim-4512-act-pre",
            Arc::new(move |_, target, method| {
                if target == WORKER_B && method == PEER_ACTIVATE_DOMAIN {
                    let mut count = attempts_hook.lock().unwrap_or_else(PoisonError::into_inner);
                    *count += 1;
                    if *count <= 5 {
                        return Some(PeerExtensionFault::FailBeforeExec);
                    }
                }
                None
            }),
        )
        .expect("transient activate failure past inline retries must reconcile and finish");

        assert!(
            *activate_attempts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                >= 6,
            "reconciler must re-attempt PEER_ACTIVATE_DOMAIN after inline retries fail"
        );
        assert_eq!(run.concurrent_fetch_violations, 0);
        assert_eq!(run.duplicate_fetches, 0);
        for page in 1..=4_u32 {
            let url = format!("https://{}/page-{page}", run.moving_domain);
            assert_eq!(run.fetched_urls.get(&url).copied(), Some(1));
        }
        assert_eq!(
            domain_transitions_at_epoch(&run.trace, &run.moving_domain, 2),
            vec![
                "fence_domain",
                "drain_inflight",
                "send_handoff",
                "ack_handoff",
                "admit_domain",
            ],
            "reconciled activation must skip duplicate drain/handoff traces: {}",
            run.trace
        );
    }

    // 2. Lost reply AFTER `PEER_ACTIVATE_DOMAIN` already executed on `WORKER_B`
    //    (all 5 inline attempts drop reply -> `WORKER_B` finishes while
    //    `WORKER_A` stays stuck in `draining_out` until reconciled!).
    {
        let activate_attempts = Arc::new(Mutex::new(0_u32));
        let attempts_hook = Arc::clone(&activate_attempts);
        let run = run_member_added_reconcile_simulation(
            "sim-4512-act-lost-reply",
            Arc::new(move |_, target, method| {
                if target == WORKER_B && method == PEER_ACTIVATE_DOMAIN {
                    let mut count = attempts_hook
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *count += 1;
                    if *count <= 5 {
                        return Some(PeerExtensionFault::DropReplyAfterExec);
                    }
                }
                None
            }),
        )
        .expect("lost activate reply after remote activation must reconcile source draining_out and finish");

        let observed_attempts = *activate_attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            observed_attempts >= 6,
            "expected >= 6 activate attempts after 5 dropped replies, got {observed_attempts}; trace: {}",
            run.trace
        );
        assert_eq!(run.concurrent_fetch_violations, 0);
        assert_eq!(run.duplicate_fetches, 0);
        for page in 1..=4_u32 {
            let url = format!("https://{}/page-{page}", run.moving_domain);
            assert_eq!(run.fetched_urls.get(&url).copied(), Some(1));
        }
        assert_eq!(
            domain_transitions_at_epoch(&run.trace, &run.moving_domain, 2),
            vec![
                "fence_domain",
                "drain_inflight",
                "send_handoff",
                "ack_handoff",
                "admit_domain",
            ],
            "reconciled lost activate reply must NOT duplicate TLA transitions: {}",
            run.trace
        );
    }
}

/// Regression for #4512: withdrawing either the source peer or the added
/// destination peer while a member-addition handoff is stuck in `held_incoming`
/// reconciles the membership generation and `held_incoming` set so finish never
/// waits forever, and cancelling (`run.pause`) exits promptly while preserving
/// durably held pending items at recovery.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4512 turmoil coverage of source withdrawal, destination withdrawal, and cancel while held_incoming is stuck"
)]
fn member_added_peer_withdrawal_and_cancel_reconcile_without_stalling() {
    // 1. Source peer (`worker-a`) withdrawn AFTER `handoff_domain` acked on
    //    `worker-b` while `worker-a -> worker-b` `activate_domain` failed:
    //    `worker-b` un-fences on membership reconciliation, admits every held
    //    item once, and reaches `Lifecycle::Finished`.
    {
        let crawl_id = "sim-4512-withdraw-src";
        let env = TestEnv::new();
        let root = env.folder().to_path_buf();
        let start = env.start_time();
        let fixture = pick_added_member_domains(crawl_id);
        let tracker = Arc::new(Mutex::new(FetchTracker::default()));
        let t_start = Arc::clone(&tracker);
        let t_end = Arc::clone(&tracker);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: Duration::from_millis(60),
                enqueue: Vec::new(),
                record: json!({
                    "url": req_params["crawl_request"]["url"],
                    "member": member
                }),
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
        )
        .with_peer_extension_fault(Arc::new(|sender, target, method| {
            // Fail `worker-a -> worker-b` activation so `worker-b` holds the
            // acked snapshot in `held_incoming` until `worker-a` is withdrawn.
            if sender == WORKER_A && target == WORKER_B && method == PEER_ACTIVATE_DOMAIN {
                Some(PeerExtensionFault::FailBeforeExec)
            } else {
                None
            }
        }));

        let trigger_add = Arc::new(Notify::new());
        let done_add = Arc::new(Notify::new());
        let trigger_withdraw = Arc::new(Notify::new());
        let done_withdraw = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());

        let mut sim = Simulation::new(env.seed(), start);
        {
            let dir = root.join(LEAD);
            let peer_cluster = cluster.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let trigger_withdraw = Arc::clone(&trigger_withdraw);
            let done_withdraw = Arc::clone(&done_withdraw);
            let stop_lead = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(81);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let trigger_withdraw = Arc::clone(&trigger_withdraw);
                let done_withdraw = Arc::clone(&done_withdraw);
                let stop_lead = Arc::clone(&stop_lead);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger_add.notified().await;
                    peer_cluster.add_member(WORKER_B);
                    let ctx = running.membership_context(&host);
                    for hook in running.hooks.iter() {
                        hook.on_member_added(
                            WORKER_B.to_owned(),
                            format!("{WORKER_B}:{PEER_PORT}"),
                            ctx.clone(),
                        )
                        .await;
                    }
                    done_add.notify_one();

                    trigger_withdraw.notified().await;
                    peer_cluster.remove_member(WORKER_A);
                    for hook in running.hooks.iter() {
                        hook.on_member_removed(WORKER_A.to_owned(), ctx.clone())
                            .await;
                    }
                    done_withdraw.notify_one();

                    stop_lead.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        for (member, offset) in [(WORKER_A, 82_u64), (WORKER_B, 83_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_member = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_member = Arc::clone(&stop_member);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_member.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        {
            let lead_domain = fixture.lead_domain.clone();
            let moving_domain = fixture.moving_domain.clone();
            let worker_b_run = format!("{crawl_id}-p2");
            let stop_driver = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let lead_domain = lead_domain.clone();
                let moving_domain = moving_domain.clone();
                let worker_b_run = worker_b_run.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let trigger_withdraw = Arc::clone(&trigger_withdraw);
                let done_withdraw = Arc::clone(&done_withdraw);
                let stop_driver = Arc::clone(&stop_driver);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = Vec::new();
                    for page in 1..=3_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                        seeds.push(json!({
                            "url": format!("https://{moving_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        crawl_id,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), moving_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    host.clock().sleep(Duration::from_millis(20)).await;
                    trigger_add.notify_one();
                    done_add.notified().await;
                    trigger_withdraw.notify_one();
                    done_withdraw.notified().await;

                    let finish_res = async {
                        wait_for_run_lifecycle(
                            &host,
                            WORKER_B,
                            &worker_b_run,
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await?;
                        wait_for_run_lifecycle(
                            &host,
                            LEAD,
                            crawl_id,
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await
                    }
                    .await;
                    stop_driver.notify_waiters();
                    finish_res?;
                    Ok(())
                }
            });
        }

        sim.run()
            .expect("source withdrawal after acked handoff must reconcile and finish");
        let guard = tracker.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(guard.concurrent_fetch_violations, 0);
        for page in 1..=3_u32 {
            let url = format!("https://{}/page-{page}", fixture.moving_domain);
            assert_eq!(
                guard.fetched_urls.get(&url).copied(),
                Some(1),
                "expected `{url}` fetched once after source withdrawal; got {:?}",
                guard.fetched_urls
            );
        }
    }

    // 2. Added destination peer (`worker-b`) withdrawn after `drain_domains`
    //    failed: `worker-a` never transferred `moving_domain`, un-fences its
    //    `held_incoming` on membership reconciliation, fetches every item once,
    //    and reaches `Lifecycle::Finished`.
    {
        let crawl_id = "sim-4512-withdraw-dst";
        let env = TestEnv::new();
        let root = env.folder().to_path_buf();
        let start = env.start_time();
        let fixture = pick_added_member_domains(crawl_id);
        let tracker = Arc::new(Mutex::new(FetchTracker::default()));
        let t_start = Arc::clone(&tracker);
        let t_end = Arc::clone(&tracker);
        let block_drain = Arc::new(Mutex::new(true));
        let block_drain_hook = Arc::clone(&block_drain);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: Duration::from_millis(50),
                enqueue: Vec::new(),
                record: json!({
                    "url": req_params["crawl_request"]["url"],
                    "member": member
                }),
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
        )
        .with_peer_extension_fault(Arc::new(move |_, target, method| {
            if target == WORKER_A
                && method == PEER_DRAIN_DOMAINS
                && *block_drain_hook
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
            {
                Some(PeerExtensionFault::FailBeforeExec)
            } else {
                None
            }
        }));

        let trigger_add = Arc::new(Notify::new());
        let done_add = Arc::new(Notify::new());
        let trigger_withdraw = Arc::new(Notify::new());
        let done_withdraw = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());

        let mut sim = Simulation::new(env.seed(), start);
        {
            let dir = root.join(LEAD);
            let peer_cluster = cluster.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let trigger_withdraw = Arc::clone(&trigger_withdraw);
            let done_withdraw = Arc::clone(&done_withdraw);
            let block_drain_lead = Arc::clone(&block_drain);
            let stop_lead = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(91);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let trigger_withdraw = Arc::clone(&trigger_withdraw);
                let done_withdraw = Arc::clone(&done_withdraw);
                let block_drain_lead = Arc::clone(&block_drain_lead);
                let stop_lead = Arc::clone(&stop_lead);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger_add.notified().await;
                    peer_cluster.add_member(WORKER_B);
                    let ctx = running.membership_context(&host);
                    for hook in running.hooks.iter() {
                        hook.on_member_added(
                            WORKER_B.to_owned(),
                            format!("{WORKER_B}:{PEER_PORT}"),
                            ctx.clone(),
                        )
                        .await;
                    }
                    done_add.notify_one();

                    trigger_withdraw.notified().await;
                    *block_drain_lead
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = false;
                    peer_cluster.remove_member(WORKER_B);
                    for hook in running.hooks.iter() {
                        hook.on_member_removed(WORKER_B.to_owned(), ctx.clone())
                            .await;
                    }
                    done_withdraw.notify_one();

                    stop_lead.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        for (member, offset) in [(WORKER_A, 92_u64), (WORKER_B, 93_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_member = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_member = Arc::clone(&stop_member);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_member.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        {
            let lead_domain = fixture.lead_domain.clone();
            let moving_domain = fixture.moving_domain.clone();
            let peer_a_run = fixture.peer_a_run.clone();
            let stop_driver = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let lead_domain = lead_domain.clone();
                let moving_domain = moving_domain.clone();
                let peer_a_run = peer_a_run.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let trigger_withdraw = Arc::clone(&trigger_withdraw);
                let done_withdraw = Arc::clone(&done_withdraw);
                let stop_driver = Arc::clone(&stop_driver);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = Vec::new();
                    for page in 1..=3_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                        seeds.push(json!({
                            "url": format!("https://{moving_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        crawl_id,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), moving_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    host.clock().sleep(Duration::from_millis(20)).await;
                    trigger_add.notify_one();
                    done_add.notified().await;
                    trigger_withdraw.notify_one();
                    done_withdraw.notified().await;

                    let finish_res = async {
                        wait_for_run_lifecycle(
                            &host,
                            WORKER_A,
                            peer_a_run.as_str(),
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await?;
                        wait_for_run_lifecycle(
                            &host,
                            LEAD,
                            crawl_id,
                            "finished",
                            Duration::from_secs(6),
                        )
                        .await
                    }
                    .await;
                    stop_driver.notify_waiters();
                    finish_res?;
                    Ok(())
                }
            });
        }

        sim.run()
            .expect("destination withdrawal after failed drain must reconcile source and finish");
        let guard = tracker.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(guard.concurrent_fetch_violations, 0);
        for page in 1..=3_u32 {
            let url = format!("https://{}/page-{page}", fixture.moving_domain);
            assert_eq!(
                guard.fetched_urls.get(&url).copied(),
                Some(1),
                "expected `{url}` fetched once after destination withdrawal; got {:?}",
                guard.fetched_urls
            );
        }
    }

    // 3. Cancel (`run.pause`) while `worker-b` is waiting in `held_incoming`
    //    after `activate_domain` failed: `run.pause` completes promptly without
    //    waiting forever and leaves durably held items explicitly pending in
    //    `worker-b`'s `run.sqlite` with `__goodfetch_held_incoming` preserved.
    {
        let crawl_id = "sim-4512-cancel-held";
        let env = TestEnv::new();
        let root = env.folder().to_path_buf();
        let start = env.start_time();
        let fixture = pick_added_member_domains(crawl_id);
        let cluster = SimCluster::new(
            LEAD,
            &[LEAD, WORKER_A],
            Arc::new(|member, req_params| HandlePlan {
                delay: Duration::from_millis(120),
                enqueue: Vec::new(),
                record: json!({
                    "url": req_params["crawl_request"]["url"],
                    "member": member
                }),
            }),
        )
        .with_peer_extension_fault(Arc::new(|_, target, method| {
            if target == WORKER_B && method == PEER_ACTIVATE_DOMAIN {
                Some(PeerExtensionFault::FailBeforeExec)
            } else {
                None
            }
        }));

        let trigger_add = Arc::new(Notify::new());
        let done_add = Arc::new(Notify::new());
        let stop = Arc::new(Notify::new());

        let mut sim = Simulation::new(env.seed(), start);
        {
            let dir = root.join(LEAD);
            let peer_cluster = cluster.clone();
            let trigger_add = Arc::clone(&trigger_add);
            let done_add = Arc::clone(&done_add);
            let stop_lead = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(101);
            sim.host(LEAD, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let stop_lead = Arc::clone(&stop_lead);
                async move {
                    let running = start_member_host(LEAD, seed, dir, &host, peer_cluster.clone())
                        .await
                        .map_err(|e| format!("{e}"))?;
                    trigger_add.notified().await;
                    peer_cluster.add_member(WORKER_B);
                    let ctx = running.membership_context(&host);
                    for hook in running.hooks.iter() {
                        hook.on_member_added(
                            WORKER_B.to_owned(),
                            format!("{WORKER_B}:{PEER_PORT}"),
                            ctx.clone(),
                        )
                        .await;
                    }
                    done_add.notify_one();
                    stop_lead.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        for (member, offset) in [(WORKER_A, 102_u64), (WORKER_B, 103_u64)] {
            let dir = root.join(member);
            let peer_cluster = cluster.clone();
            let stop_member = Arc::clone(&stop);
            let seed = env.seed().wrapping_add(offset);
            sim.host(member, move |host: Host| {
                let dir = dir.clone();
                let peer_cluster = peer_cluster.clone();
                let stop_member = Arc::clone(&stop_member);
                async move {
                    let running = start_member_host(member, seed, dir, &host, peer_cluster)
                        .await
                        .map_err(|e| format!("{e}"))?;
                    stop_member.notified().await;
                    running.shutdown().await;
                    Ok(())
                }
            });
        }
        {
            let lead_domain = fixture.lead_domain.clone();
            let moving_domain = fixture.moving_domain.clone();
            let worker_b_run = format!("{crawl_id}-p2");
            let stop_driver = Arc::clone(&stop);
            sim.client("driver", move |host: Host| {
                let lead_domain = lead_domain.clone();
                let moving_domain = moving_domain.clone();
                let worker_b_run = worker_b_run.clone();
                let trigger_add = Arc::clone(&trigger_add);
                let done_add = Arc::clone(&done_add);
                let stop_driver = Arc::clone(&stop_driver);
                async move {
                    host.clock().sleep(Duration::from_millis(25)).await;
                    let mut seeds = Vec::new();
                    for page in 1..=8_u32 {
                        seeds.push(json!({
                            "url": format!("https://{lead_domain}/page-{page}"),
                            "label": "page"
                        }));
                        seeds.push(json!({
                            "url": format!("https://{moving_domain}/page-{page}"),
                            "label": "page"
                        }));
                    }
                    let params = build_crawl_start_params(
                        crawl_id,
                        2,
                        &seeds,
                        &[lead_domain.as_str(), moving_domain.as_str()],
                        false,
                    );
                    let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                        .await
                        .map_err(|e| format!("crawl.start failed: {e}"))?;
                    host.clock().sleep(Duration::from_millis(20)).await;
                    trigger_add.notify_one();
                    done_add.notified().await;

                    let pause_res = async {
                        let _ = unary_member_rpc(
                            host.owner(),
                            LEAD,
                            "run.pause",
                            json!({ "run_id": crawl_id }),
                        )
                        .await
                        .map_err(|e| format!("run.pause failed: {e}"))?;
                        wait_for_run_lifecycle(
                            &host,
                            WORKER_B,
                            &worker_b_run,
                            "stopped",
                            Duration::from_secs(3),
                        )
                        .await
                    }
                    .await;
                    stop_driver.notify_waiters();
                    pause_res?;
                    Ok(())
                }
            });
        }

        sim.run()
            .expect("cancel (run.pause) while held_incoming is stuck must complete promptly");
        let worker_b_db = Connection::open(
            per_major_runs(&root, WORKER_B)
                .join(format!("{crawl_id}-p2"))
                .join("run.sqlite"),
        )
        .unwrap();
        let pending_held: i64 = worker_b_db
            .query_row(
                "SELECT COUNT(*) FROM work_items WHERE domain_key = ?1 AND status = 'pending'",
                [&fixture.moving_domain],
                |row| row.get(0),
            )
            .unwrap();
        let held_sentinel: i64 = worker_b_db
            .query_row(
                "SELECT COUNT(*) FROM partition_domain_state WHERE domain_key = ?1 AND area = '__goodfetch_held_incoming'",
                [&fixture.moving_domain],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            pending_held > 0,
            "held items must remain explicitly pending in worker-b run.sqlite at recovery"
        );
        assert_eq!(
            held_sentinel, 1,
            "durable __goodfetch_held_incoming sentinel must remain persisted at recovery"
        );
    }
}

fn pick_three_partition_domains(crawl_id: &str) -> (String, String, String) {
    let map = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: LEAD.to_owned(),
                run_id: RunId::parse(&format!("{crawl_id}-p0")).unwrap(),
                peer_address: format!("{LEAD}:{PEER_PORT}"),
            },
            PartitionSlot {
                partition: 1,
                member: WORKER_A.to_owned(),
                run_id: RunId::parse(&format!("{crawl_id}-p1")).unwrap(),
                peer_address: format!("{WORKER_A}:{PEER_PORT}"),
            },
            PartitionSlot {
                partition: 2,
                member: WORKER_B.to_owned(),
                run_id: RunId::parse(&format!("{crawl_id}-p2")).unwrap(),
                peer_address: format!("{WORKER_B}:{PEER_PORT}"),
            },
        ],
    );
    let mut lead_domain = None;
    let mut first_worker_domain = None;
    let mut second_worker_domain = None;
    for i in 1..=200_u32 {
        let candidate = format!("d{i}.test");
        match map.owner_of(&candidate).partition {
            0 if lead_domain.is_none() => lead_domain = Some(candidate),
            1 if first_worker_domain.is_none() => first_worker_domain = Some(candidate),
            2 if second_worker_domain.is_none() => second_worker_domain = Some(candidate),
            _ => {}
        }
        if lead_domain.is_some() && first_worker_domain.is_some() && second_worker_domain.is_some()
        {
            break;
        }
    }
    (
        lead_domain.expect("found lead domain"),
        first_worker_domain.expect("found worker-a domain"),
        second_worker_domain.expect("found worker-b domain"),
    )
}

/// Regression for #4478 (Q22, ADR 0054, ADR 0052): forwarding 65 links (plus a
/// duplicate of an already-crawled URL) to an ended Partition must NEVER
/// acknowledge(0), silently drop, or reopen the ended Partition; after 3
/// `run_not_found` replies it refreshes ownership to a live Partition,
/// transfers seen fingerprints + ADR 0052 refetch stops read-only from the
/// ended owner, deduplicates the duplicate, survives a lost reply at 64
/// outstanding sends, and delivers all 65 new URLs including the 65th.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4478 multi-Daemon turmoil test covering ended owner, 64+1 sends, lost reply, deduplication, and ADR 0052 refetch-stop transfer"
)]
fn forward_to_ended_partition_refreshes_deduplicates_and_preserves_refetch_stop() {
    let crawl_id = "sim-4478-ended-ok";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let (lead_domain, ended_domain, stay_domain) = pick_three_partition_domains(crawl_id);
    let lead_domain_cb = lead_domain.clone();
    let ended_domain_cb = ended_domain.clone();
    let stay_domain_cb = stay_domain.clone();

    let fetched = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
    let fetched_obs = Arc::clone(&fetched);
    let dropped_forward_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dropped_forward_hook = Arc::clone(&dropped_forward_once);
    let worker_a_ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_a_ended_cb = Arc::clone(&worker_a_ended);
    let forwarded_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let forwarded_once_cb = Arc::clone(&forwarded_once);

    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A, WORKER_B],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if member == WORKER_A {
                // Fast finish so `worker-a` ends before `lead` forwards late links.
                return HandlePlan {
                    delay: Duration::from_millis(10),
                    enqueue: Vec::new(),
                    record: json!({ "url": url, "member": member }),
                };
            }
            if member == LEAD
                && url.contains(&lead_domain_cb)
                && worker_a_ended_cb.load(std::sync::atomic::Ordering::SeqCst)
                && !forwarded_once_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                // Enqueue 1 duplicate of ended `worker-a`'s seed + 65 brand-new URLs
                // (saturating all 64 credits + 65th item!).
                let mut enqueue = Vec::with_capacity(66);
                enqueue.push((
                    format!("https://{ended_domain_cb}/seed-1"),
                    "page".to_owned(),
                ));
                for idx in 1..=65_u32 {
                    enqueue.push((
                        format!("https://{ended_domain_cb}/late-{idx}"),
                        "page".to_owned(),
                    ));
                }
                return HandlePlan {
                    delay: Duration::from_millis(80),
                    enqueue,
                    record: json!({ "url": url, "member": member }),
                };
            }
            let delay = if url.contains(&stay_domain_cb) || url.contains(&lead_domain_cb) {
                Duration::from_millis(200)
            } else {
                Duration::from_millis(5)
            };
            HandlePlan {
                delay,
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    )
    .with_fetch_observers(
        Arc::new(|_, _, _| {}),
        Arc::new(move |_, _, url| {
            let mut map = fetched_obs.lock().unwrap_or_else(PoisonError::into_inner);
            *map.entry(url.to_owned()).or_insert(0) += 1;
        }),
    )
    .with_peer_extension_fault(Arc::new(move |_sender, target, method| {
        if method == goodfetch_partitioned_crawl::forwarding::PEER_FORWARD_LINKS
            && target != WORKER_A
            && !dropped_forward_hook.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // Lose the first reply after remote admission on the rerouted live owner.
            return Some(PeerExtensionFault::DropReplyAfterExec);
        }
        None
    }));

    let stop = Arc::new(Notify::new());
    let stop_refetch = Arc::new(Notify::new());
    let refetch_recorded = Arc::new(Notify::new());
    let mut sim = Simulation::new(env.seed(), start);

    for (member, offset) in [(LEAD, 111_u64), (WORKER_B, 113_u64)] {
        let dir = root.join(member);
        let c = cluster.clone();
        let stop_m = Arc::clone(&stop);
        let seed = env.seed().wrapping_add(offset);
        sim.host(member, move |host: Host| {
            let dir = dir.clone();
            let c = c.clone();
            let stop_m = Arc::clone(&stop_m);
            async move {
                let running = start_member_host(member, seed, dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_m.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }
    {
        let dir = root.join(WORKER_A);
        let c = cluster.clone();
        let stop_m = Arc::clone(&stop);
        let stop_refetch = Arc::clone(&stop_refetch);
        let refetch_recorded = Arc::clone(&refetch_recorded);
        let ended_domain_wa = ended_domain.clone();
        let worker_a_run = RunId::parse(&format!("{crawl_id}-p1")).unwrap();
        let seed = env.seed().wrapping_add(112);
        sim.host(WORKER_A, move |host: Host| {
            let dir = dir.clone();
            let c = c.clone();
            let stop_m = Arc::clone(&stop_m);
            let stop_refetch = Arc::clone(&stop_refetch);
            let refetch_recorded = Arc::clone(&refetch_recorded);
            let ended_domain_wa = ended_domain_wa.clone();
            let worker_a_run = worker_a_run.clone();
            async move {
                let running = start_member_host(WORKER_A, seed, dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_refetch.notified().await;
                let _ = running
                    .run_index
                    .record_transferred_refetch_stop(RefetchStopped {
                        domain: ended_domain_wa,
                        first_stopped: start,
                        last_run: worker_a_run,
                        cause: "challenge".to_owned(),
                        project_file: None,
                    })
                    .await;
                refetch_recorded.notify_one();
                stop_m.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    let report_out = Arc::new(Mutex::new(Option::<Value>::None));
    let report_driver = Arc::clone(&report_out);
    {
        let lead_domain = lead_domain.clone();
        let ended_domain = ended_domain.clone();
        let stay_domain = stay_domain.clone();
        let stop_driver = Arc::clone(&stop);
        let worker_a_ended_driver = Arc::clone(&worker_a_ended);
        sim.client("driver", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let ended_domain = ended_domain.clone();
            let stay_domain = stay_domain.clone();
            let stop_driver = Arc::clone(&stop_driver);
            let stop_refetch = Arc::clone(&stop_refetch);
            let refetch_recorded = Arc::clone(&refetch_recorded);
            let worker_a_ended_driver = Arc::clone(&worker_a_ended_driver);
            let report_driver = Arc::clone(&report_driver);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let mut seeds = vec![json!({
                    "url": format!("https://{ended_domain}/seed-1"),
                    "label": "page"
                })];
                for idx in 1..=12_u32 {
                    seeds.push(json!({
                        "url": format!("https://{lead_domain}/page-{idx}"),
                        "label": "page"
                    }));
                    seeds.push(json!({
                        "url": format!("https://{stay_domain}/page-{idx}"),
                        "label": "page"
                    }));
                }
                let params = build_crawl_start_params(
                    crawl_id,
                    3,
                    &seeds,
                    &[
                        lead_domain.as_str(),
                        ended_domain.as_str(),
                        stay_domain.as_str(),
                    ],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                // Wait for `worker-a` Partition 1 to finish cleanly and record ADR 0052 refetch stop.
                let worker_a_run = format!("{crawl_id}-p1");
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    &worker_a_run,
                    "finished",
                    Duration::from_secs(3),
                )
                .await?;
                stop_refetch.notify_one();
                refetch_recorded.notified().await;
                worker_a_ended_driver.store(true, std::sync::atomic::Ordering::SeqCst);

                let deadline = host.clock().now() + Duration::from_secs(10);
                loop {
                    if let Ok(progress) = unary_member_rpc(
                        host.owner(),
                        LEAD,
                        "run.progress",
                        json!({ "run_id": crawl_id }),
                    )
                    .await
                        && progress["lifecycle"] == "finished"
                    {
                        break;
                    }
                    if host.clock().now() >= deadline {
                        stop_driver.notify_waiters();
                        return Err("crawl did not finish before deadline".into());
                    }
                    host.clock().sleep(Duration::from_millis(40)).await;
                }
                let report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("run.report failed: {e}"))?;
                *report_driver.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
                stop_driver.notify_waiters();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4478 ended-owner forward refresh simulation must succeed");

    let report = report_out
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("run.report returned");
    assert_eq!(report["lifecycle"], "finished", "report: {report}");
    assert_eq!(report["completeness"], "complete", "report: {report}");

    // 1. Ended Partition 1 (`worker-a`) must NEVER be reopened (`epoch == 1`, only `seed-1`).
    let wa_db = Connection::open(
        per_major_runs(&root, WORKER_A)
            .join(format!("{crawl_id}-p1"))
            .join("run.sqlite"),
    )
    .unwrap();
    let (wa_lifecycle, wa_epoch): (String, i64) = wa_db
        .query_row("SELECT lifecycle, epoch FROM run", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(wa_lifecycle, "finished");
    assert_eq!(wa_epoch, 1, "ended Partition must never be reopened");
    let wa_items: i64 = wa_db
        .query_row("SELECT COUNT(*) FROM work_items", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        wa_items, 1,
        "ended Partition must not receive late forwarded links"
    );

    // 2. Duplicate `seed-1` crawled ONCE; all 65 late URLs (including 65th) crawled ONCE!
    let fetched_map = fetched.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        fetched_map
            .get(&format!("https://{ended_domain}/seed-1"))
            .copied(),
        Some(1),
        "duplicate forwarded URL must be deduplicated against transferred seen_fingerprints"
    );
    for idx in 1..=65_u32 {
        let url = format!("https://{ended_domain}/late-{idx}");
        assert_eq!(
            fetched_map.get(&url).copied(),
            Some(1),
            "forwarded URL `{url}` must succeed exactly once on live owner"
        );
    }

    // 3. ADR 0052 `refetch_stop` preserved on the live owner's RunIndex (and cleared from ended owner).
    let lead_record = read_lead_crawl_record(&root, crawl_id);
    let final_owner = lead_record.map.owner_of(&ended_domain);
    assert_ne!(
        final_owner.partition, 1,
        "ownership must have moved off ended Partition 1"
    );
    let final_stops = RunIndex::read_refetch_stops_file(
        &per_major_run_index(&root, &final_owner.member),
        &final_owner.run_id,
    );
    assert!(
        final_stops.iter().any(|s| s.domain == ended_domain),
        "ADR 0052 refetch_stop for `{ended_domain}` must be preserved on live owner `{}`: {final_stops:?}",
        final_owner.member
    );
}

/// Regression for #4478 (Q22, ADR 0054): when all candidate owner Partitions
/// have ended and no live Partition remains to accept forwarded links, the
/// crawl MUST NOT silently drop them or reopen an ended Partition; `run.report`
/// must end explicitly `incomplete` with structured error
/// `partition_forward_incomplete`.
///
/// Covers: error:partition_forward_incomplete
#[test]
#[expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4478 turmoil test verifying explicit incomplete report and structured error when no live owner remains"
)]
fn forward_to_ended_partition_without_live_owner_surfaces_structured_incomplete() {
    let crawl_id = "sim-4478-no-live";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_added_member_domains(crawl_id);
    let lead_domain = fixture.lead_domain;
    let ended_domain = fixture.moving_domain;
    let lead_domain_cb = lead_domain.clone();
    let ended_domain_cb = ended_domain.clone();

    let worker_a_ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_a_ended_cb = Arc::clone(&worker_a_ended);
    let lead_seen = Arc::new(Mutex::new(0_u32));
    let lead_seen_cb = Arc::clone(&lead_seen);

    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if member == WORKER_A {
                return HandlePlan {
                    delay: Duration::from_millis(10),
                    enqueue: Vec::new(),
                    record: json!({ "url": url, "member": member }),
                };
            }
            let count = {
                let mut g = lead_seen_cb.lock().unwrap_or_else(PoisonError::into_inner);
                *g += 1;
                *g
            };
            // On LEAD's second (final!) local page, after WORKER_A has ended,
            // enqueue 65 URLs for `ended_domain`; LEAD then immediately finishes
            // so NO live Partition remains anywhere in the crawl.
            if count == 2
                && url.contains(&lead_domain_cb)
                && worker_a_ended_cb.load(std::sync::atomic::Ordering::SeqCst)
            {
                let enqueue = (1..=65_u32)
                    .map(|idx| {
                        (
                            format!("https://{ended_domain_cb}/late-{idx}"),
                            "page".to_owned(),
                        )
                    })
                    .collect();
                return HandlePlan {
                    delay: Duration::from_millis(10),
                    enqueue,
                    record: json!({ "url": url, "member": member }),
                };
            }
            HandlePlan {
                delay: Duration::from_millis(150),
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    );

    let stop = Arc::new(Notify::new());
    let mut sim = Simulation::new(env.seed(), start);
    for (member, offset) in [(LEAD, 121_u64), (WORKER_A, 122_u64)] {
        let dir = root.join(member);
        let c = cluster.clone();
        let stop_m = Arc::clone(&stop);
        let seed = env.seed().wrapping_add(offset);
        sim.host(member, move |host: Host| {
            let dir = dir.clone();
            let c = c.clone();
            let stop_m = Arc::clone(&stop_m);
            async move {
                let running = start_member_host(member, seed, dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_m.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    let report_out = Arc::new(Mutex::new(Option::<Value>::None));
    let report_driver = Arc::clone(&report_out);
    {
        let lead_domain = lead_domain.clone();
        let ended_domain = ended_domain.clone();
        let stop_driver = Arc::clone(&stop);
        let worker_a_ended_driver = Arc::clone(&worker_a_ended);
        sim.client("driver", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let ended_domain = ended_domain.clone();
            let stop_driver = Arc::clone(&stop_driver);
            let worker_a_ended_driver = Arc::clone(&worker_a_ended_driver);
            let report_driver = Arc::clone(&report_driver);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let seeds = vec![
                    json!({ "url": format!("https://{ended_domain}/seed-1"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/page-1"), "label": "page" }),
                    json!({ "url": format!("https://{lead_domain}/page-2"), "label": "page" }),
                ];
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &seeds,
                    &[lead_domain.as_str(), ended_domain.as_str()],
                    false,
                );
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("crawl.start failed: {e}"))?;
                let worker_a_run = format!("{crawl_id}-p1");
                wait_for_run_lifecycle(
                    &host,
                    WORKER_A,
                    &worker_a_run,
                    "finished",
                    Duration::from_secs(3),
                )
                .await?;
                worker_a_ended_driver.store(true, std::sync::atomic::Ordering::SeqCst);

                let report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("run.report failed: {e}"))?;
                *report_driver.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
                stop_driver.notify_waiters();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4478 no-live-owner simulation must complete");

    let report = report_out
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("run.report returned");
    assert_eq!(
        report["completeness"], "incomplete",
        "crawl with undeliverable forwarded links must end incomplete: {report}"
    );
    let reasons = report["completeness_reasons"]
        .as_array()
        .expect("completeness_reasons array");
    assert!(
        reasons
            .iter()
            .any(|r| r["code"] == "partition_forward_incomplete" && r["count"] == 65),
        "expected partition_forward_incomplete reason with count 65: {report}"
    );
    assert_eq!(
        report["error"]["code"], "partition_forward_incomplete",
        "expected structured EndingError: {report}"
    );
    assert_eq!(report["error"]["details"]["undelivered_count"], 65);

    // Neither Partition was reopened.
    for (member, part_idx) in [(LEAD, 0), (WORKER_A, 1)] {
        let db = Connection::open(
            per_major_runs(&root, member)
                .join(format!("{crawl_id}-p{part_idx}"))
                .join("run.sqlite"),
        )
        .unwrap();
        let epoch: i64 = db
            .query_row("SELECT epoch FROM run", [], |row| row.get(0))
            .unwrap();
        assert_eq!(epoch, 1, "ended Partition {member} must never be reopened");
    }
}

/// Regression for #4426: when Phase 1 `partition.prepare_member` fails on one
/// Group member during `crawl.start` (`partitions = 2`), the coordinator must
/// send `partition.unprepare_member` to clean up already-prepared slots,
/// reclaim `known`/`by_partition_run` and `partitioned-crawls.sqlite` rows on
/// Lead and workers via `partition.unregister`, and allow a clean retry under
/// the same `crawl_id`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end #4426 turmoil test verifying failed-start unprepare + SQLite/memory reclamation and clean retry across real Daemons"
)]
fn failed_partitioned_start_reclaims_prepared_and_sqlite_and_allows_clean_retry() {
    let crawl_id = "sim-4426-reclaim";
    let env = TestEnv::new();
    let root = env.folder().to_path_buf();
    let start = env.start_time();
    let fixture = pick_added_member_domains(crawl_id);
    let lead_domain = fixture.lead_domain;
    let worker_domain = fixture.moving_domain;

    let fail_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fail_once_hook = Arc::clone(&fail_once);
    let unprepare_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unprepare_count_hook = Arc::clone(&unprepare_count);
    let unregister_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let unregister_count_hook = Arc::clone(&unregister_count);

    let cluster = SimCluster::new(
        LEAD,
        &[LEAD, WORKER_A],
        Arc::new(move |member, req_params| {
            let url = req_params["crawl_request"]["url"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            HandlePlan {
                delay: Duration::from_millis(10),
                enqueue: Vec::new(),
                record: json!({ "url": url, "member": member }),
            }
        }),
    )
    .with_peer_extension_fault(Arc::new(move |_sender, target, method| {
        if method == "partition.unprepare_member" {
            unprepare_count_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        } else if method == "partition.unregister" {
            unregister_count_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        } else if method == "partition.prepare_member"
            && target == WORKER_A
            && fail_once_hook.swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Some(PeerExtensionFault::FailBeforeExec);
        }
        None
    }));

    let stop = Arc::new(Notify::new());
    let mut sim = Simulation::new(env.seed(), start);
    for (member, offset) in [(LEAD, 131_u64), (WORKER_A, 132_u64)] {
        let dir = root.join(member);
        let c = cluster.clone();
        let stop_m = Arc::clone(&stop);
        let seed = env.seed().wrapping_add(offset);
        sim.host(member, move |host: Host| {
            let dir = dir.clone();
            let c = c.clone();
            let stop_m = Arc::clone(&stop_m);
            async move {
                let running = start_member_host(member, seed, dir, &host, c)
                    .await
                    .map_err(|e| format!("{e}"))?;
                stop_m.notified().await;
                running.shutdown().await;
                Ok(())
            }
        });
    }

    let retry_report = Arc::new(Mutex::new(Option::<Value>::None));
    let retry_report_driver = Arc::clone(&retry_report);
    {
        let lead_domain = lead_domain.clone();
        let worker_domain = worker_domain.clone();
        let root_driver = root.clone();
        let stop_driver = Arc::clone(&stop);
        sim.client("driver", move |host: Host| {
            let lead_domain = lead_domain.clone();
            let worker_domain = worker_domain.clone();
            let root_driver = root_driver.clone();
            let stop_driver = Arc::clone(&stop_driver);
            let retry_report_driver = Arc::clone(&retry_report_driver);
            async move {
                host.clock().sleep(Duration::from_millis(25)).await;
                let seeds = vec![
                    json!({ "url": format!("https://{lead_domain}/p1"), "label": "page" }),
                    json!({ "url": format!("https://{worker_domain}/p1"), "label": "page" }),
                ];
                let params = build_crawl_start_params(
                    crawl_id,
                    2,
                    &seeds,
                    &[lead_domain.as_str(), worker_domain.as_str()],
                    false,
                );

                // First start fails in Phase 1 on WORKER_A.
                let first_res =
                    unary_member_rpc(host.owner(), LEAD, "crawl.start", params.clone()).await;
                if first_res.is_ok() {
                    return Err(
                        "expected first crawl.start to fail on injected Phase 1 fault"
                            .to_owned()
                            .into(),
                    );
                }

                // Failed crawl must NOT be retained in `known` on LEAD.
                let missing_report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await;
                if missing_report.is_ok() {
                    return Err(
                        "failed-start crawl_id must be reclaimed from Lead CrawlRegistry::known"
                            .to_owned()
                            .into(),
                    );
                }

                // Failed crawl must NOT be retained in `partitioned-crawls.sqlite`
                // on either Lead or Worker.
                for member in [LEAD, WORKER_A] {
                    let store_file = root_driver
                        .join(member)
                        .join("0.1")
                        .join("partitioned-crawls.sqlite");
                    if store_file.exists() {
                        let conn = Connection::open(&store_file)?;
                        let count: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM partitioned_crawls WHERE crawl_id = ?1",
                                [crawl_id],
                                |row| row.get(0),
                            )
                            .unwrap_or(0);
                        if count != 0 {
                            return Err(format!(
                                "failed-start crawl `{crawl_id}` leaked into `{}` ({count} rows)",
                                store_file.display()
                            )
                            .into());
                        }
                    }
                }

                // Retry under the same `crawl_id` succeeds cleanly!
                let _ = unary_member_rpc(host.owner(), LEAD, "crawl.start", params)
                    .await
                    .map_err(|e| format!("retried crawl.start failed: {e}"))?;
                let report = unary_member_rpc(
                    host.owner(),
                    LEAD,
                    "run.report",
                    json!({ "run_id": crawl_id }),
                )
                .await
                .map_err(|e| format!("retried run.report failed: {e}"))?;
                *retry_report_driver
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(report);
                stop_driver.notify_waiters();
                Ok(())
            }
        });
    }

    sim.run()
        .expect("#4426 failed-start reclamation simulation must complete");

    assert!(
        unprepare_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "Phase 1 failure must trigger partition.unprepare_member cleanup"
    );
    assert!(
        unregister_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "failed start must trigger partition.unregister cleanup"
    );
    let report = retry_report
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .expect("retried run.report returned");
    assert_eq!(
        report["lifecycle"], "finished",
        "retried crawl must finish cleanly: {report}"
    );
    assert_eq!(
        report["completeness"], "complete",
        "retried crawl must be complete: {report}"
    );
}
