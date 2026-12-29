//! Coordinator registration, preparation, recovery and fan-out behavior.

use std::future::{Future, pending, ready};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use super::handoff_table::{OutboundHandoffKey, OutboundHandoffPhase, SourceCleanup};
use super::test_support::{test_ext_ctx, test_ext_ctx_with_peer};
use super::{STORE, UserStore, try_join_all_slots};

type SlotFuture = Pin<Box<dyn Future<Output = Result<u32, &'static str>>>>;

#[test]
fn try_join_all_slots_short_circuits_on_first_error() {
    let token = Arc::new(());
    let held = Arc::clone(&token);
    let futures: Vec<SlotFuture> = vec![
        Box::pin(async move {
            pending::<()>().await;
            drop(held);
            Ok(0)
        }),
        Box::pin(ready(Err("slot-1 failed"))),
    ];

    let mut cx = Context::from_waker(Waker::noop());
    let poll = pin!(try_join_all_slots(futures)).poll(&mut cx);
    assert_eq!(poll, Poll::Ready(Err("slot-1 failed")));
    assert_eq!(
        Arc::strong_count(&token),
        1,
        "pending sibling future must be dropped on short-circuit"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies PublishMapHandler and cache_record epoch monotonicity across stale, duplicate, and advancing epochs"
)]
async fn publish_map_and_cache_record_reject_stale_and_duplicate_epochs() {
    use std::collections::{BTreeMap, BTreeSet};

    use goodfetch_crawl::CrawlRuntime;
    use goodfetch_engine::PeerExtensionHandler as _;
    use goodfetch_protocol::group::LeadEpoch;
    use goodfetch_protocol::run::RunId;
    use goodfetch_test_support::TestEnv;

    use super::State;
    use super::handoff::PublishMapHandler;
    use super::handoff_tests::inline_store;
    use crate::handoff::PublishMapRequest;
    use crate::rendezvous::{PartitionMap, PartitionSlot};
    use crate::store::{ArchivedPartition, PartitionedCrawlRecord};

    let env = TestEnv::new();
    let (owner, store) = inline_store(&env);
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_store(store);
    let crawl_id = RunId::parse("epoch-guard-crawl").unwrap();
    let slot_lead = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("epoch-guard-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let slot_a = PartitionSlot {
        partition: 1,
        member: "worker-a".to_owned(),
        run_id: RunId::parse("epoch-guard-crawl-p1").unwrap(),
        peer_address: "worker-a:9671".to_owned(),
    };
    let slot_b = PartitionSlot {
        partition: 2,
        member: "worker-b".to_owned(),
        run_id: RunId::parse("epoch-guard-crawl-p2").unwrap(),
        peer_address: "worker-b:9671".to_owned(),
    };
    let map_e2 = PartitionMap::new(2, vec![slot_lead.clone(), slot_a.clone()]);
    let archived_c = ArchivedPartition {
        partition: 3,
        member: "worker-c".to_owned(),
        run_id: RunId::parse("epoch-guard-crawl-p3").unwrap(),
        report: None,
        usage: goodfetch_protocol::run::RunUsage::default(),
        datasets: Vec::new(),
        records: BTreeMap::new(),
    };
    let initial = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map_e2.clone(),
        created_at: 1,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        departed: vec![archived_c],
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    state.cache_record(initial.clone());
    let live_map = state.live_map_handle(&crawl_id, map_e2.clone());

    // 1. Stale epoch 1 must NOT overwrite epoch 2 in `known` or `live_maps`.
    let stale_map_e1 = PartitionMap::new(1, vec![slot_lead.clone(), slot_b.clone()]);
    let publish = PublishMapHandler(Arc::clone(&state));
    let _ = publish
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PublishMapRequest {
                crawl_id: crawl_id.clone(),
                map: stale_map_e1,
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(state.get_known(&crawl_id).unwrap().map, map_e2);
    assert_eq!(*live_map.read(), Arc::new(map_e2.clone()));

    // 2. Conflicting duplicate epoch 2 must NOT overwrite existing epoch 2.
    let dup_map_e2 = PartitionMap::new(2, vec![slot_lead.clone(), slot_b.clone()]);
    let _ = publish
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PublishMapRequest {
                crawl_id: crawl_id.clone(),
                map: dup_map_e2.clone(),
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            })
            .unwrap(),
        )
        .await;
    assert_eq!(
        state.get_known(&crawl_id).unwrap().map,
        map_e2,
        "duplicate epoch 2 must not overwrite existing epoch 2 in registry.known"
    );
    assert_eq!(
        *live_map.read(),
        Arc::new(map_e2.clone()),
        "duplicate epoch 2 must not overwrite existing epoch 2 in live_maps"
    );

    // 3. Strictly higher epoch 3 advances `known` and `live_maps` while preserving `departed`.
    let map_e3 = PartitionMap::new(3, vec![slot_lead, slot_a, slot_b]);
    let _ = publish
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PublishMapRequest {
                crawl_id: crawl_id.clone(),
                map: map_e3.clone(),
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let after = state.get_known(&crawl_id).unwrap();
    assert_eq!(after.map, map_e3);
    assert_eq!(after.departed.len(), 1);
    assert_eq!(*live_map.read(), Arc::new(map_e3));
    owner.stop().await;
}

#[tokio::test]
async fn an_older_peer_can_reroute_without_the_departed_members_name() {
    verify_reroute_after_concurrent_bump(None).await;
}

#[tokio::test]
async fn reroute_adopted_domain_retries_on_concurrent_epoch_bump_without_clobbering() {
    verify_reroute_after_concurrent_bump(Some("worker-a")).await;
}

#[expect(
    clippy::too_many_lines,
    reason = "verifies RerouteAdoptedDomainHandler retry under concurrent epoch bump with inline fake GroupPeer"
)]
async fn verify_reroute_after_concurrent_bump(from_member: Option<&str>) {
    use std::collections::{BTreeMap, BTreeSet};

    use goodfetch_crawl::CrawlRuntime;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::{GroupPeer, PeerExtensionHandler as _, RunIndex};
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::group::LeadEpoch;
    use goodfetch_protocol::run::{RunId, RunUsage};
    use serde_json::json;

    use super::State;
    use super::handoff::RerouteAdoptedDomainHandler;
    use super::handoff_tests::ScriptedPeer;
    use crate::handoff::{RerouteAdoptedDomainRequest, RerouteAdoptedDomainResponse};
    use crate::rendezvous::{PartitionMap, PartitionSlot};
    use crate::store::{ArchivedPartition, PartitionedCrawlRecord};
    use crate::sync::Mutex;

    let env = goodfetch_test_support::TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let version = ProductVersion::parse("0.1.0").unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let crawl_id = RunId::parse("reroute-race").unwrap();
    let slot_lead = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("reroute-race-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let slot_b = PartitionSlot {
        partition: 1,
        member: "worker-b".to_owned(),
        run_id: RunId::parse("reroute-race-p1").unwrap(),
        peer_address: "worker-b:9671".to_owned(),
    };
    let slot_c = PartitionSlot {
        partition: 2,
        member: "worker-c".to_owned(),
        run_id: RunId::parse("reroute-race-p2").unwrap(),
        peer_address: "worker-c:9671".to_owned(),
    };
    let archived_a = ArchivedPartition {
        partition: 9,
        member: "worker-a".to_owned(),
        run_id: RunId::parse("reroute-race-p9").unwrap(),
        report: None,
        usage: RunUsage::default(),
        datasets: Vec::new(),
        records: BTreeMap::new(),
    };
    let mut map_e2 = PartitionMap::new(2, vec![slot_lead, slot_b]);
    // The closed target (0), the caller and the departed member
    // differ. The newly selected live owner is a fourth member.
    map_e2.domain_overrides.insert("adopted.test".to_owned(), 0);
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map_e2,
        created_at: 1,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });

    let bumped = Mutex::new(false);
    let state_for_peer = Arc::clone(&state);
    let crawl_id_for_peer = crawl_id.clone();
    let slot_c_for_peer = slot_c.clone();
    let archived_a_for_peer = archived_a.clone();
    let holds = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::clone(&holds);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == crate::handoff::PEER_PUBLISH_MAP
                && let Some(source) = payload["hold_incoming_from"].get("adopted.test")
            {
                sent.lock().push(source.clone());
            }
            Ok(json!({ "ok": true }))
        },
        move |_, _| {
            let should_bump = {
                let mut flag = bumped.lock();
                let first = !*flag;
                *flag = true;
                first
            };
            if should_bump {
                // Simulate a concurrent membership change + archival bumping
                // epoch 2 -> 3 while `is_partition_slot_live` is awaiting!
                let mut current = state_for_peer.get_known(&crawl_id_for_peer).unwrap();
                let mut next_map = current.map.clone();
                next_map.map_epoch = 3;
                next_map.slots.push(slot_c_for_peer.clone());
                next_map
                    .domain_overrides
                    .insert("other.test".to_owned(), slot_c_for_peer.partition);
                current.map = next_map;
                current.departed.push(archived_a_for_peer.clone());
                state_for_peer.cache_record(current);
            }
            Ok(json!({
                "run_id": "reroute-race-p1",
                "position": 1,
                "at": "2026-12-09T00:00:00Z",
                "lifecycle": "running",
                "writer": "live",
                "epoch": 1,
                "pauses": [],
                "last": false
            }))
        },
    ));
    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let store = UserStore::open(
        env.home().join("0.1").join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    state.bind_host(goodfetch_engine::GroupHostHandles::new(
        run_index,
        Clock::system(),
        goodfetch_engine::tasks::TaskStarter::clone(&owner),
        Some(Arc::downgrade(&peer)),
        vec![store],
    ));

    let handler = RerouteAdoptedDomainHandler(Arc::clone(&state));
    let payload = serde_json::to_value(RerouteAdoptedDomainRequest {
        crawl_id: crawl_id.clone(),
        domain_key: "adopted.test".to_owned(),
        excluded_partitions: vec![0],
        from_member: from_member.map(str::to_owned),
    })
    .unwrap();
    let raw = handler
        .handle(
            test_ext_ctx_with_peer("adopting-member", LeadEpoch::new(1), Arc::clone(&peer)),
            payload,
        )
        .await
        .expect("reroute succeeds after retrying on concurrent epoch bump");
    let resp: RerouteAdoptedDomainResponse = serde_json::from_value(raw).unwrap();
    let next_map = resp.map.expect("reroute returns updated map");
    assert_eq!(
        next_map.map_epoch, 4,
        "reroute must advance past concurrent epoch 3 to epoch 4 (not overwrite epoch 3)"
    );
    assert!(
        next_map.slot(slot_c.partition).is_some(),
        "concurrently added slot_c must NOT be clobbered"
    );
    assert_eq!(
        next_map.domain_overrides.get("other.test").copied(),
        Some(slot_c.partition),
        "concurrent domain override must NOT be clobbered"
    );
    assert_eq!(
        next_map.domain_overrides.get("adopted.test").copied(),
        Some(resp.target.unwrap().partition),
        "adopted.test override must be recorded"
    );
    let stored = state.get_known(&crawl_id).unwrap();
    assert_eq!(
        stored.departed.len(),
        1,
        "concurrently archived departed entry must NOT be clobbered"
    );
    assert_eq!(stored.departed[0].run_id, archived_a.run_id);
    let expected = from_member.unwrap_or("lead");
    assert_eq!(*holds.lock(), [json!(expected)]);
    owner.stop().await;
}

/// On a restarted Worker an empty result would silently drop committed
/// records before the first local RPC binds the handles (#4504).
#[tokio::test]
async fn read_records_handler_fails_closed_before_host_handles_hydrated() {
    use goodfetch_engine::PeerExtensionHandler as _;

    use super::*;
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let handler = ReadRecordsHandler(Arc::clone(&state));
    let err = handler
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(ReadRecordsRequest {
                run_id: RunId::parse("crawl-uninit-p1").unwrap(),
                dataset: "pages".to_owned(),
                after: 0,
                through: None,
                wall: None,
                limit: None,
            })
            .unwrap(),
        )
        .await
        .expect_err("uninitialized worker must fail closed instead of returning empty records");
    assert_eq!(err.code(), ProtocolFailure::InternalError.name());
    assert!(err.details().is_none());
    assert!(
        err.message().contains("unavailable"),
        "unexpected error message: {}",
        err.message()
    );
}

