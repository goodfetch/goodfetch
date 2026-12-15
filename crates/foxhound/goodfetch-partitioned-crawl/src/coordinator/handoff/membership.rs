//! Reconcile Partition ownership after a Group membership change.
//!
//! Size: joins, departures and restart recovery share the same pending
//! moves. Reconciliation must finish each source's work before advancing
//! a conflicting join or archiving a departing Partition.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{CallError, GroupMembershipContext, GroupMembershipHook, GroupPeer};
use goodfetch_protocol::foxhound::crawl::{CRAWL_START, CrawlStartParams};
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::dataset_view::{DATASET_LIST, DatasetList};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Lifecycle, RUN_ABORT, RUN_PROGRESS_READ, RUN_REPORT, RUN_USAGE, RunAbortParams, RunId,
    RunProgress, RunReport, RunUsage,
};
use serde_json::json;

use super::{
    HandoffOrigin, execute_domain_handoffs, publish_assignment, removal_holds, remove_member,
};
use crate::coordinator::{
    MAX_PARTITION_RUN_ENTRIES, PEER_PREPARE_MEMBER, PreparedPartition, ReconcileControl, State,
    best_effort_unprepare_slot, build_member_start_params, is_host_handles_uninitialized,
    prepare_response_supports_marker, warm_member_host_handles,
};
use crate::handoff::{
    ActivateDomainRequest, ArchivePartitionRequest, DomainMove, DrainDomainsRequest,
    DrainDomainsResponse, FencedDomainMove, ListDomainsRequest, ListDomainsResponse,
    PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION, PEER_DRAIN_DOMAINS, PEER_LIST_DOMAINS,
    PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP, PublishMapRequest, RemoveMemberMapRequest,
    RemoveMemberMapResponse, compute_moves, map_with_added_member, map_without_member,
    read_partition_records_offline, trace_fence_domain,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ArchivedPartition, PartitionedCrawlRecord, PublicationSource, STORE};

/// [`GroupMembershipHook`] handling Group member additions, removals, and
/// removal drains for live Partitioned crawls (ADRs 0054 and 0055).
pub(in crate::coordinator) struct PartitionMembershipHook(pub(in crate::coordinator) Arc<State>);

async fn list_slot_domains_with_warm_retry(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    slot: &PartitionSlot,
) -> Vec<String> {
    let req = ListDomainsRequest {
        crawl_id: crawl_id.clone(),
        run_id: slot.run_id.clone(),
    };
    let payload = serde_json::to_value(&req).expect("invariant: ListDomainsRequest encodes");
    let list_result = match peer
        .call_member_extension(
            slot.member.clone(),
            slot.peer_address.clone(),
            PEER_LIST_DOMAINS.to_owned(),
            payload.clone(),
        )
        .await
    {
        Ok(raw) => Ok(raw),
        Err(error) if is_host_handles_uninitialized(&error) => {
            warm_member_host_handles(peer, &slot.member, &slot.peer_address, &slot.run_id).await;
            peer.call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_LIST_DOMAINS.to_owned(),
                payload,
            )
            .await
        }
        Err(error) => Err(error),
    };
    match list_result {
        Ok(raw) => serde_json::from_value::<ListDomainsResponse>(raw)
            .map(|resp| resp.domains)
            .unwrap_or_default(),
        Err(error) => {
            tracing::warn!(
                target: super::LOG_TARGET,
                crawl_id = %crawl_id,
                run_id = %slot.run_id,
                member = %slot.member,
                %error,
                "`partition.list_domains` failed during member addition"
            );
            Vec::new()
        }
    }
}

async fn domains_for_rebalance(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    old_map: &PartitionMap,
) -> Vec<String> {
    // Query every existing Partition (sealing open batches) so domains
    // dynamically discovered on remote worker Partitions are fenced on the new
    // member before draining/transferring (ADRs 0054 and 0142).
    let mut domain_set: BTreeSet<String> =
        state.known_domains_of(crawl_id).await.into_iter().collect();
    for slot in &old_map.slots {
        domain_set.extend(list_slot_domains_with_warm_retry(peer, crawl_id, slot).await);
    }
    state.record_domains(crawl_id, domain_set.iter().cloned());
    domain_set.into_iter().collect()
}

async fn abort_and_unprepare_orphan_slot(peer: &Arc<dyn GroupPeer>, slot: &PartitionSlot) {
    let _ = peer
        .call_member_rpc(
            slot.member.clone(),
            slot.peer_address.clone(),
            RUN_ABORT.name.to_owned(),
            serde_json::to_value(&RunAbortParams {
                run_id: slot.run_id.clone(),
                forwarded: false,
            })
            .expect("invariant: RunAbortParams encodes"),
        )
        .await;
    best_effort_unprepare_slot(peer, slot).await;
}