#[tokio::test(start_paused = true)]
async fn prepared_cap_fails_closed_retryable_and_ttl_sweeps_expired() {
    use goodfetch_engine::PeerExtensionHandler as _;

    use super::*;

    let state = Arc::new(State::new(CrawlRuntime::default()));
    let handler = PrepareMemberHandler(Arc::clone(&state));
    let make_prepared = |idx: usize| -> PreparedPartition {
        let crawl_id = RunId::parse(&format!("cap-crawl-{idx}")).unwrap();
        let run_id = RunId::parse(&format!("cap-crawl-{idx}-p0")).unwrap();
        let map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: run_id.clone(),
                peer_address: "worker-a:9671".to_owned(),
            }],
        );
        PreparedPartition {
            crawl_id,
            partition: 0,
            run_id,
            map,
            initial_seeds: Vec::new(),
            initial_held_domains: Vec::new(),
        }
    };

    // Fill `prepared` up to the hard cap.
    for idx in 0..MAX_PREPARED_ENTRIES {
        let resp = handler
            .handle(
                test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(make_prepared(idx)).unwrap(),
            )
            .await
            .expect("entries within cap must succeed");
        assert_eq!(resp.get("ok"), Some(&json!(true)));
        assert_eq!(resp.get(PREPARED_MARKER_CAPABILITY), Some(&json!(true)));
    }

    // Idempotent retry for an already-present `run_id` succeeds at cap.
    handler
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(make_prepared(0)).unwrap(),
        )
        .await
        .expect("idempotent retry of an in-flight run_id must succeed at cap");

    // A new `run_id` past the hard cap MUST fail closed with a retryable
    // error and MUST NOT silently evict any existing live entry.
    let overflow_err = handler
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(make_prepared(MAX_PREPARED_ENTRIES)).unwrap(),
        )
        .await
        .expect_err("prepared table at hard cap must fail closed");
    assert!(
        overflow_err.retryable(),
        "hard-cap refusal must be retryable, got: {overflow_err:?}"
    );
    assert_eq!(overflow_err.code(), RUN_BUSY.name);

    // Verify the first entry is still intact before TTL expires.
    let first_id = RunId::parse("cap-crawl-0-p0").unwrap();
    assert!(
        state.registry.read().prepared.contains_key(&first_id),
        "existing in-flight entry must not be silently evicted"
    );

    // Advance past `PREPARED_TTL` (> 10s peer RPC timeout): expired entries
    // are swept on `take_prepared` and `PrepareMemberHandler`.
    assert!(
        PREPARED_TTL > Duration::from_secs(10),
        "PREPARED_TTL must exceed 10s peer RPC timeout"
    );
    tokio::time::advance(PREPARED_TTL + Duration::from_secs(1)).await;

    assert!(
        state.take_prepared(&first_id, None).is_none(),
        "expired prepared entry must be swept and never returned by take_prepared"
    );

    // Now a fresh entry succeeds cleanly after TTL sweep reclaimed the table.
    handler
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(make_prepared(MAX_PREPARED_ENTRIES)).unwrap(),
        )
        .await
        .expect("after TTL sweep, new prepared entry must succeed");
    let fresh_id = RunId::parse(&format!("cap-crawl-{MAX_PREPARED_ENTRIES}-p0")).unwrap();
    assert!(
        state.take_prepared(&fresh_id, None).is_some(),
        "fresh prepared entry must be retrievable before TTL expires"
    );
}

#[tokio::test]
async fn unprepare_member_handler_removes_prepared_and_is_idempotent() {
    use goodfetch_engine::PeerExtensionHandler as _;

    use super::*;

    let state = Arc::new(State::new(CrawlRuntime::default()));
    let prepare = PrepareMemberHandler(Arc::clone(&state));
    let unprepare = UnprepareMemberHandler(Arc::clone(&state));
    let crawl_id = RunId::parse("unprep-crawl").unwrap();
    let run_id = RunId::parse("unprep-crawl-p0").unwrap();
    let map = PartitionMap::new(
        1,
        vec![PartitionSlot {
            partition: 0,
            member: "worker-a".to_owned(),
            run_id: run_id.clone(),
            peer_address: "worker-a:9671".to_owned(),
        }],
    );
    prepare
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PreparedPartition {
                crawl_id,
                partition: 0,
                run_id: run_id.clone(),
                map,
                initial_seeds: Vec::new(),
                initial_held_domains: Vec::new(),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    let first = unprepare
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(UnprepareMemberRequest {
                run_id: run_id.clone(),
                admission: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.get("removed"), Some(&json!(true)));
    assert!(state.take_prepared(&run_id, None).is_none());

    let second = unprepare
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(UnprepareMemberRequest {
                run_id,
                admission: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.get("removed"), Some(&json!(false)));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises both Phase 1 (with ADR 0055 MethodNotFound) and Phase 2 launch failure unprepare/abort paths"
)]
async fn launch_partitions_unprepares_on_phase1_and_phase2_failures() {
    use super::handoff_tests::ScriptedPeer;
    use super::*;

    let crawl_id = RunId::parse("launch-fail-crawl").unwrap();
    let slot_0 = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: RunId::parse("launch-fail-crawl-p0").unwrap(),
        peer_address: "lead:9671".to_owned(),
    };
    let slot_1 = PartitionSlot {
        partition: 1,
        member: "worker-a".to_owned(),
        run_id: RunId::parse("launch-fail-crawl-p1").unwrap(),
        peer_address: "worker-a:9671".to_owned(),
    };
    let map = PartitionMap::new(1, vec![slot_0.clone(), slot_1.clone()]);
    let params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "https://alpha.test/1", "label": "page" }]
    }))
    .unwrap();

    // Phase 1 failure: slot 1 fails with RUN_BUSY; unprepare is sent to all
    // slots and tolerates MethodNotFound (ADR 0055 older minor peer).
    let unprepared_p1 = Arc::new(Mutex::new(Vec::<String>::new()));
    let unprepared_p1_ext = Arc::clone(&unprepared_p1);
    let peer_p1: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_PREPARE_MEMBER {
                let run_id = payload["run_id"].as_str().unwrap_or_default();
                if run_id.ends_with("-p1") {
                    return Err(CallError::new(
                        &RUN_BUSY,
                        "queue full",
                        &RunDetails {
                            run_id: RunId::parse(run_id).unwrap(),
                            path: None,
                        },
                    ));
                }
                return Ok(json!({ "ok": true, PREPARED_MARKER_CAPABILITY: true }));
            }
            if method == PEER_UNPREPARE_MEMBER {
                let run_id = payload["run_id"].as_str().unwrap_or_default().to_owned();
                unprepared_p1_ext.lock().push(run_id.clone());
                if run_id.ends_with("-p0") {
                    return Err(CallError::protocol(
                        ProtocolFailure::MethodNotFound,
                        "older minor peer without partition.unprepare_member",
                    ));
                }
                return Ok(json!({ "ok": true, "removed": true }));
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    ));
    let LaunchFailure::Rejected(err_p1) = launch_partitions(
        &peer_p1,
        &crawl_id,
        &map,
        &params,
        BTreeMap::new(),
        "phase-one",
        true,
    )
    .await
    .expect_err("phase 1 failure must fail launch_partitions") else {
        panic!("a failed preparation cannot have started work");
    };
    assert_eq!(err_p1.code(), RUN_BUSY.name);
    assert!(err_p1.retryable());
    let p1_unpreps = unprepared_p1.lock().clone();
    assert!(
        p1_unpreps.contains(&slot_0.run_id.as_str().to_owned()),
        "Phase 1 failure must unprepare already-prepared slot 0, got: {p1_unpreps:?}"
    );

    // Phase 2 failure: slot 0 starts, slot 1 fails crawl.start; slot 0 is
    // aborted and slot 1 is unprepared.
    let unprepared_p2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let unprepared_p2_ext = Arc::clone(&unprepared_p2);
    let aborted_p2 = Arc::new(Mutex::new(Vec::<String>::new()));
    let aborted_p2_rpc = Arc::clone(&aborted_p2);
    let saw_marker = Arc::new(Mutex::new(false));
    let saw_marker_rpc = Arc::clone(&saw_marker);
    let peer_p2: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        move |method, payload| {
            if method == PEER_PREPARE_MEMBER {
                return Ok(json!({ "ok": true, PREPARED_MARKER_CAPABILITY: true }));
            }
            if method == PEER_UNPREPARE_MEMBER {
                unprepared_p2_ext
                    .lock()
                    .push(payload["run_id"].as_str().unwrap_or_default().to_owned());
            }
            Ok(json!({ "ok": true }))
        },
        move |method, payload| {
            if method == CRAWL_START.name {
                if payload["settings"]
                    .get(PARTITION_MEMBER_START_MARKER)
                    .and_then(Value::as_bool)
                    == Some(true)
                {
                    *saw_marker_rpc.lock() = true;
                }
                let run_id = payload["run_id"].as_str().unwrap_or_default();
                if run_id.ends_with("-p1") {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "simulated phase 2 start failure",
                    ));
                }
            } else if method == RUN_ABORT.name {
                aborted_p2_rpc
                    .lock()
                    .push(payload["run_id"].as_str().unwrap_or_default().to_owned());
            }
            Ok(json!({ "ok": true }))
        },
    ));
    let _err_p2 = launch_partitions(
        &peer_p2,
        &crawl_id,
        &map,
        &params,
        BTreeMap::new(),
        "phase-two",
        true,
    )
    .await
    .expect_err("phase 2 failure must fail launch_partitions");
    assert!(
        *saw_marker.lock(),
        "Phase 2 crawl.start must include PARTITION_MEMBER_START_MARKER when worker advertises capability"
    );
    assert_eq!(
        aborted_p2.lock().as_slice(),
        &[slot_0.run_id.as_str().to_owned()],
        "Phase 2 failure must abort succeeded slot 0"
    );
    assert_eq!(
        unprepared_p2.lock().as_slice(),
        &[slot_1.run_id.as_str().to_owned()],
        "Phase 2 failure must unprepare failed slot 1"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies RegisterHandler persistence, created_at mismatch guard, and full UnregisterHandler memory + SQLite reclamation"
)]
async fn unregister_handler_reclaims_failed_start_memory_and_sqlite_and_protects_live_crawls() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_engine::user_store::UserStore;
    use goodfetch_engine::{PeerExtensionHandler as _, RunIndex};
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::TestEnv;

    use super::*;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let version = ProductVersion::parse("0.1.0").unwrap();
    let store_path = env.home().join("0.1").join(STORE.file());
    let user_store = UserStore::open(store_path.clone(), &STORE, None, Arc::clone(&owner));
    let crawl_id = RunId::parse("reclaim-crawl").unwrap();
    let part_id = RunId::parse("reclaim-crawl-p0").unwrap();
    let start_params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "https://alpha.test/1", "label": "page" }]
    }))
    .unwrap();
    let record = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: part_id.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        ),
        created_at: 12345,
        start_token: Some("attempt-tok-1".to_owned()),
        domain_keys: BTreeMap::from([("alpha.test".to_owned(), "alpha.test".to_owned())]),
        report_domain_bytes: None,
        start_params: Some(start_params),
        known_domains: BTreeSet::from(["alpha.test".to_owned()]),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    // Materialize the per-major directory and schema through `UserStore`,
    // then clear the row so `RegisterHandler` proves its own persistence.
    store::save_record(&user_store, record.clone())
        .await
        .unwrap();
    store::delete_record(&user_store, &crawl_id).await.unwrap();
    assert_eq!(
        store::load_record(&user_store, &crawl_id).await.unwrap(),
        None
    );

    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let state = Arc::new(State::new(CrawlRuntime::default()));
    state.bind_host(goodfetch_engine::GroupHostHandles::new(
        run_index,
        Clock::system(),
        goodfetch_engine::tasks::TaskStarter::clone(&owner),
        None,
        vec![user_store.clone()],
    ));

    let register = RegisterHandler(Arc::clone(&state));
    register
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(&record).unwrap(),
        )
        .await
        .unwrap();
    assert!(state.get_known(&crawl_id).is_some());
    assert!(state.get_start_params(&crawl_id).is_some());
    assert!(state.partition_of(&part_id).is_some());
    assert!(
        store::load_record(&user_store, &crawl_id)
            .await
            .unwrap()
            .is_some()
    );

    // Mismatched `expected_created_at` MUST NOT remove a different crawl.
    let unregister = UnregisterHandler(Arc::clone(&state));
    let wrong_ts = unregister
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(UnregisterCrawlRequest {
                crawl_id: crawl_id.clone(),
                expected_created_at: Some(99999),
                expected_start_token: Some("attempt-tok-1".to_owned()),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_ts.get("removed"), Some(&json!(false)));
    assert!(state.get_known(&crawl_id).is_some());

    // Same-ms `expected_created_at` with mismatched `expected_start_token`
    // MUST NOT remove a racing crawl either.
    let wrong_tok = unregister
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(UnregisterCrawlRequest {
                crawl_id: crawl_id.clone(),
                expected_created_at: Some(12345),
                expected_start_token: Some("attempt-tok-2".to_owned()),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_tok.get("removed"), Some(&json!(false)));
    assert!(state.get_known(&crawl_id).is_some());
    assert!(
        store::load_record(&user_store, &crawl_id)
            .await
            .unwrap()
            .is_some()
    );

    // Matching `expected_created_at` + `expected_start_token` at epoch 1
    // reclaims all in-memory state AND deletes the SQLite row.
    let right_ts = unregister
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(UnregisterCrawlRequest {
                crawl_id: crawl_id.clone(),
                expected_created_at: Some(12345),
                expected_start_token: Some("attempt-tok-1".to_owned()),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(right_ts.get("removed"), Some(&json!(true)));
    assert!(state.get_known(&crawl_id).is_none());
    assert!(state.get_start_params(&crawl_id).is_none());
    assert!(state.partition_of(&part_id).is_none());
    assert!(!state.registry.read().known_domains.contains_key(&crawl_id));
    assert!(!state.registry.read().domain_keys.contains_key(&part_id));
    assert_eq!(
        store::load_record(&user_store, &crawl_id).await.unwrap(),
        None,
        "failed-start SQLite row must be deleted by partition.unregister"
    );

    owner.stop().await;
}

#[test]
fn crawl_registry_sibling_maps_enforce_style_bounds() {
    use super::*;
    use crate::store::ActivatedHandoffKey;

    let state = Arc::new(State::new(CrawlRuntime::default()));

    // 1. `known` + `by_partition_run` + `live_maps` + `known_domains` stay bounded.
    for idx in 0..=(MAX_KNOWN_CRAWLS + 5) {
        let crawl_id = RunId::parse(&format!("bound-crawl-{idx}")).unwrap();
        let part_id = RunId::parse(&format!("bound-crawl-{idx}-p0")).unwrap();
        let map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: part_id.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        );
        state.cache_record(PartitionedCrawlRecord {
            crawl_id: crawl_id.clone(),
            map: map.clone(),
            created_at: i64::try_from(idx).unwrap(),
            start_token: None,
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::from([format!("d{idx}.test")]),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        });
        let _ = state.live_map_handle(&crawl_id, map);
    }
    {
        let reg = state.registry.read();
        assert!(
            reg.known.len() <= MAX_KNOWN_CRAWLS,
            "known exceeded MAX_KNOWN_CRAWLS: {}",
            reg.known.len()
        );
        assert!(
            reg.known_domains.len() <= MAX_KNOWN_CRAWLS,
            "known_domains exceeded MAX_KNOWN_CRAWLS: {}",
            reg.known_domains.len()
        );
        assert!(
            reg.live_maps.len() <= MAX_KNOWN_CRAWLS,
            "live_maps exceeded MAX_KNOWN_CRAWLS: {}",
            reg.live_maps.len()
        );
        assert!(
            !reg.known
                .contains_key(&RunId::parse("bound-crawl-0").unwrap()),
            "oldest inactive crawl must be evicted once MAX_KNOWN_CRAWLS is reached"
        );
    }

    // 2. Per-Partition caches (`run_folders`, `domain_keys`, `durability_policies`) stay bounded.
    for idx in 0..=(MAX_PARTITION_RUN_ENTRIES + 5) {
        let run_id = RunId::parse(&format!("part-bound-{idx}")).unwrap();
        state.set_run_folder(run_id.clone(), PathBuf::from(format!("/tmp/r-{idx}")));
        state.set_domain_keys(run_id.clone(), Arc::new(DomainKeys::default()));
        state.set_durability_policy(run_id, ForwardDurabilityPolicy::default());
    }
    {
        let reg = state.registry.read();
        assert!(reg.run_folders.len() <= MAX_PARTITION_RUN_ENTRIES);
        assert!(reg.domain_keys.len() <= MAX_PARTITION_RUN_ENTRIES);
        assert!(reg.durability_policies.len() <= MAX_PARTITION_RUN_ENTRIES);
    }

    // 3. Handoff history sets/maps (`acked_domains`, `activated_domains`, `outbound_handoffs`) stay bounded.
    for idx in 0..=(MAX_HANDOFF_HISTORY_ENTRIES + 5) {
        let key = ActivatedHandoffKey {
            target_run_id: RunId::parse("h-p0").unwrap(),
            from_member: "worker-a".to_owned(),
            from_partition: 1,
            domain_key: format!("dom-{idx}.test"),
            map_epoch: u64::try_from(idx + 1).unwrap(),
        };
        state.record_acked(key.clone());
        state.record_activated(key);
        state.set_outbound_handoff_phase(
            OutboundHandoffKey {
                source_run_id: RunId::parse("h-p1").unwrap(),
                to_run_id: RunId::parse("h-p0").unwrap(),
                domain_key: format!("dom-{idx}.test"),
                map_epoch: u64::try_from(idx + 1).unwrap(),
            },
            OutboundHandoffPhase::Completed,
        );
    }
    let oldest_key = ActivatedHandoffKey {
        target_run_id: RunId::parse("h-p0").unwrap(),
        from_member: "worker-a".to_owned(),
        from_partition: 1,
        domain_key: "dom-0.test".to_owned(),
        map_epoch: 1,
    };
    let newest_idx = MAX_HANDOFF_HISTORY_ENTRIES + 5;
    let newest_key = ActivatedHandoffKey {
        target_run_id: RunId::parse("h-p0").unwrap(),
        from_member: "worker-a".to_owned(),
        from_partition: 1,
        domain_key: format!("dom-{newest_idx}.test"),
        map_epoch: u64::try_from(newest_idx + 1).unwrap(),
    };
    assert!(!state.is_acked(&oldest_key));
    assert!(state.is_acked(&newest_key));
    assert!(!state.activated_from(&RunId::parse("h-p0").unwrap(), "dom-0.test", "worker-a", 1));
    assert!(state.activated_from(
        &RunId::parse("h-p0").unwrap(),
        &format!("dom-{newest_idx}.test"),
        "worker-a",
        u64::try_from(newest_idx + 1).unwrap(),
    ));
    assert!(
        state
            .outbound_handoff_phase(&OutboundHandoffKey {
                source_run_id: RunId::parse("h-p1").unwrap(),
                to_run_id: RunId::parse("h-p0").unwrap(),
                domain_key: "dom-0.test".to_owned(),
                map_epoch: 1,
            })
            .is_none()
    );
    assert!(
        state
            .outbound_handoff_phase(&OutboundHandoffKey {
                source_run_id: RunId::parse("h-p1").unwrap(),
                to_run_id: RunId::parse("h-p0").unwrap(),
                domain_key: format!("dom-{newest_idx}.test"),
                map_epoch: u64::try_from(newest_idx + 1).unwrap(),
            })
            .is_some()
    );
}

#[test]
fn opening_partition_drop_skips_interrupted_registry_without_double_panic() {
    use super::*;

    let state = Arc::new(State::new(CrawlRuntime::default()));
    let crawl_id = RunId::parse("unwind-crawl").unwrap();
    let part_id = RunId::parse("unwind-p0").unwrap();
    let map = PartitionMap::new(
        1,
        vec![PartitionSlot {
            partition: 0,
            member: "lead".to_owned(),
            run_id: part_id.clone(),
            peer_address: "lead:9671".to_owned(),
        }],
    );
    let ticket = StartTicket {
        sender: "lead".to_owned(),
        epoch: LeadEpoch::new(1),
        token: "unwind-tok".to_owned(),
    };
    state
        .insert_prepared(
            PreparedPartition {
                crawl_id,
                partition: 0,
                run_id: part_id.clone(),
                map,
                initial_seeds: Vec::new(),
                initial_held_domains: Vec::new(),
            },
            Some(ticket),
            None,
        )
        .unwrap();
    let (_, _, opening) = state.take_prepared(&part_id, Some("unwind-tok")).unwrap();

    let registry = Arc::clone(&state.registry);
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _guard = registry.write();
        panic!("simulated interrupted registry write");
    }));
    assert!(poisoned.is_err());

    // Dropping an unsettled `OpeningPartition` after the unified registry lock
    // was interrupted must not panic or read past the interrupted lock (ADR 0148).
    let drop_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drop(opening);
    }));
    assert!(drop_result.is_ok());
}

#[test]
fn domain_keys_for_prefers_explicit_and_cached_over_record_and_sync_preserves_cached() {
    use super::*;

    let state = Arc::new(State::new(CrawlRuntime::default()));
    let crawl_id = RunId::parse("dk-precedence").unwrap();
    let part_id = RunId::parse("dk-precedence-p0").unwrap();
    let slot = PartitionSlot {
        partition: 0,
        member: "lead".to_owned(),
        run_id: part_id.clone(),
        peer_address: "lead:9671".to_owned(),
    };
    let record_e1 = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(1, vec![slot.clone()]),
        created_at: 100,
        start_token: None,
        domain_keys: BTreeMap::from([("a.test".to_owned(), "group-a".to_owned())]),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    state.cache_record(record_e1.clone());

    let mut explicit_settings = Map::new();
    explicit_settings.insert(
        "crawl".to_owned(),
        json!({ "domain_keys": { "b.test": "group-b" } }),
    );
    let from_explicit = state.domain_keys_for(&record_e1, &part_id, &explicit_settings);
    assert_eq!(from_explicit.key("https://a.test/1"), "group-a");
    assert_eq!(from_explicit.key("https://b.test/1"), "group-b");

    // Subsequent empty-settings lookup (e.g. `register_resume_context_observer`)
    // must preserve the cached explicit override even though `record.domain_keys`
    // is non-empty.
    let from_cached = state.domain_keys_for(&record_e1, &part_id, &Map::new());
    assert_eq!(from_cached.key("https://a.test/1"), "group-a");
    assert_eq!(
        from_cached.key("https://b.test/1"),
        "group-b",
        "empty-settings lookup must not clobber cached explicit domain_keys with record.domain_keys"
    );

    // Map refresh via `cache_record` (`sync_registry_indexes`) must not
    // overwrite cached per-run domain_keys either.
    let record_e2 = PartitionedCrawlRecord {
        map: PartitionMap::new(2, vec![slot]),
        ..record_e1
    };
    state.cache_record(record_e2.clone());
    let after_sync = state.domain_keys_for(&record_e2, &part_id, &Map::new());
    assert_eq!(
        after_sync.key("https://b.test/1"),
        "group-b",
        "sync_registry_indexes must preserve cached per-run domain_keys"
    );
}

pub(super) fn build_coordinator_test_engine(
    env: &goodfetch_test_support::TestEnv,
    runtime: &super::CrawlRuntime,
    state: &Arc<super::State>,
    peer: Arc<dyn super::GroupPeer>,
    clock: super::Clock,
    seed: u64,
) -> (goodfetch_engine::Engine, goodfetch_engine::Dependencies) {
    use std::collections::BTreeMap;

    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::{Channel, Composition, Contribution, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    let test_contribution = Contribution::new("goodfetch-partitioned-crawl-test")
        .with_user_store(&super::STORE)
        .with_group_membership_hook(Arc::new(super::PartitionMembershipHook(Arc::clone(state))))
        .with_run_state_tables(super::RUN_STATE_TABLES);

    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(goodfetch_crawl::url_of))
        .with(goodfetch_crawl::contribution_with(runtime))
        .with(super::with_partition_guards(test_contribution, state));

    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .unwrap()
        .with_group_peer(peer);
    let dependencies = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock,
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };
    (engine, dependencies)
}