/// The engine notifies a join once. Remember a conflicting join before
/// preparing any Partition so it can be reconsidered after a restart.
async fn defer_join(state: &Arc<State>, crawl_id: &RunId, member: &str) {
    // Limit the delay on the one-shot Group notification. Once the write
    // succeeds, the regular reconciler owns all subsequent retries.
    const WRITE_ATTEMPTS: u32 = 3;
    let mut backoff = RECONCILE_INITIAL_BACKOFF;
    for attempt in 0..WRITE_ATTEMPTS {
        if attempt != 0 {
            let Some((peer, clock, starter)) = state.reconciler_handles() else {
                return;
            };
            tokio::select! {
                () = starter.cancelled() => return,
                () = clock.sleep(backoff) => {}
            }
            backoff = backoff.saturating_mul(2);
            match peer.member_route(member.to_owned()).await {
                Ok(None) => return,
                Err(error) => {
                    tracing::warn!(target: super::LOG_TARGET, %crawl_id, %member, %error, "could not recheck deferred member");
                    continue;
                }
                Ok(Some(_)) => {}
            }
            match peer.is_lead().await {
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!(target: super::LOG_TARGET, %crawl_id, %error, "could not recheck leadership for deferred member");
                    continue;
                }
                Ok(true) => {}
            }
        }
        let joining = member.to_owned();
        match state
            .commit_known_record(crawl_id, move |record, pending| {
                if record.map.slots.iter().any(|slot| slot.member == joining)
                    || pending.deferred.contains(&joining)
                {
                    return true;
                }
                if pending.deferred.len() >= MAX_PARTITION_RUN_ENTRIES {
                    return false;
                }
                pending.deferred.insert(joining);
                true
            })
            .await
        {
            Ok((true, _)) => return,
            Ok((false, _)) => {
                tracing::error!(target: super::LOG_TARGET, %crawl_id, "too many deferred Partition additions");
                return;
            }
            Err(error) => {
                tracing::warn!(target: super::LOG_TARGET, %crawl_id, %member, %error, "could not record the deferred Partition addition");
            }
        }
    }
    tracing::error!(target: super::LOG_TARGET, %crawl_id, %member, "exhausted deferred Partition addition retries");
}

/// The original member could have left or reconnected during a restart.
async fn resume_join(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    member: &str,
) -> bool {
    match peer.member_route(member.to_owned()).await {
        Ok(Some(route)) => {
            add_partition(state, peer, crawl_id, member, route.peer_address, true).await
        }
        Ok(None) => {
            let departed = member.to_owned();
            match state
                .commit_known_record(crawl_id, move |_, pending| {
                    pending.deferred.remove(&departed)
                })
                .await
            {
                Ok((removed, _)) => removed,
                Err(error) => {
                    tracing::warn!(target: super::LOG_TARGET, %crawl_id, %error, "could not clear a departed member");
                    false
                }
            }
        }
        Err(error) => {
            tracing::warn!(target: super::LOG_TARGET, %crawl_id, %error, "could not resolve deferred member");
            false
        }
    }
}

/// Return true only if this attempt advanced durable state.
async fn add_partition(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    member: &str,
    peer_address: String,
    replay: bool,
) -> bool {
    let lock = state.addition_locks.one(crawl_id);
    let guard = lock.lock().await;
    let Some(record) = state.get_known(crawl_id) else {
        return false;
    };
    let Some(params) = state.get_start_params(crawl_id).or(record.start_params) else {
        return false;
    };
    let old_map = record.map;
    let pending = state.pending_added_handoffs(crawl_id);
    if replay && !pending.deferred.contains(member) {
        return false;
    }
    let Some((new_map, new_slot)) =
        map_with_added_member(&old_map, crawl_id, member.to_owned(), peer_address)
    else {
        return false;
    };
    if pending.conflicts(&old_map, &new_map) {
        if !replay {
            drop(guard);
            defer_join(state, crawl_id, member).await;
        }
        return false;
    }
    if !any_partition_running(peer, &old_map).await {
        return false;
    }
    let domains = domains_for_rebalance(state, peer, crawl_id, &old_map).await;
    let moves = compute_moves(&old_map, &new_map, &domains);
    let held_for_new: Vec<String> = moves.iter().map(|m| m.domain_key.clone()).collect();
    if !prepare_and_start_added_partition(
        crawl_id,
        &new_map,
        &new_slot,
        &held_for_new,
        &params,
        peer,
        state.clock().unwrap_or_else(Clock::system),
    )
    .await
    {
        return false;
    }
    let added = member.to_owned();
    let commit = state
        .change_assignment(crawl_id, move |current, sources, deferred| {
            if current.map.map_epoch != old_map.map_epoch || (replay && !deferred.contains(&added))
            {
                return false;
            }
            deferred.remove(&added);
            current.known_domains.extend(domains);
            for mv in moves {
                sources.entry(mv.domain_key).or_insert(PublicationSource {
                    member: mv.from_member,
                    drain: Some((mv.from_partition, mv.from_run_id)),
                });
            }
            current.map = new_map;
            true
        })
        .await;
    if matches!(commit, Ok((true, _))) {
        return true;
    }
    if let Err(error) = commit {
        tracing::error!(target: super::LOG_TARGET, %error, "could not commit the added Partition");
    }
    // A failed local hold can follow a successful map commit. Never
    // abort a registered slot, including a concurrent winner (#4512).
    if !state.get_known(crawl_id).is_some_and(|current| {
        current
            .map
            .slot_for(&new_slot.run_id, &new_slot.member)
            .is_some()
    }) {
        abort_and_unprepare_orphan_slot(peer, &new_slot).await;
    }
    false
}

async fn any_partition_running(peer: &Arc<dyn GroupPeer>, map: &PartitionMap) -> bool {
    for slot in &map.slots {
        if let Ok(val) = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_PROGRESS_READ.name.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await
            && let Ok(progress) = serde_json::from_value::<RunProgress>(val)
            && progress.lifecycle == Lifecycle::Running
        {
            return true;
        }
    }
    false
}

async fn all_partitions_finished(peer: &Arc<dyn GroupPeer>, map: &PartitionMap) -> bool {
    if map.slots.is_empty() {
        return false;
    }
    for slot in &map.slots {
        let Ok(val) = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_PROGRESS_READ.name.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await
        else {
            return false;
        };
        let Ok(progress) = serde_json::from_value::<RunProgress>(val) else {
            return false;
        };
        if progress.lifecycle != Lifecycle::Finished {
            return false;
        }
    }
    true
}