async fn assert_resumed_budget(state: &Arc<super::State>, id: &super::RunId, bytes: u64) {
    let committed = crate::store::load_record(&state.bound_store().unwrap(), id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(committed.report_domain_bytes, Some(bytes));
    assert_eq!(state.get_known(id), Some(committed));
}

async fn assert_reopened_budget(env: &goodfetch_test_support::TestEnv, id: &str, bytes: u64) {
    let (owner, store) = super::handoff_tests::inline_store_at(
        env.home().join("0.1").join(crate::store::STORE.file()),
    );
    let reopened = crate::store::load_record(&store, &super::RunId::parse(id).unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reopened.report_domain_bytes, Some(bytes));
    owner.stop().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "drives a real Engine with run.resume guard and context observer to prove single-forwarder dedup and prior-forwarder cancellation"
)]
async fn run_resume_guard_caches_settings_without_spawning_duplicate_forwarder_and_attach_cancels_prior()
 {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_sink::Sinks;
    use goodfetch_test_support::TestEnv;

    use super::handoff_tests::{ScriptedPeer, connect_and_hello, send_rpc};
    use super::*;

    let env = TestEnv::new();
    let site = MemorySite::new(|_url: &goodfetch_frontier::Url| {
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime.clone()));
    register_resume_context_observer(&state);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "lead",
        |_, _| Ok(json!({ "ok": true })),
        |_, _| Ok(json!({ "ok": true })),
    ));
    let (engine, dependencies) =
        build_coordinator_test_engine(&env, &runtime, &state, peer, Clock::system(), 71);
    let (network, dialer) = transport::in_memory();

    let state_driver = Arc::clone(&state);
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;

        // 1. `run.resume` on a registered but non-existent Partition Run:
        // guard caches settings, MUST NOT spawn a forwarder before driver runs.
        let missing_crawl = RunId::parse("resume-missing").unwrap();
        let missing_part = RunId::parse("resume-missing-p0").unwrap();
        let missing_record = PartitionedCrawlRecord {
            crawl_id: missing_crawl,
            map: PartitionMap::new(
                1,
                vec![PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: missing_part.clone(),
                    peer_address: "lead:9671".to_owned(),
                }],
            ),
            created_at: 100,
            start_token: None,
            domain_keys: BTreeMap::from([("base.test".to_owned(), "base-group".to_owned())]),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };
        state_driver.cache_record(missing_record.clone());

        let missing_resp = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "run.resume",
            json!({
                "run_id": missing_part.as_str(),
                "settings": {
                    "crawl": { "domain_keys": { "sub.example.test": "custom-key" } },
                    "run_state": { "durability": "off" }
                }
            }),
        )
        .await;
        assert!(
            missing_resp.get("error").is_some(),
            "resuming missing run must fail: {missing_resp}"
        );
        assert!(
            !state_driver
                .registry
                .read()
                .active_forwarders
                .contains_key(&missing_part),
            "build_run_ops_guard must NOT spawn a forwarder before the resume driver runs"
        );
        assert_eq!(
            state_driver
                .domain_keys_for(&missing_record, &missing_part, &Map::new())
                .key("https://sub.example.test/x"),
            "custom-key",
            "build_run_ops_guard must cache explicit domain_keys for context_observer"
        );
        assert!(
            !state_driver
                .registry
                .read()
                .durability_policies
                .contains_key(&missing_part),
            "refused run.resume must NOT cache durability from raw JSON before engine resolution"
        );

        // 2. Start a real Partition Run, pause it, then resume it:
        // `register_resume_context_observer` spawns once and `attach_forwarder`
        // cancels the prior forwarder handle cleanly.
        let live_crawl = RunId::parse("resume-live").unwrap();
        let live_part = RunId::parse("resume-live-p0").unwrap();
        let live_map = PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: live_part.clone(),
                peer_address: "lead:9671".to_owned(),
            }],
        );
        let live_record = PartitionedCrawlRecord {
            crawl_id: live_crawl.clone(),
            map: live_map.clone(),
            created_at: 200,
            start_token: None,
            domain_keys: BTreeMap::from([("stay.test".to_owned(), "stay-group".to_owned())]),
            report_domain_bytes: Some(0),
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };
        state_driver.cache_record(live_record.clone());
        super::handoff_tests::persist_record(&state_driver, &live_crawl)
            .await
            .unwrap();
        state_driver
            .insert_prepared(
                PreparedPartition {
                    crawl_id: live_crawl,
                    partition: 0,
                    run_id: live_part.clone(),
                    map: live_map,
                    initial_seeds: vec![
                        serde_json::from_value(
                            json!({ "url": "https://stay.test/1", "label": "page" }),
                        )
                        .unwrap(),
                    ],
                    initial_held_domains: vec!["stay.test".to_owned()],
                },
                None,
                None,
            )
            .unwrap();

        let start = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "crawl.start",
            json!({
                "run_id": live_part.as_str(),
                "detached": true,
                "seeds": [{ "url": "https://stay.test/1", "label": "page" }],
                "extraction": { "formats": { "text": true } },
                "settings": {
                    "crawl": { "scope": { "strategy": "all" } },
                    "network": {
                        "resolve": goodfetch_memory_site::resolve(["stay.test"])
                    },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 1, "delay": 0 }
                    }
                }
            }),
        )
        .await;
        assert!(start.get("result").is_some(), "crawl.start failed: {start}");

        let first_handle = state_driver
            .registry
            .read()
            .active_forwarders
            .get(&live_part)
            .cloned()
            .expect("start_prepared_partition must attach initial forwarder");
        assert!(!first_handle.is_finished());
        let rejected = send_rpc(
            &mut writer, &mut lines, "busy", "run.resume",
            json!({"run_id":live_part, "settings":{"crawl":{"forwarding":{"max_report_domain_bytes":99}}}}),
        ).await;
        assert_eq!(
            rejected["error"]["data"]["code"], "run_in_use",
            "{rejected}"
        );
        assert_resumed_budget(&state_driver, &live_record.crawl_id, 0).await;

        let pause = send_rpc(
            &mut writer,
            &mut lines,
            "4",
            "run.pause",
            json!({ "run_id": live_part.as_str() }),
        )
        .await;
        assert!(pause.get("result").is_some(), "run.pause failed: {pause}");

        let resume = send_rpc(
            &mut writer,
            &mut lines,
            "5",
            "run.resume",
            json!({
                "run_id": live_part.as_str(),
                "project": {
                    "path": "/project/configuration.toml",
                    "settings": {"crawl":{"forwarding":{"max_report_domain_bytes":17}}}
                },
                "settings": {
                    "crawl": { "domain_keys": { "extra.test": "extra-group" } },
                    "run_state": { "durability": "off", "batch": { "sync": "each" } }
                }
            }),
        )
        .await;
        assert!(
            resume.get("result").is_some(),
            "run.resume failed: {resume}"
        );

        assert_resumed_budget(&state_driver, &live_record.crawl_id, 17).await;
        // Prior forwarder MUST have been cancelled by `attach_forwarder` on resume.
        tokio::time::timeout(Duration::from_secs(2), async {
            while !first_handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("prior forwarder handle must exit after attach_forwarder cancels it on resume");

        let second_handle = state_driver
            .registry
            .read()
            .active_forwarders
            .get(&live_part)
            .cloned()
            .expect("resumed partition must have one active forwarder");
        assert!(
            !Arc::ptr_eq(&first_handle, &second_handle),
            "resume must replace the initial forwarder with a fresh handle"
        );
        assert!(
            !second_handle.is_finished(),
            "replacement forwarder must stay running"
        );
        assert_eq!(
            state_driver
                .domain_keys_for(&live_record, &live_part, &Map::new())
                .key("https://extra.test/p"),
            "extra-group",
            "resumed partition must keep explicit domain_keys override"
        );
        let resumed_policy = state_driver
            .registry
            .read()
            .durability_policies
            .get(&live_part)
            .copied()
            .expect("accepted standalone run.resume must cache resolved durability policy");
        assert!(
            resumed_policy.persist_pending && resumed_policy.sync_writes,
            "standalone run.resume must honor explicit run_state.batch.sync: each over durability: off"
        );
        assert_eq!(resumed_policy.report_domain_bytes, 17);

        let aborted = send_rpc(
            &mut writer,
            &mut lines,
            "6",
            "run.abort",
            json!({ "run_id": live_part.as_str() }),
        )
        .await;
        assert!(
            aborted.get("result").is_some(),
            "run.abort failed: {aborted}"
        );
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    assert_reopened_budget(&env, "resume-live", 17).await;
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::too_many_lines,
    reason = "drives real Engine crawl.start to prove unregister_failed_start honors remove_crawl_metadata == false, register merges before save, and same-ms attempts emit distinct start_tokens"
)]
async fn unregister_failed_start_honors_guard_preserves_rebalanced_sqlite_and_mints_distinct_tokens()
 {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_protocol::group::MemberRoute;
    use goodfetch_sink::Sinks;
    use goodfetch_test_support::TestEnv;
    use rusqlite::{Connection, OptionalExtension as _};

    use super::handoff_tests::{ScriptedPeer, connect_and_hello, send_rpc};
    use super::*;

    let env = TestEnv::new();
    let store_path = env.home().join("0.1").join(STORE.file());
    let site = MemorySite::new(|_url: &goodfetch_frontier::Url| {
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime.clone()));

    let unregister_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
    let unregister_for_lead = Arc::clone(&unregister_payloads);
    let state_for_ext = Arc::clone(&state);
    let store_path_for_ext = store_path.clone();

    let read_sqlite_record = |path: &Path, id: &str| -> Option<PartitionedCrawlRecord> {
        let conn = Connection::open(path).ok()?;
        let raw: Option<String> = conn
            .query_row(
                "SELECT record_json FROM partitioned_crawls WHERE crawl_id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str(&s).ok())
    };

    let peer: Arc<dyn GroupPeer> = Arc::new(
        ScriptedPeer::with_lead(
            "lead",
            move |method, payload| {
                if method == PEER_PREPARE_MEMBER {
                    let crawl_id_str = payload["crawl_id"].as_str().unwrap_or_default();
                    let run_id_str = payload["run_id"].as_str().unwrap_or_default();
                    if crawl_id_str == "scaleup-race" && run_id_str.ends_with("-p0") {
                        // Simulate concurrent scale-up bumping map_epoch 1 -> 2 in both
                        // memory and SQLite before Phase 1 fails.
                        let crawl_id = RunId::parse("scaleup-race").unwrap();
                        let mut current = state_for_ext.get_known(&crawl_id).unwrap();
                        current.map.map_epoch = 2;
                        let updated = state_for_ext.cache_record(current);
                        if let Ok(conn) = Connection::open(&store_path_for_ext)
                        {
                            let json = serde_json::to_string(&updated).unwrap();
                            let _ = conn.execute(
                                "UPDATE partitioned_crawls SET record_json = ?1 WHERE crawl_id = ?2",
                                (json, crawl_id.as_str()),
                            );
                        }
                    }
                    return Err(CallError::new(
                        &RUN_BUSY,
                        "simulated prepare failure",
                        &RunDetails {
                            run_id: RunId::parse(run_id_str).unwrap(),
                            path: None,
                        },
                    ));
                }
                Ok(json!({ "ok": true }))
            },
            move |method, payload| {
                if method == PEER_UNREGISTER {
                    unregister_for_lead.lock().push(payload.clone());
                }
                if method == PEER_REGISTER {
                    return Ok(json!({ "ok": true, "existed": false }));
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        )
        .with_eligible(vec![
            MemberRoute {
                member: "lead".to_owned(),
                peer_address: "lead:9671".to_owned(),
                advertise_url: None,
            },
            MemberRoute {
                member: "worker-a".to_owned(),
                peer_address: "worker-a:9671".to_owned(),
                advertise_url: None,
            },
        ]),
    );

    let fixed_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(50);
    let (engine, dependencies) =
        build_coordinator_test_engine(&env, &runtime, &state, peer, Clock::paused(fixed_wall), 72);
    let (network, dialer) = transport::in_memory();

    let state_driver = Arc::clone(&state);
    let store_path_driver = store_path.clone();
    let unregister_driver = Arc::clone(&unregister_payloads);
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;

        // 1. Concurrent scale-up bumped `scaleup-race` to map_epoch 2 before
        //    Phase 1 failed: `unregister_failed_start` MUST honor
        //    `remove_crawl_metadata == false`, preserve SQLite row at epoch 2,
        //    and NOT emit `partition.unregister`.
        let resp1 = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "crawl.start",
            json!({
                "run_id": "scaleup-race",
                "partitions": 2,
                "seeds": [{ "url": "https://alpha.test/1", "label": "page" }],
                "extraction": { "formats": { "text": true } }
            }),
        )
        .await;
        assert!(
            resp1.get("error").is_some(),
            "expected failed start: {resp1}"
        );
        let scaleup_id = RunId::parse("scaleup-race").unwrap();
        assert_eq!(
            state_driver.get_known(&scaleup_id).map(|r| r.map.map_epoch),
            Some(2),
            "in-memory rebalanced epoch=2 record must remain intact"
        );
        let persisted = read_sqlite_record(&store_path_driver, "scaleup-race")
            .expect("SQLite epoch=2 row must NOT be wiped by failed-start unregister");
        assert_eq!(persisted.map.map_epoch, 2);
        assert!(
            unregister_driver.lock().is_empty(),
            "must not broadcast partition.unregister when local guard did not match"
        );

        // 2. Registering an already-known higher-epoch crawl must merge via
        //    `cache_record` BEFORE `store::save_record` so SQLite is never
        //    downgraded to epoch 1.
        let resp_existing = send_rpc(
            &mut writer,
            &mut lines,
            "3",
            "crawl.start",
            json!({
                "run_id": "scaleup-race",
                "partitions": 2,
                "seeds": [{ "url": "https://alpha.test/2", "label": "page" }],
                "extraction": { "formats": { "text": true } }
            }),
        )
        .await;
        assert!(resp_existing.get("error").is_some());
        let still_epoch2 = read_sqlite_record(&store_path_driver, "scaleup-race")
            .expect("existing epoch=2 row must stay in SQLite");
        assert_eq!(
            still_epoch2.map.map_epoch, 2,
            "register_partitioned_record must merge before save_record, never clobbering epoch=2"
        );

        // 3. Two genuine failed starts within the SAME wall millisecond must
        //    each delete their SQLite row and emit distinct non-empty
        //    `expected_start_token` values.
        for (req_id, crawl_name) in [("4", "genuine-fail-1"), ("5", "genuine-fail-2")] {
            let resp = send_rpc(
                &mut writer,
                &mut lines,
                req_id,
                "crawl.start",
                json!({
                    "run_id": crawl_name,
                    "partitions": 2,
                    "seeds": [{ "url": "https://alpha.test/1", "label": "page" }],
                    "extraction": { "formats": { "text": true } }
                }),
            )
            .await;
            assert!(resp.get("error").is_some(), "expected failed start: {resp}");
            let cid = RunId::parse(crawl_name).unwrap();
            assert!(state_driver.get_known(&cid).is_none());
            assert!(read_sqlite_record(&store_path_driver, crawl_name).is_none());
        }
        let unregs = unregister_driver.lock().clone();
        assert_eq!(
            unregs.len(),
            2,
            "expected two unregister payloads: {unregs:?}"
        );
        let tok1 = unregs[0]
            .get("expected_start_token")
            .and_then(Value::as_str)
            .expect("first failed start must carry expected_start_token");
        let tok2 = unregs[1]
            .get("expected_start_token")
            .and_then(Value::as_str)
            .expect("second failed start must carry expected_start_token");
        assert_ne!(tok1, "");
        assert_ne!(
            tok1, tok2,
            "two same-ms crawl.start attempts must mint distinct start_tokens"
        );
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::too_many_lines,
    reason = "verifies apply_published_map wall timestamp, every protected eviction class, expired-prepared sweep, no forced victim fallback, and live-forwarder preservation"
)]
async fn eviction_protects_active_crawls_stamps_wall_created_at_and_never_cancels_live_forwarders()
{
    use goodfetch_engine::PeerExtensionHandler as _;
    use goodfetch_engine::RunIndex;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::TestEnv;

    use super::handoff::PublishMapHandler;
    use super::handoff_tests::idle_forwarder;
    use super::*;
    use crate::handoff::{DomainMove, PublishMapRequest};
    use crate::store::PendingRebalance;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let version = ProductVersion::parse("0.1.0").unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let base_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(500);
    let paused_clock = Clock::paused(base_wall);
    let run_index = RunIndex::of(
        env.home().join("0.1").join("run-index.sqlite"),
        &version,
        None,
        Arc::clone(&owner),
    );
    let store = UserStore::open(
        env.home().join("0.1").join(STORE.file()),
        &STORE,
        None,
        Arc::clone(&owner),
    );
    state.bind_host(goodfetch_engine::GroupHostHandles::new(
        run_index,
        paused_clock,
        goodfetch_engine::tasks::TaskStarter::clone(&owner),
        None,
        vec![store],
    ));

    let make_slot = |crawl_name: &str, part: u32, member: &str| PartitionSlot {
        partition: part,
        member: member.to_owned(),
        run_id: RunId::parse(&format!("{crawl_name}-p{part}")).unwrap(),
        peer_address: format!("{member}:9671"),
    };
    let make_record = |crawl_name: &str, created_at: i64| -> PartitionedCrawlRecord {
        let crawl_id = RunId::parse(crawl_name).unwrap();
        let slot0 = make_slot(crawl_name, 0, "lead");
        let slot1 = make_slot(crawl_name, 1, "worker-a");
        PartitionedCrawlRecord {
            crawl_id,
            map: PartitionMap::new(1, vec![slot0, slot1]),
            created_at,
            start_token: None,
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        }
    };

    // 1. Insert crawl with expired `prepared` first (at t=0), then advance past PREPARED_TTL.
    let expired_prep_rec = make_record("evict-expired-prep", 10);
    state.cache_record(expired_prep_rec.clone());
    state
        .insert_prepared(
            PreparedPartition {
                crawl_id: expired_prep_rec.crawl_id.clone(),
                partition: 0,
                run_id: expired_prep_rec.map.slots[0].run_id.clone(),
                map: expired_prep_rec.map.clone(),
                initial_seeds: Vec::new(),
                initial_held_domains: Vec::new(),
            },
            None,
            None,
        )
        .unwrap();
    tokio::time::advance(PREPARED_TTL + Duration::from_secs(1)).await;

    // 2. Insert oldest protected crawls (created_at = 1..=7) covering every protection class.
    // 2a: unexpired `prepared`
    let prep_rec = make_record("prot-prepared", 1);
    state.cache_record(prep_rec.clone());
    state
        .insert_prepared(
            PreparedPartition {
                crawl_id: prep_rec.crawl_id.clone(),
                partition: 0,
                run_id: prep_rec.map.slots[0].run_id.clone(),
                map: prep_rec.map.clone(),
                initial_seeds: Vec::new(),
                initial_held_domains: Vec::new(),
            },
            None,
            None,
        )
        .unwrap();

    // 2b: active live forwarder (keep cancel_rx alive!)
    let fwd_rec = make_record("prot-forwarder", 2);
    state.cache_record(fwd_rec.clone());
    let (live_fwd, live_fwd_cancel_rx) = idle_forwarder(
        fwd_rec.crawl_id.clone(),
        fwd_rec.map.slots[0].run_id.clone(),
    );
    assert_eq!(live_fwd.crawl_id(), &fwd_rec.crawl_id);
    state
        .registry
        .write()
        .active_forwarders
        .insert(fwd_rec.map.slots[0].run_id.clone(), Arc::clone(&live_fwd));

    // 2c: active reconciler
    let recon_rec = make_record("prot-reconciler", 3);
    state.cache_record(recon_rec.clone());
    let _recon_rx = state.ensure_reconciler_channel(&recon_rec.crawl_id);

    // 2d: held live_map (strong_count > 1)
    let live_map_rec = make_record("prot-livemap", 4);
    state.cache_record(live_map_rec.clone());
    let _held_live_map = state.live_map_handle(&live_map_rec.crawl_id, live_map_rec.map.clone());

    // 2e: pending_added_handoffs
    let added_rec = make_record("prot-added-handoff", 5);
    state.cache_record(added_rec.clone());
    state.cache_rebalance(
        &added_rec.crawl_id,
        PendingRebalance {
            deferred: BTreeSet::new(),
            publication: None,
            domains: vec![DomainMove {
                domain_key: "alpha.test".to_owned(),
                from_partition: 0,
                from_member: "lead".to_owned(),
                from_run_id: added_rec.map.slots[0].run_id.clone(),
                to_partition: 1,
                to_member: "worker-a".to_owned(),
                to_run_id: added_rec.map.slots[1].run_id.clone(),
                to_peer_address: "worker-a:9671".to_owned(),
                map_epoch: 2,
            }],
        },
    );

    // 2f: pending_ended_owner_handoffs
    let ended_rec = make_record("prot-ended-handoff", 6);
    state.cache_record(ended_rec.clone());
    state.set_pending_ended_owner_handoff(
        ended_rec.crawl_id.clone(),
        "beta.test".to_owned(),
        ended_rec.map.slots[0].clone(),
        ended_rec.map.slots[1].clone(),
        2,
    );

    // 2g: non-Completed outbound_handoffs
    let outbound_rec = make_record("prot-outbound-handoff", 7);
    state.cache_record(outbound_rec.clone());
    state.set_outbound_handoff_phase(
        OutboundHandoffKey {
            source_run_id: outbound_rec.map.slots[0].run_id.clone(),
            to_run_id: outbound_rec.map.slots[1].run_id.clone(),
            domain_key: "gamma.test".to_owned(),
            map_epoch: 2,
        },
        OutboundHandoffPhase::PendingActivate {
            had_refetch_stops: false,
            cleanup: SourceCleanup::Live,
            transferred_areas: Vec::new(),
        },
    );

    // 3. Insert an old evictable crawl with Completed outbound_handoffs + a FINISHED forwarder.
    let evict_completed_rec = make_record("evict-completed", 8);
    state.cache_record(evict_completed_rec.clone());
    state.set_outbound_handoff_phase(
        OutboundHandoffKey {
            source_run_id: evict_completed_rec.map.slots[0].run_id.clone(),
            to_run_id: evict_completed_rec.map.slots[1].run_id.clone(),
            domain_key: "done.test".to_owned(),
            map_epoch: 2,
        },
        OutboundHandoffPhase::Completed,
    );
    let (finished_fwd, finished_fwd_rx) = idle_forwarder(
        evict_completed_rec.crawl_id.clone(),
        evict_completed_rec.map.slots[0].run_id.clone(),
    );
    drop(finished_fwd_rx);
    assert!(finished_fwd.is_finished());
    state.registry.write().active_forwarders.insert(
        evict_completed_rec.map.slots[0].run_id.clone(),
        finished_fwd,
    );

    // 4. Publish an unknown crawl via PublishMapHandler: MUST stamp wall `created_at` (not 0)
    //    so it does NOT look oldest under eviction!
    let published_id = RunId::parse("published-fresh").unwrap();
    let published_map = PartitionMap::new(2, vec![make_slot("published-fresh", 0, "lead")]);
    let publish = PublishMapHandler(Arc::clone(&state));
    publish
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PublishMapRequest {
                crawl_id: published_id.clone(),
                map: published_map,
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let expected_wall_ms = epoch_millis(paused_clock.wall());
    let published_rec = state.get_known(&published_id).unwrap();
    assert_eq!(
        published_rec.created_at, expected_wall_ms,
        "apply_published_map must stamp wall created_at instead of 0"
    );
    assert!(published_rec.created_at > 10_000);

    // 5. Fill past MAX_KNOWN_CRAWLS with inactive filler crawls (created_at = 100..),
    //    plus an unknown `apply_published_map` once full to verify both eviction paths.
    for idx in 0..(MAX_KNOWN_CRAWLS + 10) {
        let filler = make_record(&format!("filler-{idx}"), 100 + i64::try_from(idx).unwrap());
        state.cache_record(filler);
    }
    let published_while_full = RunId::parse("published-while-full").unwrap();
    state
        .apply_published_map(
            &published_while_full,
            PartitionMap::new(2, vec![make_slot("published-while-full", 0, "lead")]),
            None,
        )
        .await
        .unwrap();
    assert!(state.get_known(&published_while_full).is_some());

    // All 7 protected crawls + the freshly published crawl MUST survive!
    for protected_id in [
        &prep_rec.crawl_id,
        &fwd_rec.crawl_id,
        &recon_rec.crawl_id,
        &live_map_rec.crawl_id,
        &added_rec.crawl_id,
        &ended_rec.crawl_id,
        &outbound_rec.crawl_id,
        &published_id,
    ] {
        assert!(
            state.get_known(protected_id).is_some(),
            "protected/fresh crawl `{protected_id}` must survive eviction"
        );
    }
    assert!(
        state
            .registry
            .read()
            .prepared
            .contains_key(&prep_rec.map.slots[0].run_id),
        "unexpired prepared entry must remain intact"
    );
    assert_eq!(
        *live_fwd_cancel_rx.borrow(),
        forwarder::ForwarderStop::Running,
        "live forwarder must NEVER be cancelled on cache eviction"
    );
    assert!(
        state
            .registry
            .read()
            .active_forwarders
            .contains_key(&fwd_rec.map.slots[0].run_id),
        "live forwarder must remain registered"
    );

    // Old evictable crawls (completed outbound + finished forwarder, and expired prepared) MUST be evicted,
    // and the finished forwarder must be pruned.
    assert!(
        state.get_known(&evict_completed_rec.crawl_id).is_none(),
        "inactive crawl with only Completed outbound_handoffs + finished forwarder must be evicted"
    );
    assert!(
        !state
            .registry
            .read()
            .active_forwarders
            .contains_key(&evict_completed_rec.map.slots[0].run_id),
        "finished forwarder for evicted crawl must be pruned"
    );
    assert!(
        state.get_known(&expired_prep_rec.crawl_id).is_none(),
        "crawl whose prepared entry expired past PREPARED_TTL must be swept and evicted"
    );

    // 6. When EVERY known crawl is protected, eviction MUST NOT force-evict a protected victim
    //    or cancel a live forwarder.
    let all_protected_state = Arc::new(State::new(CrawlRuntime::default()));
    let mut held_maps = Vec::with_capacity(MAX_KNOWN_CRAWLS);
    let oldest_protected = make_record("all-prot-0", 1);
    all_protected_state.cache_record(oldest_protected.clone());
    let (oldest_fwd, oldest_fwd_cancel_rx) = idle_forwarder(
        oldest_protected.crawl_id.clone(),
        oldest_protected.map.slots[0].run_id.clone(),
    );
    all_protected_state
        .registry
        .write()
        .active_forwarders
        .insert(oldest_protected.map.slots[0].run_id.clone(), oldest_fwd);
    for idx in 1..MAX_KNOWN_CRAWLS {
        let rec = make_record(&format!("all-prot-{idx}"), 1 + i64::try_from(idx).unwrap());
        all_protected_state.cache_record(rec.clone());
        held_maps.push(all_protected_state.live_map_handle(&rec.crawl_id, rec.map));
    }
    // Insert one more crawl when all MAX_KNOWN_CRAWLS entries are protected.
    all_protected_state.cache_record(make_record("all-prot-overflow", 99_999));
    assert!(
        all_protected_state
            .get_known(&oldest_protected.crawl_id)
            .is_some(),
        "all-protected registry must NOT force-evict oldest protected crawl"
    );
    assert_eq!(
        *oldest_fwd_cancel_rx.borrow(),
        forwarder::ForwarderStop::Running,
        "all-protected registry must NOT cancel live forwarder"
    );
    drop(held_maps);
    drop(live_fwd_cancel_rx);
    owner.stop().await;
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::too_many_lines,
    reason = "drives a real Engine with paused Clock across hydrated, cold-worker, historical, archived, take_prepared, remove_prepared, and remove_crawl paths for pending_partition_starts"
)]
async fn pending_partition_starts_scopes_fail_closed_guard_to_fresh_local_starts_with_ttl() {
    use goodfetch_engine::PeerExtensionHandler as _;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_protocol::run::RunUsage;
    use goodfetch_sink::Sinks;
    use goodfetch_test_support::TestEnv;

    use super::handoff::ArchivePartitionHandler;
    use super::handoff_tests::{ScriptedPeer, connect_and_hello, inline_store_at, send_rpc};
    use super::*;
    use crate::handoff::ArchivePartitionRequest;
    use crate::store::ArchivedPartition;

    let env = TestEnv::new();
    let store_path = env.home().join("0.1").join(STORE.file());

    let make_slot = |crawl_name: &str, part: u32, member: &str| PartitionSlot {
        partition: part,
        member: member.to_owned(),
        run_id: RunId::parse(&format!("{crawl_name}-p{part}")).unwrap(),
        peer_address: format!("{member}:9671"),
    };
    let make_record = |crawl_name: &str,
                       map_epoch: u64,
                       created_at: i64,
                       start_token: Option<&str>,
                       slots: Vec<PartitionSlot>,
                       departed: Vec<ArchivedPartition>|
     -> PartitionedCrawlRecord {
        PartitionedCrawlRecord {
            crawl_id: RunId::parse(crawl_name).unwrap(),
            map: PartitionMap::new(map_epoch, slots),
            created_at,
            start_token: start_token.map(str::to_owned),
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed,
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        }
    };

    // Pre-populate `partitioned-crawls.sqlite` with a historical crawl so the
    // Engine genuinely hydrates it from disk on its first `crawl.start`.
    let hydrated_local = make_slot("hydrated-crawl", 0, "worker-a");
    let hydrated_remote = make_slot("hydrated-crawl", 1, "lead");
    let hydrated_record = make_record(
        "hydrated-crawl",
        1,
        10,
        Some("hydrated-tok"),
        vec![hydrated_local.clone(), hydrated_remote.clone()],
        Vec::new(),
    );
    let (seed_owner, user_store) = inline_store_at(store_path);
    store::save_record(&user_store, hydrated_record)
        .await
        .unwrap();

    let site = MemorySite::new(|_url: &goodfetch_frontier::Url| {
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime.clone()));
    state.bind_store(user_store);
    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
        "worker-a",
        |_, _| Ok(json!({ "ok": true })),
        |_, _| Ok(json!({ "ok": true })),
    ));
    let fixed_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
    let (engine, dependencies) = build_coordinator_test_engine(
        &env,
        &runtime,
        &state,
        Arc::clone(&peer),
        Clock::paused(fixed_wall),
        73,
    );
    let (network, dialer) = transport::in_memory();

    // Cold-worker registration BEFORE any `CallContext` has warmed `state.peer()`.
    assert!(
        state.peer().is_none(),
        "worker state must start cold (peer == None) before first CallContext"
    );
    let cold_remote = make_slot("cold-fresh", 0, "lead");
    let cold_local = make_slot("cold-fresh", 1, "worker-a");
    let cold_record = make_record(
        "cold-fresh",
        1,
        100,
        Some("cold-tok"),
        vec![cold_remote.clone(), cold_local.clone()],
        Vec::new(),
    );
    let reg_handler = RegisterHandler(Arc::clone(&state));
    let prep_handler = PrepareMemberHandler(Arc::clone(&state));
    let unprep_handler = UnprepareMemberHandler(Arc::clone(&state));
    let unreg_handler = UnregisterHandler(Arc::clone(&state));
    let archive_handler = ArchivePartitionHandler(Arc::clone(&state));

    reg_handler
        .handle(
            test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
            serde_json::to_value(&cold_record).unwrap(),
        )
        .await
        .unwrap();
    prep_handler
        .handle(
            test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
            serde_json::to_value(PreparedPartition {
                crawl_id: cold_record.crawl_id.clone(),
                partition: 1,
                run_id: cold_local.run_id.clone(),
                map: cold_record.map.clone(),
                initial_seeds: Vec::new(),
                initial_held_domains: Vec::new(),
            })
            .unwrap(),
        )
        .await
        .unwrap();

    // Advance past `PREPARED_TTL` (60s) while remaining inside `2 * PREPARED_TTL` (120s).
    seed_owner.stop().await;
    tokio::time::advance(PREPARED_TTL + Duration::from_secs(1)).await;

    let state_driver = Arc::clone(&state);
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        let mut next_id = 2_u64;
        let mut start_plain = |run_id: &str| {
            let id = next_id.to_string();
            next_id += 1;
            (
                id,
                json!({
                    "run_id": run_id,
                    "detached": true,
                    "seeds": [{ "url": "https://stay.test/1", "label": "page" }],
                    "extraction": { "formats": { "text": true } },
                    "settings": {
                        "crawl": { "scope": { "strategy": "all" } },
                        "network": {
                            "resolve": goodfetch_memory_site::resolve(["stay.test"])
                        },
                        "politeness": {
                            "sharing": "run",
                            "domain": { "concurrency": 1, "delay": 0 }
                        }
                    }
                }),
            )
        };

        // 1. Hydrated local & remote partition IDs MUST NOT trigger `RUN_BUSY`.
        for part_id in [
            hydrated_local.run_id.as_str(),
            hydrated_remote.run_id.as_str(),
        ] {
            let (req_id, payload) = start_plain(part_id);
            let resp = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
            assert!(
                resp.get("result").is_some(),
                "hydrated partition ID `{part_id}` must not trigger RUN_BUSY: {resp}"
            );
            let _ = send_rpc(
                &mut writer,
                &mut lines,
                &format!("{req_id}a"),
                "run.abort",
                json!({ "run_id": part_id }),
            )
            .await;
        }
        assert!(
            state_driver.partition_of(&hydrated_local.run_id).is_some(),
            "hydrated crawl must actually be loaded in registry.known/by_partition_run"
        );
        assert!(
            state_driver.peer().is_some(),
            "first CallContext must have warmed state.peer()"
        );

        // Re-registering colliding `crawl_id` with a different created_at/start_token
        // must NOT arm pending_partition_starts for the existing hydrated crawl.
        let colliding_hydrated = make_record(
            "hydrated-crawl",
            1,
            9_999,
            Some("new-colliding-tok"),
            vec![make_slot("hydrated-crawl", 2, "worker-a")],
            Vec::new(),
        );
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&colliding_hydrated).unwrap(),
            )
            .await
            .unwrap();
        let (req_id, payload) = start_plain("hydrated-crawl-p2");
        let resp = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            resp.get("result").is_some(),
            "colliding registration against existing crawl must not arm RUN_BUSY: {resp}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": "hydrated-crawl-p2" }),
        )
        .await;

        // 2. Fresh cold-worker registration:
        //    - Remote slot (`cold-fresh-p0`, owned by `lead`) NEVER triggers `RUN_BUSY`.
        let (req_id, payload) = start_plain(cold_remote.run_id.as_str());
        let remote_resp = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            remote_resp.get("result").is_some(),
            "remote slot on cold worker must NEVER trigger RUN_BUSY: {remote_resp}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": cold_remote.run_id.as_str() }),
        )
        .await;

        //    - Local slot (`cold-fresh-p1`, owned by `worker-a`) MUST STILL fail closed
        //      past `PREPARED_TTL` (even without marker) until `2 * PREPARED_TTL`.
        let (req_id, payload) = start_plain(cold_local.run_id.as_str());
        let local_blocked =
            send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert_eq!(
            local_blocked["error"]["data"]["code"],
            json!("run_busy"),
            "fresh local slot must stay fail-closed past PREPARED_TTL without marker: {local_blocked}"
        );
        assert_eq!(local_blocked["error"]["data"]["retryable"], json!(true));

        //    - Advance past `PENDING_PARTITION_START_TTL` (`2 * PREPARED_TTL`): local slot
        //      expires and ordinary `crawl.start` succeeds.
        tokio::time::advance(PREPARED_TTL).await;
        let (req_id, payload) = start_plain(cold_local.run_id.as_str());
        let local_after_ttl =
            send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            local_after_ttl.get("result").is_some(),
            "local slot must unblock after PENDING_PARTITION_START_TTL expires: {local_after_ttl}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": cold_local.run_id.as_str() }),
        )
        .await;

        // 3. Historical (`map_epoch > 1`) & archived (`ArchivePartitionHandler` / non-empty
        //    `departed`) partition IDs (local & remote) NEVER trigger `RUN_BUSY`.
        let hist_local = make_slot("hist-e2", 0, "worker-a");
        let hist_remote = make_slot("hist-e2", 1, "lead");
        let hist_record = make_record(
            "hist-e2",
            2,
            200,
            Some("hist-tok"),
            vec![hist_local.clone(), hist_remote.clone()],
            Vec::new(),
        );
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&hist_record).unwrap(),
            )
            .await
            .unwrap();
        for part_id in [hist_local.run_id.as_str(), hist_remote.run_id.as_str()] {
            let (req_id, payload) = start_plain(part_id);
            let resp = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
            assert!(
                resp.get("result").is_some(),
                "historical map_epoch>1 partition ID `{part_id}` must not trigger RUN_BUSY: {resp}"
            );
            let _ = send_rpc(
                &mut writer,
                &mut lines,
                &format!("{req_id}a"),
                "run.abort",
                json!({ "run_id": part_id }),
            )
            .await;
        }

        let arch_local = make_slot("arch-crawl", 0, "worker-a");
        let arch_departed_slot = make_slot("arch-crawl", 1, "worker-b");
        let arch_base = make_record(
            "arch-crawl",
            1,
            210,
            Some("arch-tok"),
            vec![arch_local.clone()],
            Vec::new(),
        );
        let archived = state_driver.cache_record(arch_base);
        super::handoff_tests::persist_record(&state_driver, &archived.crawl_id)
            .await
            .unwrap();
        let archived_part = ArchivedPartition {
            partition: 1,
            member: "worker-b".to_owned(),
            run_id: arch_departed_slot.run_id.clone(),
            report: None,
            usage: RunUsage::default(),
            datasets: Vec::new(),
            records: BTreeMap::new(),
        };
        archive_handler
            .handle(
                test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(ArchivePartitionRequest {
                    crawl_id: RunId::parse("arch-crawl").unwrap(),
                    archived: archived_part.clone(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        // Simulate Lead's `ArchivePartitionHandler` re-broadcasting `PEER_REGISTER`
        // with `departed` non-empty (even at `map_epoch == 1`).
        let arch_broadcast = state_driver
            .get_known(&RunId::parse("arch-crawl").unwrap())
            .unwrap();
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&arch_broadcast).unwrap(),
            )
            .await
            .unwrap();
        for part_id in [
            arch_local.run_id.as_str(),
            arch_departed_slot.run_id.as_str(),
        ] {
            let (req_id, payload) = start_plain(part_id);
            let resp = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
            assert!(
                resp.get("result").is_some(),
                "archived crawl partition ID `{part_id}` must not trigger RUN_BUSY: {resp}"
            );
            let _ = send_rpc(
                &mut writer,
                &mut lines,
                &format!("{req_id}a"),
                "run.abort",
                json!({ "run_id": part_id }),
            )
            .await;
        }

        // 4a. Clears on `take_prepared` (when `taken.is_some()`).
        let take_local = make_slot("clear-take", 0, "worker-a");
        let take_remote = make_slot("clear-take", 1, "lead");
        let take_record = make_record(
            "clear-take",
            1,
            300,
            Some("take-tok"),
            vec![take_local.clone(), take_remote.clone()],
            Vec::new(),
        );
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&take_record).unwrap(),
            )
            .await
            .unwrap();
        {
            let reg = state_driver.registry.read();
            assert!(
                reg.pending_partition_starts
                    .contains_key(&take_local.run_id),
                "warm RegisterHandler must record local slot in pending_partition_starts"
            );
            assert!(
                !reg.pending_partition_starts
                    .contains_key(&take_remote.run_id),
                "warm RegisterHandler must NOT record remote slot in pending_partition_starts"
            );
        }
        prep_handler
            .handle(
                test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(PreparedPartition {
                    crawl_id: take_record.crawl_id.clone(),
                    partition: 0,
                    run_id: take_local.run_id.clone(),
                    map: take_record.map.clone(),
                    initial_seeds: vec![
                        serde_json::from_value(
                            json!({ "url": "https://stay.test/1", "label": "page" }),
                        )
                        .unwrap(),
                    ],
                    initial_held_domains: Vec::new(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let (req_id, payload) = start_plain(take_local.run_id.as_str());
        let started = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            started.get("result").is_some(),
            "prepared local start must succeed: {started}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": take_local.run_id.as_str() }),
        )
        .await;
        // Subsequent `crawl.start` without marker MUST NOT hit `RUN_BUSY` (it hits
        // Foxhound's own `run_exists` instead, proving the guard cleared the pending mark).
        let (req_id, payload) = start_plain(take_local.run_id.as_str());
        let after_take = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert_ne!(
            after_take["error"]["data"]["code"],
            json!("run_busy"),
            "after take_prepared consumed prepared, guard must NOT return RUN_BUSY: {after_take}"
        );

        // 4b. Clears on `remove_prepared` (`UnprepareMemberHandler`) even when `prepared`
        //     is completely empty.
        let unprep_local = make_slot("clear-unprep", 0, "worker-a");
        let unprep_record = make_record(
            "clear-unprep",
            1,
            310,
            Some("unprep-tok"),
            vec![unprep_local.clone()],
            Vec::new(),
        );
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&unprep_record).unwrap(),
            )
            .await
            .unwrap();
        assert!(
            state_driver.registry.read().prepared.is_empty(),
            "prepared must be empty to exercise remove_prepared early-return guard"
        );
        let (req_id, payload) = start_plain(unprep_local.run_id.as_str());
        let blocked = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert_eq!(
            blocked["error"]["data"]["code"],
            json!("run_busy"),
            "fresh local slot before unprepare must fail closed with RUN_BUSY: {blocked}"
        );
        let unprep_resp = unprep_handler
            .handle(
                test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(UnprepareMemberRequest {
                    run_id: unprep_local.run_id.clone(),
                    admission: None,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            unprep_resp.get("removed"),
            Some(&json!(true)),
            "unprepare_member must report removed=true when clearing pending_partition_starts"
        );
        let (req_id, payload) = start_plain(unprep_local.run_id.as_str());
        let after_unprep = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            after_unprep.get("result").is_some(),
            "after remove_prepared cleared pending mark, crawl.start must succeed: {after_unprep}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": unprep_local.run_id.as_str() }),
        )
        .await;

        // 4c. Clears on `remove_crawl` (`UnregisterHandler`).
        let unreg_local = make_slot("clear-unreg", 0, "worker-a");
        let unreg_record = make_record(
            "clear-unreg",
            1,
            320,
            Some("unreg-tok"),
            vec![unreg_local.clone()],
            Vec::new(),
        );
        reg_handler
            .handle(
                test_ext_ctx_with_peer("lead".to_owned(), LeadEpoch::new(1), Arc::clone(&peer)),
                serde_json::to_value(&unreg_record).unwrap(),
            )
            .await
            .unwrap();
        let (req_id, payload) = start_plain(unreg_local.run_id.as_str());
        let blocked_unreg =
            send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert_eq!(
            blocked_unreg["error"]["data"]["code"],
            json!("run_busy"),
            "fresh local slot before unregister must fail closed with RUN_BUSY: {blocked_unreg}"
        );
        unreg_handler
            .handle(
                test_ext_ctx("lead".to_owned(), LeadEpoch::new(1)),
                serde_json::to_value(UnregisterCrawlRequest {
                    crawl_id: unreg_record.crawl_id.clone(),
                    expected_created_at: Some(320),
                    expected_start_token: Some("unreg-tok".to_owned()),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let (req_id, payload) = start_plain(unreg_local.run_id.as_str());
        let after_unreg = send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
        assert!(
            after_unreg.get("result").is_some(),
            "after remove_crawl cleared pending mark, crawl.start must succeed: {after_unreg}"
        );
        let _ = send_rpc(
            &mut writer,
            &mut lines,
            &format!("{req_id}a"),
            "run.abort",
            json!({ "run_id": unreg_local.run_id.as_str() }),
        )
        .await;
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pending_partition_starts_enforces_max_partition_run_entries_bound() {
    use super::*;

    assert_eq!(PENDING_PARTITION_START_TTL, PREPARED_TTL.saturating_mul(2));
    let state = Arc::new(State::new(CrawlRuntime::default()));

    // Insert MAX_PARTITION_RUN_ENTRIES + 5 fresh local slots with strictly
    // increasing `expires_at` (batching 8 slots per crawl keeps `known` small
    // while filling `pending_partition_starts` past `MAX_PARTITION_RUN_ENTRIES`).
    let slots_per_crawl = 8_usize;
    let total_slots = MAX_PARTITION_RUN_ENTRIES + 5;
    let mut inserted = 0_usize;
    let mut crawl_idx = 0_usize;
    while inserted < total_slots {
        let batch = (total_slots - inserted).min(slots_per_crawl);
        let slots: Vec<PartitionSlot> = (0..batch)
            .map(|offset| {
                let seq = inserted + offset;
                PartitionSlot {
                    partition: u32::try_from(offset).unwrap(),
                    member: "worker-a".to_owned(),
                    run_id: RunId::parse(&format!("pps-bound-{seq}")).unwrap(),
                    peer_address: "worker-a:9671".to_owned(),
                }
            })
            .collect();
        let rec = PartitionedCrawlRecord {
            crawl_id: RunId::parse(&format!("pps-crawl-{crawl_idx}")).unwrap(),
            map: PartitionMap::new(1, slots),
            created_at: i64::try_from(crawl_idx + 1).unwrap(),
            start_token: Some(format!("tok-{crawl_idx}")),
            domain_keys: BTreeMap::new(),
            report_domain_bytes: None,
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };
        let merged = state.cache_record(rec);
        state.record_pending_partition_starts(&merged, Some("worker-a"));
        inserted += batch;
        crawl_idx += 1;
        tokio::time::advance(Duration::from_millis(1)).await;
    }

    {
        let reg = state.registry.read();
        assert_eq!(
            reg.pending_partition_starts.len(),
            MAX_PARTITION_RUN_ENTRIES,
            "pending_partition_starts must stay capped at MAX_PARTITION_RUN_ENTRIES"
        );
        for evicted_seq in 0..5 {
            let id = RunId::parse(&format!("pps-bound-{evicted_seq}")).unwrap();
            assert!(
                !reg.pending_partition_starts.contains_key(&id),
                "earliest-expiring slot `{id}` must be evicted when cap is exceeded"
            );
        }
        for kept_seq in (total_slots - 5)..total_slots {
            let id = RunId::parse(&format!("pps-bound-{kept_seq}")).unwrap();
            assert!(
                reg.pending_partition_starts.contains_key(&id),
                "newest slot `{id}` must remain in pending_partition_starts"
            );
        }
    }

    // Advance past `PENDING_PARTITION_START_TTL`: next registration sweeps
    // all expired entries before inserting the new slot.
    tokio::time::advance(PENDING_PARTITION_START_TTL + Duration::from_secs(1)).await;
    let fresh_id = RunId::parse("pps-after-sweep").unwrap();
    let fresh_rec = PartitionedCrawlRecord {
        crawl_id: RunId::parse("pps-crawl-after").unwrap(),
        map: PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "worker-a".to_owned(),
                run_id: fresh_id.clone(),
                peer_address: "worker-a:9671".to_owned(),
            }],
        ),
        created_at: 99_999,
        start_token: Some("tok-after".to_owned()),
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    let merged = state.cache_record(fresh_rec);
    state.record_pending_partition_starts(&merged, Some("worker-a"));
    {
        let reg = state.registry.read();
        assert_eq!(
            reg.pending_partition_starts.len(),
            1,
            "expired entries must be swept before inserting fresh entry"
        );
        assert!(reg.pending_partition_starts.contains_key(&fresh_id));
    }
}

/// Regression for #4478 (Disprove R2 #3): replacing an active forwarder on
/// `run.resume` while links remain unacked in the outbox must hand off
/// cleanly via `ForwarderStop::Replaced` and the exit barrier without
/// reporting a cancellation to the Lead. The replacement recovers and
/// delivers 100% of those links.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "drives real crawl.start -> run.pause -> run.resume with pending outbox links to verify clean forwarder replacement"
)]
async fn run_resume_replaces_forwarder_with_pending_outbox_without_poisoning_incomplete_forwards() {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_sink::Sinks;
    use goodfetch_test_support::TestEnv;

    use super::handoff_tests::{ScriptedPeer, connect_and_hello, send_rpc};
    use super::*;
    use crate::forwarding::{ForwardLinksRequest, ForwardLinksResponse};
    use crate::handoff::ReportIncompleteForwardRequest;

    let env = TestEnv::new();
    let site = MemorySite::new(|url: &goodfetch_frontier::Url| {
        if url.as_str() == "https://stay.test/1" {
            Page::html(
                "<html><body>\
                 <a href=\"https://beta.test/1\">1</a>\
                 <a href=\"https://beta.test/2\">2</a>\
                 <a href=\"https://beta.test/3\">3</a>\
                 </body></html>",
            )
        } else {
            Page::html("<html><body>ok</body></html>")
        }
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime.clone()));
    register_resume_context_observer(&state);

    let allow_delivery = Arc::new(Mutex::new(false));
    let allow_delivery_peer = Arc::clone(&allow_delivery);
    let failed_attempts = Arc::new(Mutex::new(0_usize));
    let failed_attempts_peer = Arc::clone(&failed_attempts);
    let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
    let delivered_peer = Arc::clone(&delivered);
    let reported_incomplete = Arc::new(Mutex::new(Vec::<ReportIncompleteForwardRequest>::new()));
    let reported_incomplete_peer = Arc::clone(&reported_incomplete);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
        "lead",
        move |method, payload| {
            if method == PEER_FORWARD_LINKS {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                if !*allow_delivery_peer.lock() {
                    *failed_attempts_peer.lock() += 1;
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "target transiently unavailable before resume",
                    ));
                }
                delivered_peer
                    .lock()
                    .extend(req.links.iter().map(|l| l.request.url.clone()));
                return Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: req.partition_map_epoch,
                })
                .unwrap());
            }
            Ok(json!({ "ok": true }))
        },
        move |method, payload| {
            if method == PEER_REPORT_INCOMPLETE_FORWARD {
                let req: ReportIncompleteForwardRequest =
                    serde_json::from_value(payload.clone()).unwrap();
                reported_incomplete_peer.lock().push(req);
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
    ));

    let (engine, dependencies) =
        build_coordinator_test_engine(&env, &runtime, &state, peer, Clock::system(), 73);
    let (network, dialer) = transport::in_memory();

    let state_driver = Arc::clone(&state);
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;

        let crawl_id = RunId::parse("resume-replace").unwrap();
        let p0 = RunId::parse("resume-replace-p0").unwrap();
        let p1 = RunId::parse("resume-replace-p1").unwrap();
        let mut map = PartitionMap::new(
            1,
            vec![
                PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: p0.clone(),
                    peer_address: "lead:9671".to_owned(),
                },
                PartitionSlot {
                    partition: 1,
                    member: "worker-1".to_owned(),
                    run_id: p1,
                    peer_address: "worker-1:9671".to_owned(),
                },
            ],
        );
        map.domain_overrides.insert("stay.test".to_owned(), 0);
        map.domain_overrides.insert("hold.test".to_owned(), 0);
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let record = PartitionedCrawlRecord {
            crawl_id: crawl_id.clone(),
            map: map.clone(),
            created_at: 300,
            start_token: None,
            domain_keys: BTreeMap::new(),
            report_domain_bytes: Some(17),
            start_params: None,
            known_domains: BTreeSet::new(),
            departed: Vec::new(),
            incomplete_forwards: Vec::new(),
            forwarding_settlements: Vec::new(),
            report_budget_revision: 0,
        };
        state_driver.cache_record(record);
        super::handoff_tests::persist_record(&state_driver, &crawl_id)
            .await
            .unwrap();
        state_driver
            .insert_prepared(
                PreparedPartition {
                    crawl_id: crawl_id.clone(),
                    partition: 0,
                    run_id: p0.clone(),
                    map,
                    initial_seeds: vec![
                        serde_json::from_value(
                            json!({ "url": "https://hold.test/1", "label": "page" }),
                        )
                        .unwrap(),
                        serde_json::from_value(
                            json!({ "url": "https://beta.test/1", "label": "page" }),
                        )
                        .unwrap(),
                        serde_json::from_value(
                            json!({ "url": "https://beta.test/2", "label": "page" }),
                        )
                        .unwrap(),
                        serde_json::from_value(
                            json!({ "url": "https://beta.test/3", "label": "page" }),
                        )
                        .unwrap(),
                    ],
                    initial_held_domains: vec!["hold.test".to_owned()],
                },
                None,
                None,
            )
            .unwrap();

        let start = send_rpc(
            &mut writer,
            &mut lines,
            "1",
            "crawl.start",
            json!({
                "run_id": p0.as_str(),
                "detached": true,
                "seeds": [
                    { "url": "https://stay.test/1", "label": "page" },
                    { "url": "https://hold.test/1", "label": "page" }
                ],
                "extraction": { "formats": { "text": true }, "follow": "scope" },
                "settings": {
                    "fetch": { "tier": "http" },
                    "frontier": { "learning": false },
                    "crawl": { "scope": { "strategy": "all" } },
                    "network": {
                        "resolve": goodfetch_memory_site::resolve(["stay.test", "hold.test", "beta.test"])
                    },
                    "politeness": {
                        "sharing": "run",
                        "domain": { "concurrency": 2, "delay": 0 }
                    }
                }
            }),
        )
        .await;
        assert!(start.get("result").is_some(), "crawl.start failed: {start}");

        let first_handle = state_driver
            .registry
            .read()
            .active_forwarders
            .get(&p0)
            .cloned()
            .expect("initial forwarder must be attached");

        // Wait until `stay.test/1` has discovered all 3 `beta.test` links
        // and the first forwarder has persisted + attempted delivery.
        tokio::time::timeout(Duration::from_secs(3), async {
            while *failed_attempts.lock() == 0 || first_handle.pending_count() < 3 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "first forwarder did not buffer+retry 3 links (failed_attempts={}, pending={}, terminal={:?})",
                *failed_attempts.lock(),
                first_handle.pending_count(),
                first_handle.status().incomplete,
            );
        });

        let pause = send_rpc(
            &mut writer,
            &mut lines,
            "2",
            "run.pause",
            json!({ "run_id": p0.as_str() }),
        )
        .await;
        assert!(pause.get("result").is_some(), "run.pause failed: {pause}");

        let store = state_driver.bound_store().unwrap();
        handoff_tests::refuse_forwarding_commit(&store).await;
        let params = json!({"run_id": p0, "settings":{"crawl":{"forwarding":{"max_report_domain_bytes":0}}}});
        let failed = send_rpc(
            &mut writer,
            &mut lines,
            "refused",
            "run.resume",
            params.clone(),
        )
        .await;
        assert_eq!(
            failed["error"]["data"]["code"], "internal_error",
            "{failed}"
        );
        let stopped = send_rpc(
            &mut writer,
            &mut lines,
            "stopped",
            "run.report",
            json!({"run_id":p0}),
        )
        .await;
        assert_eq!(stopped["result"]["lifecycle"], "stopped", "{stopped}");
        assert!(Arc::ptr_eq(
            &state_driver.registry.read().active_forwarders[&p0],
            &first_handle
        ));
        assert!(delivered.lock().is_empty());
        assert_resumed_budget(&state_driver, &crawl_id, 17).await;
        store
            .write(|db| db.execute_batch("DROP TRIGGER refuse_report"))
            .await
            .unwrap();

        let resume = send_rpc(&mut writer, &mut lines, "3", "run.resume", params).await;
        assert!(
            resume.get("result").is_some(),
            "run.resume failed: {resume}"
        );
        assert_resumed_budget(&state_driver, &crawl_id, 0).await;

        tokio::time::timeout(Duration::from_secs(3), async {
            while !first_handle.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replaced forwarder must exit promptly");

        *allow_delivery.lock() = true;

        let second_handle = state_driver
            .registry
            .read()
            .active_forwarders
            .get(&p0)
            .cloned()
            .expect("replacement forwarder must be active");
        assert!(!Arc::ptr_eq(&first_handle, &second_handle));

        tokio::time::timeout(Duration::from_secs(3), async {
            while delivered.lock().len() < 3 || second_handle.pending_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replacement forwarder must recover and deliver all 3 outbox links");

        assert_eq!(delivered.lock().len(), 3);
        assert!(
            first_handle.status().incomplete.is_none(),
            "replaced forwarder must not record a cancelled terminal error: {:?}",
            first_handle.status().incomplete
        );
        assert!(
            second_handle.status().incomplete.is_none(),
            "replacement forwarder must not record a terminal error: {:?}",
            second_handle.status().incomplete
        );
        assert!(
            reported_incomplete.lock().is_empty(),
            "forwarder replacement must NOT report incomplete_forward to Lead: {:?}",
            *reported_incomplete.lock()
        );
        let stored = state_driver.get_known(&crawl_id).unwrap();
        assert!(
            stored.incomplete_forwards.is_empty(),
            "Lead crawl record incomplete_forwards must NOT be poisoned: {:?}",
            stored.incomplete_forwards
        );

        let aborted = send_rpc(
            &mut writer,
            &mut lines,
            "4",
            "run.abort",
            json!({ "run_id": p0.as_str() }),
        )
        .await;
        assert!(
            aborted.get("result").is_some(),
            "run.abort failed: {aborted}"
        );
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    served.unwrap();
    assert_reopened_budget(&env, "resume-replace", 0).await;
}

/// Regression for R1 finding B4:
/// - `handle_records` checks authority BEFORE `fresh && after` validation.
/// - `handle_records` streams credit-bounded pages without buffering all union
///   records upfront at 0 credits, rechecks `check_authority()` after waking
///   from a credit pause, and terminates cleanly at exact credits even when a
///   trailing Partition is empty.
/// - `handle_dataset_page` rechecks `check_authority()` after awaiting member RPCs.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies partitioned handle_records credit pacing, post-pause revocation, exact-credit termination, and handle_dataset_page post-RPC revocation"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test inserts a hashed named token into SQLite accounts store"
)]
fn partitioned_records_stream_is_credit_bounded_and_reauthorizes_after_pause() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt::Write as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use goodfetch_crawl::CrawlRuntime;
    use goodfetch_engine::GroupPeer;
    use goodfetch_engine::accounts::AccountsStore;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, NoHandover};
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_protocol::foxhound::dataset::DatasetRecord;
    use goodfetch_protocol::foxhound::provenance::RecordProvenance;
    use goodfetch_protocol::run::RunId;
    use goodfetch_sync::Mutex;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::TestEnv;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    use super::handoff_tests::ScriptedPeer;
    use super::*;
    use crate::rendezvous::{PartitionMap, PartitionSlot};
    use crate::store::PartitionedCrawlRecord;

    const DAEMON_TOKEN: &str = "part-rec-daemon-token";
    const ACTIVE_TOKEN: &str = "part-rec-active-token";
    const REVOKED_TOKEN: &str = "part-rec-revoked-token";
    const PAGE_REVOKED_TOKEN: &str = "part-page-revoked-token";

    let sha256_hex = |secret: &str| -> String {
        let mut hex = String::with_capacity(64);
        for byte in Sha256::digest(secret.as_bytes()) {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    };

    let make_record = |number: u64| -> DatasetRecord {
        DatasetRecord {
            number,
            value: json!({ "n": number }),
            request_id: format!("req-{number}"),
            url: format!("https://part.test/{number}"),
            committed_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + number),
            provenance: serde_json::from_value::<RecordProvenance>(json!({
                "request_id": format!("req-{number}")
            }))
            .unwrap(),
        }
    };

    let env = TestEnv::new();
    let accounts_path = env.home().join("0.0").join("accounts-store.sqlite");
    std::fs::create_dir_all(accounts_path.parent().unwrap()).unwrap();
    let accounts = AccountsStore::open(&accounts_path, None).unwrap();
    {
        let conn = rusqlite::Connection::open(&accounts_path).unwrap();
        for (name, secret) in [
            ("active-reader", ACTIVE_TOKEN),
            ("revoked-reader", REVOKED_TOKEN),
            ("page-revoked-reader", PAGE_REVOKED_TOKEN),
        ] {
            conn.execute(
                "INSERT INTO named_tokens (name, sha256, created, scope) VALUES (?1, ?2, ?3, 'read_only')",
                (name, sha256_hex(secret), "2026-01-05T09:00:00Z"),
            )
            .unwrap();
        }
    }
    let revocations = accounts.revocations();
    let revocations_peer = Arc::clone(&revocations);

    let p0 = RunId::parse("part-rec-p0").unwrap();
    let p1 = RunId::parse("part-rec-p1").unwrap();
    let p0_records = vec![make_record(1), make_record(2), make_record(3)];
    let p0_peer = p0.clone();
    let requested_limits = Arc::new(Mutex::new(Vec::new()));
    let requested_limits_peer = Arc::clone(&requested_limits);
    let revoke_on_next_unbounded = Arc::new(Mutex::new(false));
    let revoke_on_next_unbounded_peer = Arc::clone(&revoke_on_next_unbounded);

    let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
        "lead",
        move |method, payload| {
            if method == PEER_READ_RECORDS {
                let req: ReadRecordsRequest = serde_json::from_value(payload.clone()).unwrap();
                requested_limits_peer.lock().push((
                    req.run_id.as_str().to_owned(),
                    req.after,
                    req.limit,
                ));
                if req.limit.is_none() && *revoke_on_next_unbounded_peer.lock() {
                    revocations_peer.mark_revoked("page-revoked-reader");
                }
                let source = if req.run_id == p0_peer {
                    p0_records.as_slice()
                } else {
                    &[]
                };
                let filtered: Vec<DatasetRecord> = source
                    .iter()
                    .filter(|r| r.number > req.after)
                    .cloned()
                    .collect();
                let (records, has_more) = match req.limit {
                    Some(max) => {
                        let has_more = filtered.len() > max;
                        (filtered.into_iter().take(max).collect(), has_more)
                    }
                    None => (filtered, false),
                };
                return Ok(
                    serde_json::to_value(ReadRecordsResponse { records, has_more }).unwrap(),
                );
            }
            Ok(json!({ "ok": true }))
        },
        |_, _| Ok(json!({ "ok": true })),
        |_, _| Ok(json!({ "ok": true })),
    ));

    let crawl_id = RunId::parse("part-rec").unwrap();
    let state = Arc::new(State::new(CrawlRuntime::default()));
    let map = PartitionMap::new(
        1,
        vec![
            PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: p0,
                peer_address: "lead:9671".to_owned(),
            },
            PartitionSlot {
                partition: 1,
                member: "worker-1".to_owned(),
                run_id: p1,
                peer_address: "worker-1:9671".to_owned(),
            },
        ],
    );
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map,
        created_at: 100,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });

    let runtime = goodfetch_test_support::real_time_runtime();
    let (engine, dependencies) = build_coordinator_test_engine(
        &env,
        &CrawlRuntime::default(),
        &state,
        peer,
        Clock::system(),
        79,
    );
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("part-rec-daemon.sock"))
            .unwrap();
        let daemon_options = DaemonOptions {
            token: DAEMON_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("part-rec-daemon.sock".into()),
            pid: 4251,
            idle_timeout: Duration::from_secs(600),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(NoHandover),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: goodfetch_engine::ops::Ops::default(),
            websocket: None,
            live_view: None,
            accounts: Some(accounts),
            http_listener: None,
        };

        let connect = |token: &'static str| {
            let dialer = dialer.clone();
            async move {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let hello = Hello::needing(Product::Foxhound)
                    .surface(Surface::Rust)
                    .with(|params| {
                        params.product_version = ProductVersion::parse("0.1.0").unwrap();
                        params.token = Some(token.to_owned());
                    })
                    .params();
                let line = format!(
                    "{}\n",
                    json!({ "jsonrpc": "2.0", "id": "hello", "method": HELLO, "params": hello })
                );
                writer.write_all(line.as_bytes()).await.unwrap();
                writer.flush().await.unwrap();
                let greeted: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert!(greeted.get("result").is_some(), "hello failed: {greeted}");
                (writer, lines)
            }
        };

        let scenario = async {
            async fn send(w: &mut transport::ConnectionWriter, v: Value) {
                let line = format!("{v}\n");
                w.write_all(line.as_bytes()).await.unwrap();
                w.flush().await.unwrap();
            }
            async fn next_json(
                l: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
            ) -> Value {
                serde_json::from_str::<Value>(&l.next_line().await.unwrap().unwrap()).unwrap()
            }

            let (mut revoked_w, mut revoked_l) = connect(REVOKED_TOKEN).await;
            let (mut active_w, mut active_l) = connect(ACTIVE_TOKEN).await;
            let (mut page_w, mut page_l) = connect(PAGE_REVOKED_TOKEN).await;

            // 1. Start `run.records` on `revoked-reader` with 1 credit -> receives ONLY Record 1
            //    (member RPC must be bounded to `limit: Some(1)`, never fetching all 3 records upfront).

            send(
                &mut revoked_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": "part-rev",
                    "method": "run.records",
                    "params": { "run_id": "part-rec", "dataset": "pages" },
                }),
            )
            .await;
            send(
                &mut revoked_w,
                json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "part-rev", "credits": 1 },
                }),
            )
            .await;
            let first = next_json(&mut revoked_l).await;
            assert_eq!(first["method"], json!("$/record"), "{first}");
            assert_eq!(first["params"]["record"]["number"], json!(1), "{first}");

            // Member RPC must NOT have fetched unbounded records (`limit: None`).
            {
                let calls = requested_limits.lock();
                assert!(
                    calls.iter().all(|(_, _, limit)| limit.is_some()),
                    "handle_records must never issue unbounded upfront fetches: {calls:?}"
                );
                assert!(
                    calls.iter().any(|(run, after, limit)| {
                        run == "part-rec-p0" && *after == 0 && *limit == Some(1)
                    }),
                    "expected 1-credit bounded fetch: {calls:?}"
                );
            }

            // 2. Revoke `revoked-reader` while paused at 0 credits, then grant 5 credits:
            //    must immediately fail with `token_not_authorized` without sending Record 2.
            revocations.mark_revoked("revoked-reader");
            send(
                &mut revoked_w,
                json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "part-rev", "credits": 5 },
                }),
            )
            .await;
            let refused = next_json(&mut revoked_l).await;
            assert_eq!(refused["id"], json!("part-rev"), "{refused}");
            assert_eq!(
                refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "post-pause revocation must refuse without leaking Record 2: {refused}"
            );

            // 3. Authority check must precede `fresh && after` validation.
            send(
                &mut revoked_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": "rev-invalid",
                    "method": "run.records",
                    "params": {
                        "run_id": "part-rec",
                        "dataset": "pages",
                        "fresh": true,
                        "after": 1,
                    },
                }),
            )
            .await;
            let auth_first = next_json(&mut revoked_l).await;
            assert_eq!(
                auth_first["error"]["data"]["code"],
                json!("token_not_authorized"),
                "authority check must precede invalid_params: {auth_first}"
            );

            // 4. Exact-credit drain across 2 Partitions (3 records in p0, 0 in p1)
            //    must complete cleanly without stalling for a 4th credit.
            send(
                &mut active_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": "part-exact",
                    "method": "run.records",
                    "params": { "run_id": "part-rec", "dataset": "pages" },
                }),
            )
            .await;
            send(
                &mut active_w,
                json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": "part-exact", "credits": 3 },
                }),
            )
            .await;
            let mut numbers = Vec::new();
            for _ in 0..3 {
                let rec = next_json(&mut active_l).await;
                assert_eq!(rec["method"], json!("$/record"), "{rec}");
                numbers.push(rec["params"]["record"]["number"].as_u64().unwrap());
            }
            let done = next_json(&mut active_l).await;
            assert_eq!(numbers, vec![1, 2, 3]);
            assert_eq!(done["result"], json!({ "count": 3, "last": 3 }), "{done}");

            // 5. `handle_dataset_page` rechecks authority after awaiting member RPCs.
            *revoke_on_next_unbounded.lock() = true;
            send(
                &mut page_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": "part-page-rev",
                    "method": "dataset.page",
                    "params": { "run_id": "part-rec", "dataset": "pages", "limit": 5 },
                }),
            )
            .await;
            let page_refused = next_json(&mut page_l).await;
            assert_eq!(
                page_refused["error"]["data"]["code"],
                json!("token_not_authorized"),
                "handle_dataset_page must recheck authority after member RPCs: {page_refused}"
            );

            drop((revoked_w, revoked_l, active_w, active_l, page_w, page_l));
            let (mut admin_w, mut admin_l) = connect(DAEMON_TOKEN).await;
            send(
                &mut admin_w,
                json!({
                    "jsonrpc": "2.0",
                    "id": "stop",
                    "method": "daemon.stop",
                    "params": {},
                }),
            )
            .await;
            let stopped = next_json(&mut admin_l).await;
            assert!(stopped.get("error").is_none(), "{stopped}");
        };

        let (served, ()) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            scenario
        );
        assert!(matches!(served, DaemonEnd::Stopped), "{served:?}");
    });
}

/// `goodfetch-partitioned-crawl`'s contribution registers a synchronous
/// local-coordinator predicate on `EngineContext` that returns `true` for
/// known Partitioned crawl IDs and `false` for individual Partition Run IDs
/// and unrelated Run IDs (ADRs 0054, 0055 and 0087).
#[tokio::test]
async fn contribution_registers_local_run_coordinator_for_known_partitioned_crawls_only() {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, Channel, Composition, Contribution, Dependencies, Engine, Handler, Identity,
    };
    use goodfetch_memory_site::{MemorySite, Page};
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_sink::Sinks;
    use goodfetch_test_support::TestEnv;

    use super::handoff_tests::{connect_and_hello, send_rpc};
    use super::*;

    static CHECK_COORDINATED: Operation = Operation {
        name: "test.check_coordinated",
        description: "checks EngineContext::is_coordinated_locally for a run_id",
        class: OperationClass::Read,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let site = MemorySite::new(|_url: &goodfetch_frontier::Url| {
        Page::html("<html><body>ok</body></html>")
    });
    let runtime = CrawlRuntime::new(site.tiers(), Sinks::new());
    let state = Arc::new(State::new(runtime));

    let crawl_id = RunId::parse("pc-known").unwrap();
    let partition_run_id = RunId::parse("pc-known-p0").unwrap();
    let unknown_id = RunId::parse("single-run").unwrap();
    state.cache_record(PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: PartitionMap::new(
            1,
            vec![PartitionSlot {
                partition: 0,
                member: "lead".to_owned(),
                run_id: partition_run_id.clone(),
                peer_address: "127.0.0.1:9671".to_owned(),
            }],
        ),
        created_at: 100,
        start_token: None,
        domain_keys: BTreeMap::new(),
        report_domain_bytes: None,
        start_params: None,
        known_domains: BTreeSet::new(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    });

    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(contribution_for_state(&state))
        .with(
            Contribution::new("test-check-coordinated").with_handler(Handler::new(
                &CHECK_COORDINATED,
                |params: Value, context: CallContext| async move {
                    let raw = params["run_id"].as_str().unwrap();
                    let run_id = RunId::parse(raw).unwrap();
                    Ok(json!({
                        "coordinated": context.engine().is_coordinated_locally(&run_id),
                    }))
                },
            )),
        );
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition).unwrap();
    let dependencies = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock: Clock::paused(env.start_time()),
        entropy: Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment: BTreeMap::new(),
        keychain: Keychain::absent(),
    };

    let (network, dialer) = transport::in_memory();
    let driver = async move {
        let (mut writer, mut lines) = connect_and_hello(dialer).await;
        for (id, run_id, expected) in [
            ("1", &crawl_id, true),
            ("2", &partition_run_id, false),
            ("3", &unknown_id, false),
        ] {
            let reply = send_rpc(
                &mut writer,
                &mut lines,
                id,
                CHECK_COORDINATED.name,
                json!({ "run_id": run_id.as_str() }),
            )
            .await;
            assert_eq!(
                reply["result"]["coordinated"].as_bool(),
                Some(expected),
                "unexpected is_coordinated_locally for `{run_id}`: {reply}"
            );
        }
        drop((writer, lines));
    };

    let (served, ()) = tokio::join!(
        engine.run_attached(Network::InMemory(network), dependencies),
        driver
    );
    assert!(served.is_ok(), "{served:?}");
}