async fn prepare_and_start_added_partition(
    crawl_id: &RunId,
    new_map: &PartitionMap,
    new_slot: &PartitionSlot,
    held_for_new: &[String],
    params: &CrawlStartParams,
    peer: &Arc<dyn GroupPeer>,
    clock: Clock,
) -> bool {
    let prepared = PreparedPartition {
        crawl_id: crawl_id.clone(),
        partition: new_slot.partition,
        run_id: new_slot.run_id.clone(),
        map: new_map.clone(),
        initial_seeds: Vec::new(),
        initial_held_domains: held_for_new.to_vec(),
    };
    let prepared_payload =
        serde_json::to_value(&prepared).expect("invariant: PreparedPartition encodes");
    let mut prepare_response = None;
    for attempt in 0..30_u32 {
        if let Ok(resp) = peer
            .call_member_extension(
                new_slot.member.clone(),
                new_slot.peer_address.clone(),
                PEER_PREPARE_MEMBER.to_owned(),
                prepared_payload.clone(),
            )
            .await
        {
            prepare_response = Some(resp);
            break;
        }
        if attempt + 1 < 30 {
            clock.sleep(Duration::from_millis(100)).await;
        }
    }
    let Some(prepare_response) = prepare_response else {
        best_effort_unprepare_slot(peer, new_slot).await;
        return false;
    };
    let include_marker = prepare_response_supports_marker(&prepare_response);
    let member_params = build_member_start_params(params, &new_slot.run_id, include_marker);
    let started = peer
        .call_member_rpc(
            new_slot.member.clone(),
            new_slot.peer_address.clone(),
            CRAWL_START.name.to_owned(),
            serde_json::to_value(&member_params).expect("invariant: CrawlStartParams encodes"),
        )
        .await
        .is_ok();
    if !started {
        best_effort_unprepare_slot(peer, new_slot).await;
    }
    started
}

const RECONCILE_INITIAL_BACKOFF: Duration = Duration::from_millis(50);
const RECONCILE_MAX_BACKOFF: Duration = Duration::from_millis(250);
const RECONCILE_MAX_ATTEMPTS: u32 = 40;

async fn read_partition_lifecycle(
    peer: &Arc<dyn GroupPeer>,
    member: &str,
    peer_address: &str,
    run_id: &RunId,
) -> Option<Lifecycle> {
    let val = peer
        .call_member_rpc(
            member.to_owned(),
            peer_address.to_owned(),
            RUN_PROGRESS_READ.name.to_owned(),
            json!({ "run_id": run_id }),
        )
        .await
        .ok()?;
    serde_json::from_value::<RunProgress>(val)
        .ok()
        .map(|progress| progress.lifecycle)
}

pub(super) async fn send_drain_domains_with_warm_retry(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    from_member: &str,
    from_peer_address: &str,
    drain_req: &DrainDomainsRequest,
) -> Result<Vec<String>, CallError> {
    let drain_payload =
        serde_json::to_value(drain_req).expect("invariant: DrainDomainsRequest encodes");
    let call_result = match peer
        .call_member_extension(
            from_member.to_owned(),
            from_peer_address.to_owned(),
            PEER_DRAIN_DOMAINS.to_owned(),
            drain_payload.clone(),
        )
        .await
    {
        Ok(raw) => Ok(raw),
        Err(error) if is_host_handles_uninitialized(&error) => {
            warm_member_host_handles(
                peer,
                from_member,
                from_peer_address,
                &drain_req.source_run_id,
            )
            .await;
            peer.call_member_extension(
                from_member.to_owned(),
                from_peer_address.to_owned(),
                PEER_DRAIN_DOMAINS.to_owned(),
                drain_payload,
            )
            .await
        }
        Err(error) => Err(error),
    };
    match call_result {
        Ok(raw) => serde_json::from_value::<DrainDomainsResponse>(raw)
            .map(|resp| resp.handed_off)
            .map_err(|error| {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    crawl_id = %crawl_id,
                    source_run_id = %drain_req.source_run_id,
                    from_member = %from_member,
                    map_epoch = drain_req.map_epoch,
                    %error,
                    "failed decoding `partition.drain_domains` response during member addition"
                );
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("decoding `partition.drain_domains` response failed: {error}"),
                )
            }),
        Err(error) => {
            tracing::warn!(
                target: super::LOG_TARGET,
                crawl_id = %crawl_id,
                source_run_id = %drain_req.source_run_id,
                from_member = %from_member,
                map_epoch = drain_req.map_epoch,
                %error,
                "`partition.drain_domains` failed during member addition"
            );
            Err(error)
        }
    }
}

async fn reconcile_drain_batch(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    map: &PartitionMap,
    items: Vec<DomainMove>,
    reconcile_withdrawn_target: bool,
    resolved: &mut BTreeSet<ResolvedAddedKey>,
) {
    type BatchKey = (u64, u32);
    let mut grouped: BTreeMap<BatchKey, Vec<DomainMove>> = BTreeMap::new();
    for item in items {
        grouped
            .entry((item.map_epoch, item.from_partition))
            .or_default()
            .push(item);
    }
    for ((map_epoch, from_partition), group) in grouped {
        let Some(first) = group.first() else {
            continue;
        };
        let Some(source) = map.slot_for(&first.from_run_id, &first.from_member) else {
            continue;
        };
        let from_member = source.member.as_str();
        let from_addr = source.peer_address.as_str();
        if reconcile_withdrawn_target {
            let req = PublishMapRequest {
                crawl_id: crawl_id.clone(),
                map: map.clone(),
                hold_incoming_domains: Vec::new(),
                hold_incoming_from: BTreeMap::new(),
                target_run_id: None,
            };
            let published = peer
                .call_member_extension(
                    from_member.to_owned(),
                    from_addr.to_owned(),
                    PEER_PUBLISH_MAP.to_owned(),
                    serde_json::to_value(&req).expect("invariant: PublishMapRequest encodes"),
                )
                .await;
            if published.is_err() {
                continue;
            }
        }
        let drain_req = DrainDomainsRequest {
            crawl_id: crawl_id.clone(),
            source_run_id: first.from_run_id.clone(),
            source_partition: from_partition,
            map_epoch,
            moves: group,
            reconcile_withdrawn_target,
        };
        if let Ok(handed_off) =
            send_drain_domains_with_warm_retry(peer, crawl_id, from_member, from_addr, &drain_req)
                .await
        {
            let confirmed: BTreeSet<_> = handed_off.into_iter().collect();
            resolved.extend(
                drain_req
                    .moves
                    .iter()
                    .filter(|item| confirmed.contains(&item.domain_key))
                    .map(resolved_added_key),
            );
        }
    }
}

pub(in crate::coordinator) fn ensure_added_handoff_reconciler(
    state: Arc<State>,
    crawl_id: RunId,
    ctx: &GroupMembershipContext,
) {
    ensure_added_handoff_reconciler_with_handles(
        state,
        crawl_id,
        Arc::clone(&ctx.peer),
        ctx.clock,
        &ctx.task_starter,
        false,
    );
}

pub(super) fn wake_or_spawn_added_handoff_reconciler(
    state: &Arc<State>,
    crawl_id: &RunId,
    ctx: Option<&GroupMembershipContext>,
) {
    if !state.has_pending_added_handoffs(crawl_id) {
        state.wake_reconciler(crawl_id);
        return;
    }
    if let Some(ctx) = ctx {
        ensure_added_handoff_reconciler_with_handles(
            Arc::clone(state),
            crawl_id.clone(),
            Arc::clone(&ctx.peer),
            ctx.clock,
            &ctx.task_starter,
            true,
        );
    } else if let Some((peer, clock, starter)) = state.reconciler_handles() {
        ensure_added_handoff_reconciler_with_handles(
            Arc::clone(state),
            crawl_id.clone(),
            peer,
            clock,
            &starter,
            true,
        );
    } else {
        state.wake_reconciler(crawl_id);
    }
}

fn ensure_added_handoff_reconciler_with_handles(
    state: Arc<State>,
    crawl_id: RunId,
    peer: Arc<dyn GroupPeer>,
    clock: Clock,
    starter: &TaskStarter,
    run_immediately: bool,
) {
    let Some((reconciler_id, mut control_rx)) = state.ensure_reconciler_channel(&crawl_id) else {
        return;
    };
    let task_starter = starter.clone();
    starter.spawn(async move {
        let mut attempts = 0_u32;
        let mut backoff = RECONCILE_INITIAL_BACKOFF;
        let mut run_now = run_immediately;
        loop {
            let woken_by_change = if run_now {
                run_now = false;
                if task_starter.is_cancelled() {
                    state.finish_cancelled_reconciler(&crawl_id, reconciler_id);
                    break;
                }
                true
            } else {
                tokio::select! {
                    () = task_starter.cancelled() => {
                        state.finish_cancelled_reconciler(&crawl_id, reconciler_id);
                        break;
                    }
                    changed = control_rx.changed() => {
                        if changed.is_err() || *control_rx.borrow() == ReconcileControl::Cancelled {
                            state.finish_cancelled_reconciler(&crawl_id, reconciler_id);
                            break;
                        }
                        true
                    }
                    () = clock.sleep(backoff) => false,
                }
            };
            let observed_seq = match *control_rx.borrow_and_update() {
                ReconcileControl::Active(seq) => seq,
                ReconcileControl::Cancelled => {
                    state.finish_cancelled_reconciler(&crawl_id, reconciler_id);
                    break;
                }
            };
            if woken_by_change {
                backoff = RECONCILE_INITIAL_BACKOFF;
            }
            let (has_remaining, made_progress) =
                reconcile_added_handoffs_once(&state, &peer, &crawl_id).await;
            if !has_remaining {
                if state.try_finish_reconciler(&crawl_id, reconciler_id, observed_seq, false) {
                    break;
                }
                attempts = 0;
                backoff = RECONCILE_INITIAL_BACKOFF;
                run_now = true;
                continue;
            }
            if made_progress {
                attempts = 0;
                backoff = RECONCILE_INITIAL_BACKOFF;
            } else {
                if !woken_by_change {
                    attempts = attempts.saturating_add(1);
                    if attempts >= RECONCILE_MAX_ATTEMPTS {
                        if state.try_finish_reconciler(&crawl_id, reconciler_id, observed_seq, true)
                        {
                            tracing::warn!(
                                target: super::LOG_TARGET,
                                crawl_id = %crawl_id,
                                attempts,
                                "member-addition handoff reconciliation exhausted bounded retries; leaving un-drained domains fenced"
                            );
                            break;
                        }
                        attempts = 0;
                        backoff = RECONCILE_INITIAL_BACKOFF;
                        run_now = true;
                        continue;
                    }
                }
                backoff = backoff.saturating_mul(2).min(RECONCILE_MAX_BACKOFF);
            }
        }
    });
}

async fn reconcile_withdrawn_source_item(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    target: &PartitionSlot,
    source: &str,
    partition: u32,
    item: &DomainMove,
) -> bool {
    let activate = ActivateDomainRequest {
        crawl_id: crawl_id.clone(),
        from_member: source.to_owned(),
        from_partition: partition,
        target_run_id: target.run_id.clone(),
        member: target.member.clone(),
        domain_key: item.domain_key.clone(),
        map_epoch: item.map_epoch,
        reconcile_withdrawn_source: true,
    };
    peer.call_member_extension(
        target.member.clone(),
        target.peer_address.clone(),
        PEER_ACTIVATE_DOMAIN.to_owned(),
        serde_json::to_value(&activate).expect("invariant: ActivateDomainRequest encodes"),
    )
    .await
    .is_ok_and(|reply| activate.confirm(&reply).is_ok())
}

/// Either end can hold the last copy after a lost drain reply. Each
/// withdrawn Partition needs confirmation or a completed archive, and
/// an archive alone never proves that the current owner received the domain.
async fn confirm_withdrawn_transfer(
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    item: &DomainMove,
) -> bool {
    let owner = record.map.owner_of(&item.domain_key);
    let source = reconcile_withdrawn_source_item(
        peer,
        &record.crawl_id,
        owner,
        &item.from_member,
        item.from_partition,
        item,
    )
    .await;
    if owner.member == item.to_member && owner.run_id == item.to_run_id {
        return source;
    }
    let archived = |member: &str, partition: u32, run: &RunId| {
        record.departed.iter().any(|entry| {
            entry.member == member && entry.partition == partition && entry.run_id == *run
        })
    };
    if !source && !archived(&item.from_member, item.from_partition, &item.from_run_id) {
        return false;
    }
    if source && archived(&item.to_member, item.to_partition, &item.to_run_id) {
        return true;
    }
    reconcile_withdrawn_source_item(
        peer,
        &record.crawl_id,
        owner,
        &item.to_member,
        item.to_partition,
        item,
    )
    .await
}

type ResolvedAddedKey = (u64, u32, u32, String);

fn resolved_added_key(item: &DomainMove) -> ResolvedAddedKey {
    (
        item.map_epoch,
        item.from_partition,
        item.to_partition,
        item.domain_key.clone(),
    )
}

async fn drain_outstanding_moves(
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    domains: Vec<DomainMove>,
) -> BTreeSet<ResolvedAddedKey> {
    let crawl_id = &record.crawl_id;
    let current_map = &record.map;
    let mut resolved: BTreeSet<ResolvedAddedKey> = BTreeSet::new();
    let mut retry_live = Vec::new();
    let mut withdrawn_target = Vec::new();
    let mut lifecycle_cache: BTreeMap<RunId, Option<Lifecycle>> = BTreeMap::new();

    for item in domains {
        let key = resolved_added_key(&item);
        let from_slot = current_map.slot_for(&item.from_run_id, &item.from_member);
        let to_slot = current_map.slot_for(&item.to_run_id, &item.to_member);
        match (from_slot, to_slot) {
            (Some(_), None) => {
                withdrawn_target.push(item);
            }
            (None, _) => {
                if confirm_withdrawn_transfer(peer, record, &item).await {
                    resolved.insert(key);
                }
            }
            (Some(_), Some(to)) => {
                let to_lc = if let Some(cached) = lifecycle_cache.get(&to.run_id) {
                    *cached
                } else {
                    let lc =
                        read_partition_lifecycle(peer, &to.member, &to.peer_address, &to.run_id)
                            .await;
                    lifecycle_cache.insert(to.run_id.clone(), lc);
                    lc
                };
                if let Some(lc) = to_lc
                    && !matches!(lc, Lifecycle::Running | Lifecycle::Finished)
                {
                    // A stopped or paused target is not a confirmation.
                    // Keep the transfer for a later recovery.
                    continue;
                }
                retry_live.push(item);
            }
        }
    }

    reconcile_drain_batch(
        peer,
        crawl_id,
        current_map,
        withdrawn_target,
        true,
        &mut resolved,
    )
    .await;
    reconcile_drain_batch(
        peer,
        crawl_id,
        current_map,
        retry_live,
        false,
        &mut resolved,
    )
    .await;

    resolved
}

async fn reconcile_added_handoffs_once(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
) -> (bool, bool) {
    let mut pending = state.pending_added_handoffs(crawl_id);
    if pending.is_empty() {
        return (false, false);
    }
    let Some(record) = state.get_known(crawl_id) else {
        state.clear_pending_added_handoffs(crawl_id);
        return (false, true);
    };
    // A restart may race election or lose leadership, including when
    // publication succeeded and only drains remain.
    if !matches!(peer.is_lead().await, Ok(true)) {
        return (true, false);
    }
    // A prior sweep may have finished the only transfer blocking this
    // member. The next sweep publishes its new assignment before draining.
    if pending.publication.is_none() {
        for member in &pending.deferred {
            if resume_join(state, peer, crawl_id, member).await {
                return (state.has_pending_added_handoffs(crawl_id), true);
            }
        }
    }
    let current_map = &record.map;
    let published = pending.publication.is_some();
    if published {
        if let Err(error) = publish_assignment(state, Some(peer), crawl_id, current_map).await {
            tracing::warn!(target: super::LOG_TARGET, %crawl_id, %error, "could not republish the Partition assignment");
            return (true, false);
        }
        pending = state.pending_added_handoffs(crawl_id);
        if pending.publication.is_some()
            || state
                .get_known(crawl_id)
                .is_none_or(|latest| latest.map.map_epoch != current_map.map_epoch)
        {
            return (true, true);
        }
    }
    let resolved = drain_outstanding_moves(peer, &record, pending.domains).await;
    if resolved.is_empty() {
        return (state.has_pending_added_handoffs(crawl_id), published);
    }
    // A later assignment may have added work while these RPCs were
    // outstanding. Never acknowledge a different owner's transfer.
    let epoch = current_map.map_epoch;
    match state
        .commit_known_record(crawl_id, move |current, pending| {
            if current.map.map_epoch != epoch {
                return !pending.is_empty();
            }
            pending
                .domains
                .retain(|item| !resolved.contains(&resolved_added_key(item)));
            !pending.is_empty()
        })
        .await
    {
        Ok((remaining, _)) => (remaining, true),
        Err(error) => {
            tracing::warn!(target: super::LOG_TARGET, %crawl_id, %error, "could not persist confirmed domain transfers");
            (true, false)
        }
    }
}

/// Store hydration and Group connection can finish in either order. The
/// existing per-crawl reconciler bounds retries and coalesces wakeups.
pub(in crate::coordinator) fn resume_publications(state: &Arc<State>) {
    let Some((peer, clock, starter)) = state.reconciler_handles() else {
        return;
    };
    let pending: Vec<_> = state
        .registry
        .read()
        .pending_added_handoffs
        .iter()
        .filter(|(_, pending)| !pending.is_empty())
        .map(|(id, _)| id.clone())
        .collect();
    for crawl_id in pending {
        ensure_added_handoff_reconciler_with_handles(
            Arc::clone(state),
            crawl_id,
            Arc::clone(&peer),
            clock,
            &starter,
            false,
        );
    }
}

impl GroupMembershipHook for PartitionMembershipHook {
    fn prepare_resume(
        &self,
        run_id: &RunId,
        settings: &goodfetch_engine::settings::Resolved,
    ) -> Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>> {
        Arc::clone(&self.0).prepare_resume_partition(run_id.clone(), settings)
    }

    fn bind_peer(&self, peer: Option<std::sync::Weak<dyn GroupPeer>>) {
        self.0.host.lock().peer_weak = peer;
        if self.0.hydrated.initialized() {
            resume_publications(&self.0);
        }
    }

    fn bind_stores(
        &self,
        engine: &goodfetch_engine::EngineContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let state = Arc::clone(&self.0);
        let store = engine
            .user_store(&STORE)
            .expect("invariant: Partitioned crawl contribution registers its store");
        state.bind_store(store.clone());
        state.remember_engine(engine);
        Box::pin(async move {
            if let Err(error) = state.hydrate().await {
                tracing::error!(target: super::LOG_TARGET, %error, "could not restore Partition ownership");
            }
        })
    }

    fn on_member_added(
        &self,
        member: String,
        peer_address: String,
        ctx: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            if let Err(error) = state.remember_membership_context(&ctx).await {
                tracing::error!(target: super::LOG_TARGET, %error, "could not restore Partitions for membership change");
                return;
            }
            let local_member = ctx.peer.member_name();
            for record in state.all_known_crawls() {
                for slot in &record.map.slots {
                    if slot.member == local_member {
                        let _ = state.resolve_run_folder(&slot.run_id).await;
                    }
                }
                let id = record.crawl_id;
                let added =
                    add_partition(&state, &ctx.peer, &id, &member, peer_address.clone(), false)
                        .await;
                let remaining = if added {
                    reconcile_added_handoffs_once(&state, &ctx.peer, &id)
                        .await
                        .0
                } else {
                    state.has_pending_added_handoffs(&id)
                };
                if remaining {
                    ensure_added_handoff_reconciler(Arc::clone(&state), id, &ctx);
                }
            }
        })
    }

    fn on_member_removed(
        &self,
        member: String,
        ctx: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            if let Err(error) = state.remember_membership_context(&ctx).await {
                tracing::error!(target: super::LOG_TARGET, %error, "could not restore Partitions for membership change");
                return;
            }
            for record in state.all_known_crawls() {
                if let Err(error) = remove_member(
                    &state,
                    Some(&ctx.peer),
                    &record.crawl_id,
                    &member,
                    Vec::new(),
                    BTreeMap::new(),
                )
                .await
                {
                    tracing::error!(target: super::LOG_TARGET, %error, "could not commit and publish the removed Partition");
                }
                wake_or_spawn_added_handoff_reconciler(&state, &record.crawl_id, Some(&ctx));
            }
        })
    }

    fn on_removal_drain(
        &self,
        member: String,
        deadline: tokio::time::Instant,
        ctx: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = Vec<RunId>> + Send>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            if let Err(error) = state.remember_membership_context(&ctx).await {
                tracing::error!(target: super::LOG_TARGET, %error, "could not restore Partitions for removal");
                return Vec::new();
            }
            let local_partitions = state.local_partitions_for_member(&member);

            let mut handled_runs = Vec::with_capacity(local_partitions.len());
            for (crawl_id, part_run_id, part_idx) in local_partitions {
                let _ = state.resolve_run_folder(&part_run_id).await;
                handled_runs.push(part_run_id.clone());
                drain_local_partition_for_removal(
                    &state,
                    &ctx,
                    &crawl_id,
                    &member,
                    part_idx,
                    &part_run_id,
                    deadline,
                )
                .await;
            }
            handled_runs
        })
    }
}

async fn archive_finished_crawl_departure(
    state: &State,
    ctx: &GroupMembershipContext,
    crawl_id: &RunId,
    member: &str,
    part_idx: u32,
    part_run_id: &RunId,
    old_map: &PartitionMap,
) {
    if let Err(error) = ctx
        .peer
        .call_lead_extension(
            PEER_REMOVE_MEMBER_MAP.to_owned(),
            serde_json::to_value(RemoveMemberMapRequest {
                crawl_id: crawl_id.clone(),
                member: member.to_owned(),
                hold_by_member: BTreeMap::new(),
                moving_domains: Vec::new(),
                from_removal_drain: false,
                confirm_fenced: Vec::new(),
            })
            .expect("invariant: RemoveMemberMapRequest encodes"),
        )
        .await
    {
        tracing::warn!(
            target: super::LOG_TARGET,
            crawl_id = %crawl_id,
            run_id = %part_run_id,
            %error,
            "failed removing member from finished Partitioned crawl map"
        );
    }
    archive_departing_partition(
        state,
        &ctx.peer,
        crawl_id,
        part_idx,
        member,
        part_run_id,
        old_map.slot(part_idx).map(|s| s.peer_address.as_str()),
    )
    .await;
}

async fn drain_local_partition_for_removal(
    state: &State,
    ctx: &GroupMembershipContext,
    crawl_id: &RunId,
    member: &str,
    part_idx: u32,
    part_run_id: &RunId,
    deadline: tokio::time::Instant,
) {
    let Some(record) = state.get_known(crawl_id) else {
        return;
    };
    let old_map = record.map.clone();
    if !state.runtime.is_live(part_run_id).await
        && all_partitions_finished(&ctx.peer, &old_map).await
    {
        archive_finished_crawl_departure(
            state,
            ctx,
            crawl_id,
            member,
            part_idx,
            part_run_id,
            &old_map,
        )
        .await;
        return;
    }
    // Seal open Run-state batch and enumerate all in-memory + persisted domains
    // BEFORE publishing the removal map and computing moves (ADRs 0054 and 0142).
    let sealed_domains = match state.try_seal_and_list_domains(part_run_id).await {
        Ok(listed) => listed,
        Err(error) => {
            tracing::warn!(
                target: super::LOG_TARGET,
                crawl_id = %crawl_id,
                run_id = %part_run_id,
                %error,
                "failed listing domains during removal drain; skipping archival for `runs adopt`"
            );
            state.flush_run_state(part_run_id).await;
            return;
        }
    };
    let mut domains: BTreeSet<String> =
        state.known_domains_of(crawl_id).await.into_iter().collect();
    domains.extend(sealed_domains);
    let domain_list: Vec<String> = domains.into_iter().collect();

    let Some(new_map) =
        request_removal_map(&ctx.peer, crawl_id, member, &old_map, &domain_list).await
    else {
        state.flush_run_state(part_run_id).await;
        return;
    };
    let moves: Vec<_> = compute_moves(&old_map, &new_map, &domain_list)
        .into_iter()
        .filter(|mv| mv.from_member == member)
        .collect();

    if !fence_and_confirm_removal_moves(
        state,
        &ctx.peer,
        crawl_id,
        member,
        part_run_id,
        new_map.map_epoch,
        &moves,
    )
    .await
    {
        state.flush_run_state(part_run_id).await;
        return;
    }

    let now = ctx.clock.now();
    if now >= deadline {
        state.flush_run_state(part_run_id).await;
        return;
    }
    let remaining = deadline.saturating_duration_since(now);
    let expected_moves = moves.len();
    let handoff_fut = execute_domain_handoffs(
        state,
        &ctx.peer,
        &ctx.run_index,
        &ctx.clock,
        crawl_id,
        part_run_id,
        part_idx,
        new_map.map_epoch,
        moves,
        HandoffOrigin::RemovalDrain,
    );
    let timed = tokio::select! {
        res = handoff_fut => Some(res),
        () = ctx.clock.sleep(remaining) => None,
    };
    finish_removal_drain(
        state,
        ctx,
        crawl_id,
        member,
        part_idx,
        part_run_id,
        &old_map,
        deadline,
        expected_moves,
        timed,
    )
    .await;
}

async fn request_removal_map(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    member: &str,
    old_map: &PartitionMap,
    domain_list: &[String],
) -> Option<PartitionMap> {
    let hold_by_member = map_without_member(old_map, member)
        .map(|new_map| removal_holds(old_map, &new_map, member, domain_list, BTreeMap::new()))
        .unwrap_or_default();
    // Ask Lead Daemon to publish a new map without `member` and fence incoming
    // domains on their new owners.
    let raw = peer
        .call_lead_extension(
            PEER_REMOVE_MEMBER_MAP.to_owned(),
            serde_json::to_value(RemoveMemberMapRequest {
                crawl_id: crawl_id.clone(),
                member: member.to_owned(),
                hold_by_member,
                moving_domains: domain_list.to_vec(),
                from_removal_drain: true,
                confirm_fenced: Vec::new(),
            })
            .expect("invariant: RemoveMemberMapRequest encodes"),
        )
        .await
        .ok()?;
    serde_json::from_value::<RemoveMemberMapResponse>(raw)
        .ok()
        .map(|resp| resp.map)
}

async fn fence_and_confirm_removal_moves(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    member: &str,
    part_run_id: &RunId,
    map_epoch: u64,
    moves: &[DomainMove],
) -> bool {
    if moves.is_empty() {
        return true;
    }
    let move_domains: Vec<String> = moves.iter().map(|m| m.domain_key.clone()).collect();
    state.fence_live_domains(part_run_id, move_domains).await;
    let fenced_moves: Vec<FencedDomainMove> = moves
        .iter()
        .map(|mv| FencedDomainMove {
            domain_key: mv.domain_key.clone(),
            from_member: member.to_owned(),
            to_member: mv.to_member.clone(),
            map_epoch,
        })
        .collect();
    if confirm_fenced_removals(peer, crawl_id, member, fenced_moves)
        .await
        .is_err()
    {
        return false;
    }
    for mv in moves {
        trace_fence_domain(&mv.domain_key, member, &mv.to_member, map_epoch);
    }
    true
}

async fn confirm_fenced_removals(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    member: &str,
    confirm_fenced: Vec<FencedDomainMove>,
) -> Result<(), CallError> {
    if confirm_fenced.is_empty() {
        return Ok(());
    }
    let _ = peer
        .call_lead_extension(
            PEER_REMOVE_MEMBER_MAP.to_owned(),
            serde_json::to_value(RemoveMemberMapRequest {
                crawl_id: crawl_id.clone(),
                member: member.to_owned(),
                hold_by_member: BTreeMap::new(),
                moving_domains: Vec::new(),
                from_removal_drain: true,
                confirm_fenced,
            })
            .expect("invariant: RemoveMemberMapRequest encodes"),
        )
        .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "removal drain archival helper receiving state, membership context, partition identifiers and handoff result"
)]
async fn finish_removal_drain(
    state: &State,
    ctx: &GroupMembershipContext,
    crawl_id: &RunId,
    member: &str,
    part_idx: u32,
    part_run_id: &RunId,
    old_map: &PartitionMap,
    deadline: tokio::time::Instant,
    expected_moves: usize,
    timed: Option<Result<Vec<String>, CallError>>,
) {
    if matches!(timed, Some(Ok(ref handed_off)) if handed_off.len() == expected_moves) {
        // Wait (bounded by `deadline`) for the emptied Partition to reach
        // `Lifecycle::Finished` before returning to `runs.drain`, then archive
        // its final outputs on Lead (ADR 0054).
        state
            .wait_until_not_live(part_run_id, &ctx.clock, deadline)
            .await;
        archive_departing_partition(
            state,
            &ctx.peer,
            crawl_id,
            part_idx,
            member,
            part_run_id,
            old_map.slot(part_idx).map(|s| s.peer_address.as_str()),
        )
        .await;
    } else {
        match timed {
            Some(Err(ref error)) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    run_id = %part_run_id,
                    %error,
                    "removal drain handoff failed; skipping archival for `runs adopt`"
                );
            }
            Some(Ok(ref handed_off)) => {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    run_id = %part_run_id,
                    handed_off = handed_off.len(),
                    expected_moves,
                    "removal drain did not ack all domain moves; skipping archival for `runs adopt`"
                );
            }
            None => {}
        }
        // Grace period expired or handoff was incomplete: seal Run state so
        // `runs adopt` completes the rest from the kept volume (ADR 0054).
        state.flush_run_state(part_run_id).await;
    }
}

/// Archives a departing Partition's final `RunReport`, `RunUsage`,
/// `DatasetList`, and committed `DatasetRecord`s on the Lead Daemon so
/// post-removal aggregation preserves all committed work (ADR 0054).
async fn archive_departing_partition(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    partition: u32,
    member: &str,
    run_id: &RunId,
    self_peer_address: Option<&str>,
) {
    let mut report: Option<RunReport> = None;
    let mut usage = RunUsage::default();
    let mut datasets = Vec::new();
    if let Some(addr) = self_peer_address {
        if let Ok(val) = peer
            .call_member_rpc(
                member.to_owned(),
                addr.to_owned(),
                RUN_REPORT.name.to_owned(),
                json!({ "run_id": run_id }),
            )
            .await
            && let Ok(parsed) = serde_json::from_value::<RunReport>(val)
        {
            usage = parsed.usage.clone();
            report = Some(parsed);
        } else if let Ok(val) = peer
            .call_member_rpc(
                member.to_owned(),
                addr.to_owned(),
                RUN_USAGE.name.to_owned(),
                json!({ "run_id": run_id }),
            )
            .await
            && let Ok(parsed) = serde_json::from_value::<RunUsage>(val)
        {
            usage = parsed;
        }
        if let Ok(val) = peer
            .call_member_rpc(
                member.to_owned(),
                addr.to_owned(),
                DATASET_LIST.name.to_owned(),
                json!({ "run_id": run_id }),
            )
            .await
            && let Ok(list) = serde_json::from_value::<DatasetList>(val)
        {
            datasets = list.datasets;
        }
    }
    let mut records: BTreeMap<String, Vec<DatasetRecord>> = BTreeMap::new();
    if let Some(folder) = state.resolve_run_folder(run_id).await {
        let db_path = folder.join(RUN_FILE);
        let per_major = state.per_major();
        let dataset_names: Vec<String> = datasets.iter().map(|d| d.name.clone()).collect();
        records = state
            .run_blocking(move || {
                read_partition_records_offline(&db_path, per_major.as_deref(), &dataset_names)
            })
            .await;
    }
    let archived = ArchivedPartition {
        partition,
        member: member.to_owned(),
        run_id: run_id.clone(),
        report,
        usage,
        datasets,
        records,
    };
    let _ = peer
        .call_lead_extension(
            PEER_ARCHIVE_PARTITION.to_owned(),
            serde_json::to_value(ArchivePartitionRequest {
                crawl_id: crawl_id.clone(),
                archived,
            })
            .expect("invariant: ArchivePartitionRequest encodes"),
        )
        .await;
}
