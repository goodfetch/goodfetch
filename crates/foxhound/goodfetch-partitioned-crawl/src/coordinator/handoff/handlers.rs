//! Peer requests for domain handoff.
//!
//! Size: a peer may repeat any request after losing its reply. The handlers
//! validate the same assignment epoch and source identity before changing
//! local ownership or reporting success.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_crawl::partition::DomainHandoffSnapshot;
use goodfetch_engine::{CallError, GroupPeer, PeerExtensionAnswer, PeerExtensionHandler, RunIndex};
use goodfetch_protocol::group::LeadEpoch;
use goodfetch_protocol::home::{RUN_FILE, RUN_INDEX};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Lifecycle, RUN_BUSY, RUN_PROGRESS_READ, RunDetails, RunId, RunProgress,
};
use serde_json::{Value, json};

use super::membership::{
    send_drain_domains_with_warm_retry, wake_or_spawn_added_handoff_reconciler,
};
use super::{
    HandoffInstall, HandoffOrigin, execute_domain_handoffs, publish_assignment,
    reconcile_withdrawn_target_moves, remove_member,
};
use crate::coordinator::{
    HOST_HANDLES_UNINITIALIZED, Incoming, PEER_REGISTER, State, registration_payload,
    warm_member_host_handles,
};
use crate::handoff::{
    ActivateDomainRequest, ArchivePartitionRequest, DomainMove, DrainDomainsRequest,
    DrainDomainsResponse, EndedSourceError, ForwardStatusRequest, HandoffDomainRequest,
    HandoffDomainResponse, ListDomainsRequest, ListDomainsResponse, PublishMapRequest,
    RemoveMemberMapRequest, RemoveMemberMapResponse, ReportIncompleteForwardRequest,
    RerouteAdoptedDomainRequest, RerouteAdoptedDomainResponse, ResolveForwardOwnerReason,
    ResolveForwardOwnerRequest, ResolveForwardOwnerResponse, TransferredRefetchStop,
    delete_refetch_stops_atomic, insert_transferred_refetch_stops_atomic,
    install_ended_domain_snapshot, trace_ack_handoff, trace_admit_domain,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ActivatedHandoffKey, PublicationSource};

pub(in crate::coordinator) struct PublishMapHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for PublishMapHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: PublishMapRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.publish_map` payload: {error}"),
                )
            })?;
            state.hydrate().await?;
            let mut incoming = if let Some(target) = req.target_run_id
                && !req.hold_incoming_domains.is_empty()
            {
                let domains = req
                    .hold_incoming_domains
                    .into_iter()
                    .map(|domain| {
                        let source = req.hold_incoming_from.get(&domain).cloned();
                        (domain, source)
                    })
                    .collect();
                Some(Incoming {
                    target,
                    reserved: None,
                    domains,
                    epoch: req.map.map_epoch,
                })
            } else {
                None
            };
            // Serialize overlapping publications with activation in a stable
            // domain order. No peer call runs while the locks are held.
            let locks: Vec<_> = incoming
                .as_ref()
                .into_iter()
                .flat_map(|hold| {
                    hold.domains
                        .keys()
                        .map(String::as_str)
                        .map(state.handoff_locks.for_run(&hold.target))
                })
                .collect();
            let mut guards = Vec::with_capacity(locks.len());
            for lock in &locks {
                guards.push(lock.lock().await);
            }
            if let Some(hold) = &mut incoming {
                // A concurrent activation may need the same mailbox while
                // holding the domain lock. Reserve only after taking the locks.
                hold.reserved = state.runtime.reserve_incoming_hold(&hold.target).await?;
            }
            let effective_epoch = state
                .apply_published_map(&req.crawl_id, req.map, incoming)
                .await?;
            Ok(json!({ "ok": true, "map_epoch": effective_epoch }))
        })
    }
}

pub(in crate::coordinator) struct DrainDomainsHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for DrainDomainsHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: DrainDomainsRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.drain_domains` payload: {error}"),
                )
            })?;
            let Some((peer, run_index, clock)) = state.handoff_handles() else {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "{HOST_HANDLES_UNINITIALIZED} for `partition.drain_domains` on `{}`",
                        req.source_run_id
                    ),
                ));
            };
            let handed_off = if req.reconcile_withdrawn_target {
                reconcile_withdrawn_target_moves(
                    &state,
                    &run_index,
                    &req.crawl_id,
                    &req.source_run_id,
                    req.map_epoch,
                    req.moves,
                )
                .await?
            } else {
                execute_domain_handoffs(
                    &state,
                    &peer,
                    &run_index,
                    &clock,
                    &req.crawl_id,
                    &req.source_run_id,
                    req.source_partition,
                    req.map_epoch,
                    req.moves,
                    HandoffOrigin::Rebalance,
                )
                .await?
            };
            Ok(serde_json::to_value(DrainDomainsResponse { handed_off })
                .expect("invariant: DrainDomainsResponse encodes"))
        })
    }
}

pub(in crate::coordinator) struct HandoffDomainHandler(pub(in crate::coordinator) Arc<State>);

async fn install_offline_adopted_domain(
    state: &State,
    target_run_id: &RunId,
    snapshot: DomainHandoffSnapshot,
) -> Result<bool, CallError> {
    let Some(folder) = state.resolve_run_folder(target_run_id).await else {
        if state.per_major().is_none() {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "{HOST_HANDLES_UNINITIALIZED} for offline adopt into Partition `{target_run_id}`"
                ),
            ));
        }
        return Ok(false);
    };
    let run_file = folder.join(RUN_FILE);
    let per_major = state.per_major();
    let clock = state.clock();
    for attempt in 0..50_u32 {
        let target_path = run_file.clone();
        let target_per_major = per_major.clone();
        let snap = snapshot.clone();
        match state
            .run_blocking(move || {
                install_ended_domain_snapshot(&target_path, target_per_major.as_deref(), &snap)
            })
            .await
        {
            Ok(()) => return Ok(true),
            Err(EndedSourceError::NotEnded {
                lifecycle: Lifecycle::Running,
            }) if attempt + 1 < 50 && !state.runtime.is_live(target_run_id).await => {
                let Some(clock) = clock else {
                    return Ok(false);
                };
                clock.sleep(Duration::from_millis(20)).await;
            }
            Err(EndedSourceError::NotEnded { .. } | EndedSourceError::FencedDomain(_)) => {
                return Ok(false);
            }
            Err(error) => {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "offline handoff install into ended Partition `{target_run_id}` (`{}`) failed: {error}",
                        run_file.display()
                    ),
                ));
            }
        }
    }
    Ok(false)
}

async fn commit_handoff_snapshot_or_offline(
    state: &State,
    key: &ActivatedHandoffKey,
    snapshot: DomainHandoffSnapshot,
    initially_live: bool,
    offline_adopt_eligible: bool,
) -> Result<Option<usize>, CallError> {
    let target = &key.target_run_id;
    let live = if initially_live {
        state
            .install_domain_handoff_if_live(target, snapshot.clone())
            .await?
    } else {
        HandoffInstall::TargetNotLive
    };
    let installed = match live {
        HandoffInstall::Installed(count) => count,
        HandoffInstall::TargetNotLive
            if offline_adopt_eligible
                && install_offline_adopted_domain(state, target, snapshot).await? =>
        {
            0
        }
        HandoffInstall::TargetNotLive => return Ok(None),
    };
    state.record_install(key, matches!(live, HandoffInstall::TargetNotLive));
    state.record_held_incoming_fences(
        target,
        key.map_epoch,
        [(key.domain_key.clone(), Some(key.from_member.clone()))],
        true,
    );
    Ok(Some(installed))
}

fn decline_handoff(req: &HandoffDomainRequest, reason: &str) -> Value {
    tracing::warn!(
        target: super::LOG_TARGET,
        crawl_id = %req.crawl_id,
        target_run_id = %req.to_run_id,
        domain = %req.snapshot.domain_key,
        map_epoch = req.map_epoch,
        reason,
        "declining domain handoff"
    );
    serde_json::to_value(HandoffDomainResponse {
        acked: false,
        map_epoch: req.map_epoch,
        installed: 0,
        already_activated: false,
        already_acked: false,
    })
    .expect("invariant: HandoffDomainResponse encodes")
}

impl PeerExtensionHandler for HandoffDomainHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: HandoffDomainRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.handoff_domain` payload: {error}"),
                )
            })?;
            handle_handoff_domain(&state, req).await
        })
    }
}

fn reply_to_activated_handoff(req: &HandoffDomainRequest, epoch: u64) -> Result<Value, CallError> {
    let domain_key = &req.snapshot.domain_key;
    if epoch > req.map_epoch {
        // A negative acknowledgement reroutes pending work away from
        // this live owner. Stop the stale adoption before it can do so.
        if req.adopted && !req.snapshot.pending.is_empty() {
            return Err(CallError::new(
                &RUN_BUSY,
                format!(
                    "Partition `{}` already activated `{domain_key}` at epoch {epoch}. Retry `runs adopt` with the current assignment.",
                    req.to_run_id
                ),
                &RunDetails {
                    run_id: req.to_run_id.clone(),
                    path: None,
                },
            ));
        }
        return Ok(decline_handoff(req, "newer transfer already activated"));
    }
    Ok(serde_json::to_value(HandoffDomainResponse {
        acked: true,
        map_epoch: req.map_epoch,
        installed: 0,
        already_activated: true,
        already_acked: true,
    })
    .expect("invariant: HandoffDomainResponse encodes"))
}

async fn handle_handoff_domain(
    state: &State,
    req: HandoffDomainRequest,
) -> Result<Value, CallError> {
    let domain_key = req.snapshot.domain_key.clone();
    let domain_handoff_lock = state.handoff_locks.one(&req.to_run_id, &domain_key);
    let _domain_handoff_guard = domain_handoff_lock.lock().await;
    let activated_key = ActivatedHandoffKey {
        target_run_id: req.to_run_id.clone(),
        from_member: req.from_member.clone(),
        from_partition: req.from_partition,
        domain_key: domain_key.clone(),
        map_epoch: req.map_epoch,
    };
    if let Some(epoch) = state
        .activation_epoch(&req.crawl_id, &activated_key)
        .await?
    {
        return reply_to_activated_handoff(&req, epoch);
    }
    let offline_adopt_eligible = req.adopted && req.snapshot.pending.is_empty();
    let initially_live = state.runtime.is_live(&req.to_run_id).await;
    if !initially_live && !offline_adopt_eligible {
        return Ok(decline_handoff(&req, "target Partition is not live"));
    }
    let run_index = state.run_index();
    if !req.refetch_stops.is_empty() && run_index.is_none() {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "{HOST_HANDLES_UNINITIALIZED}: cannot record {} transferred refetch stop(s) on `{}` without a Run index handle",
                req.refetch_stops.len(),
                req.to_run_id
            ),
        ));
    }
    // Step 1: Write transferred Wall allowance refetch stops to
    // `run-index.sqlite` BEFORE committing the snapshot to `run.sqlite`
    // (ADRs 0052 and 0054, #4502).
    let inserted_stop_domains = if req.refetch_stops.is_empty() {
        Vec::new()
    } else {
        install_transferred_refetch_stops(
            state,
            run_index.as_ref(),
            &req.to_run_id,
            &domain_key,
            req.refetch_stops.clone(),
        )
        .await?
    };
    // Step 2: Commit snapshot into live `run.sqlite` (with durable
    // `__goodfetch_held_incoming`), or fall back to offline install for
    // `runs adopt` when `pending.is_empty()` and the target Partition
    // is already ended (#4501).
    let result = commit_handoff_snapshot_or_offline(
        state,
        &activated_key,
        req.snapshot.clone(),
        initially_live,
        offline_adopt_eligible,
    )
    .await;
    let Ok(Some(installed)) = result else {
        rollback_inserted_refetch_stops(
            state,
            run_index.as_ref(),
            &req.to_run_id,
            &inserted_stop_domains,
        )
        .await;
        return result.map(|_| decline_handoff(&req, "target Partition cannot accept the handoff"));
    };
    state.record_domains(&req.crawl_id, [domain_key.clone()]);
    let already_acked = if req.adopted {
        state.is_acked(&activated_key)
    } else if state.record_acked(activated_key) {
        trace_ack_handoff(&domain_key, &req.from_member, &req.to_member, req.map_epoch);
        false
    } else {
        true
    };
    Ok(serde_json::to_value(HandoffDomainResponse {
        acked: true,
        map_epoch: req.map_epoch,
        installed,
        already_activated: false,
        already_acked,
    })
    .expect("invariant: HandoffDomainResponse encodes"))
}

pub(in crate::coordinator) struct ActivateDomainHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for ActivateDomainHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ActivateDomainRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.activate_domain` payload: {error}"),
                )
            })?;
            let domain_handoff_lock = state.handoff_locks.one(&req.target_run_id, &req.domain_key);
            let _domain_handoff_guard = domain_handoff_lock.lock().await;
            let activated_key = ActivatedHandoffKey {
                target_run_id: req.target_run_id.clone(),
                from_member: req.from_member.clone(),
                from_partition: req.from_partition,
                domain_key: req.domain_key.clone(),
                map_epoch: req.map_epoch,
            };
            let confirmed = state
                .activation_epoch(&req.crawl_id, &activated_key)
                .await?;
            if let Some(epoch) = confirmed {
                let activated = epoch == req.map_epoch || req.reconcile_withdrawn_source;
                return Ok(json!({ "ok": true, "activated": activated }));
            }
            if (req.reconcile_withdrawn_source && !state.is_acked(&activated_key))
                || state.has_newer_held_incoming(&req.target_run_id, &req.domain_key, req.map_epoch)
                || state.has_newer_draining_out(&req.target_run_id, &req.domain_key, req.map_epoch)
                || state.domain_moved_away_at_newer_epoch(
                    &req.crawl_id,
                    &req.target_run_id,
                    &req.domain_key,
                    req.map_epoch,
                )
                || !state.activate_installed_domain(&activated_key).await?
            {
                return Ok(json!({ "ok": true, "activated": false }));
            }
            if state
                .confirm_activation(req.crawl_id, activated_key)
                .await?
            {
                trace_admit_domain(&req.domain_key, &req.member, req.map_epoch);
            }
            Ok(json!({ "ok": true, "activated": true }))
        })
    }
}

pub(in crate::coordinator) struct RemoveMemberMapHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for RemoveMemberMapHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: RemoveMemberMapRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.remove_member_map` payload: {error}"),
                )
            })?;
            state.hydrate().await?;
            let Some(initial_record) = state.get_known(&req.crawl_id) else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{}`", req.crawl_id),
                ));
            };
            if !req.confirm_fenced.is_empty() {
                state.record_fenced_removals(&req.crawl_id, req.confirm_fenced);
                let already_fenced_domains = state.fenced_removals_for(&req.crawl_id, &req.member);
                return Ok(serde_json::to_value(RemoveMemberMapResponse {
                    map: initial_record.map,
                    already_fenced_domains,
                })
                .expect("invariant: RemoveMemberMapResponse encodes"));
            }
            let updated_record = remove_member(
                &state,
                state.peer().as_ref(),
                &req.crawl_id,
                &req.member,
                req.moving_domains,
                req.hold_by_member,
            )
            .await?;
            wake_or_spawn_added_handoff_reconciler(&state, &req.crawl_id, None);
            if !req.from_removal_drain
                && let Some(peer) = state.peer()
            {
                // Warm surviving remote members' `HostHandles` before `runs adopt`
                // delivers `partition.handoff_domain` (handles restarted Workers
                // with zero local RPCs yet, #4504).
                let local_member = peer.member_name();
                for slot in &updated_record.map.slots {
                    if slot.member != local_member {
                        warm_member_host_handles(
                            &peer,
                            &slot.member,
                            &slot.peer_address,
                            &slot.run_id,
                        )
                        .await;
                    }
                }
            }
            let already_fenced_domains = state.fenced_removals_for(&req.crawl_id, &req.member);
            Ok(serde_json::to_value(RemoveMemberMapResponse {
                map: updated_record.map,
                already_fenced_domains,
            })
            .expect("invariant: RemoveMemberMapResponse encodes"))
        })
    }
}

pub(in crate::coordinator) struct ListDomainsHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for ListDomainsHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ListDomainsRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.list_domains` payload: {error}"),
                )
            })?;
            let domains = state.try_seal_and_list_domains(&req.run_id).await?;
            state.record_domains(&req.crawl_id, domains.iter().cloned());
            Ok(serde_json::to_value(ListDomainsResponse { domains })
                .expect("invariant: ListDomainsResponse encodes"))
        })
    }
}

pub(in crate::coordinator) struct ArchivePartitionHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for ArchivePartitionHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ArchivePartitionRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.archive_partition` payload: {error}"),
                    )
                })?;
            state.hydrate().await?;
            let ((), updated) = state
                .commit_known_record(&req.crawl_id, move |record, _| {
                    if let Some(existing) = record
                        .departed
                        .iter_mut()
                        .find(|entry| entry.run_id == req.archived.run_id)
                    {
                        *existing = req.archived;
                    } else {
                        record.departed.push(req.archived);
                    }
                })
                .await?;
            if let Some(peer) = state.peer() {
                publish_assignment(&state, Some(&peer), &updated.crawl_id, &updated.map).await?;
                wake_or_spawn_added_handoff_reconciler(&state, &updated.crawl_id, None);
                let (map, record_json) = registration_payload(updated);
                for slot in &map.slots {
                    if slot.member != peer.member_name() {
                        let _ = peer
                            .call_member_extension(
                                slot.member.clone(),
                                slot.peer_address.clone(),
                                PEER_REGISTER.to_owned(),
                                record_json.clone(),
                            )
                            .await;
                    }
                }
            }
            Ok(json!({ "ok": true }))
        })
    }
}

pub(in crate::coordinator) struct RerouteAdoptedDomainHandler(
    pub(in crate::coordinator) Arc<State>,
);

async fn is_partition_slot_live(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
) -> bool {
    if slot.member == peer.member_name() {
        return state.runtime.is_live(&slot.run_id).await;
    }
    peer.call_member_rpc(
        slot.member.clone(),
        slot.peer_address.clone(),
        RUN_PROGRESS_READ.name.to_owned(),
        json!({ "run_id": slot.run_id }),
    )
    .await
    .ok()
    .and_then(|val| serde_json::from_value::<RunProgress>(val).ok())
    .is_some_and(|progress| progress.lifecycle == Lifecycle::Running)
}

async fn commit_domain_override_at_epoch(
    state: &Arc<State>,
    crawl_id: &RunId,
    base_epoch: u64,
    domain_key: &str,
    target_partition: u32,
    from_member: Option<String>,
) -> Result<Option<PartitionMap>, CallError> {
    let domain_key = domain_key.to_owned();
    let (commit_result, updated_record) = state
        .change_assignment(crawl_id, move |current, sources, _| {
            if current.map.map_epoch != base_epoch {
                return None;
            }
            let source =
                from_member.unwrap_or_else(|| current.map.owner_of(&domain_key).member.clone());
            current.map = current
                .map
                .with_domain_override(domain_key.clone(), target_partition)?;
            sources
                .entry(domain_key.clone())
                .or_insert(PublicationSource {
                    member: source,
                    drain: None,
                });
            current.known_domains.insert(domain_key);
            Some(())
        })
        .await?;
    Ok(commit_result.map(|()| updated_record.map))
}

impl PeerExtensionHandler for RerouteAdoptedDomainHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: RerouteAdoptedDomainRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.reroute_adopted_domain` payload: {error}"),
                    )
                })?;
            state.hydrate().await?;
            let Some(peer) = state.peer() else {
                return Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                    map: None,
                    target: None,
                })
                .expect("invariant: RerouteAdoptedDomainResponse encodes"));
            };
            // Re-read the authoritative record after remote `is_partition_slot_live`
            // RPCs and require strict epoch progression (`base_epoch -> base_epoch + 1`)
            // under lock, retrying on concurrent membership changes so no slot,
            // override, or `departed` archive is ever clobbered (#4501).
            for _attempt in 0..4_u32 {
                let Some(snapshot) = state.get_known(&req.crawl_id) else {
                    return Err(CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("unknown Partitioned crawl `{}`", req.crawl_id),
                    ));
                };
                let base_epoch = snapshot.map.map_epoch;
                let candidates: Vec<PartitionSlot> = snapshot
                    .map
                    .ranked_owners_of(&req.domain_key)
                    .into_iter()
                    .filter(|slot| !req.excluded_partitions.contains(&slot.partition))
                    .cloned()
                    .collect();
                let mut chosen: Option<PartitionSlot> = None;
                for slot in candidates {
                    if is_partition_slot_live(&state, &peer, &slot).await {
                        chosen = Some(slot);
                        break;
                    }
                }
                let Some(target) = chosen else {
                    return Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                        map: None,
                        target: None,
                    })
                    .expect("invariant: RerouteAdoptedDomainResponse encodes"));
                };
                let Some(new_map) = commit_domain_override_at_epoch(
                    &state,
                    &req.crawl_id,
                    base_epoch,
                    &req.domain_key,
                    target.partition,
                    req.from_member.clone(),
                )
                .await?
                else {
                    // Concurrent epoch bump occurred while awaiting liveness RPCs;
                    // retry against the updated map.
                    continue;
                };
                publish_assignment(&state, Some(&peer), &req.crawl_id, &new_map).await?;
                return Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                    map: Some(new_map),
                    target: Some(target),
                })
                .expect("invariant: RerouteAdoptedDomainResponse encodes"));
            }
            Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "concurrent partition-map epoch updates prevented rerouting `{}` on crawl `{}`",
                    req.domain_key, req.crawl_id
                ),
            ))
        })
    }
}

pub(in crate::coordinator) struct ResolveForwardOwnerHandler(pub(in crate::coordinator) Arc<State>);

async fn drain_ended_owner_to_live_target(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    ended_slot: &PartitionSlot,
    target: &PartitionSlot,
    domain_key: &str,
    map_epoch: u64,
) -> bool {
    let drain_req = DrainDomainsRequest {
        crawl_id: crawl_id.clone(),
        source_run_id: ended_slot.run_id.clone(),
        source_partition: ended_slot.partition,
        map_epoch,
        moves: vec![DomainMove {
            domain_key: domain_key.to_owned(),
            from_partition: ended_slot.partition,
            from_member: ended_slot.member.clone(),
            from_run_id: ended_slot.run_id.clone(),
            to_partition: target.partition,
            to_member: target.member.clone(),
            to_run_id: target.run_id.clone(),
            to_peer_address: target.peer_address.clone(),
            map_epoch,
        }],
        reconcile_withdrawn_target: false,
    };
    send_drain_domains_with_warm_retry(
        peer,
        crawl_id,
        &ended_slot.member,
        &ended_slot.peer_address,
        &drain_req,
    )
    .await
    .is_ok_and(|handed_off| handed_off.iter().any(|d| d == domain_key))
}

async fn commit_and_broadcast_drained_owner(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    domain_key: &str,
    target: PartitionSlot,
) -> Result<Option<ResolveForwardOwnerResponse>, CallError> {
    let destination = target.clone();
    let domain = domain_key.to_owned();
    let (outcome, updated) = state
        .change_assignment(crawl_id, move |current, sources, _| {
            let slot = current.map.slot(destination.partition)?;
            if slot.run_id != destination.run_id {
                return None;
            }
            let changed = current.map.owner_of(&domain).partition != destination.partition;
            if changed {
                current.map = current
                    .map
                    .with_domain_override(domain.clone(), destination.partition)?;
            }
            sources.remove(&domain);
            current.known_domains.insert(domain);
            Some(changed)
        })
        .await?;
    if outcome.is_none() {
        return Ok(None);
    }
    let new_map = updated.map;
    publish_assignment(state, Some(peer), crawl_id, &new_map).await?;
    state.clear_pending_ended_owner_handoff(crawl_id, domain_key);
    Ok(Some(ResolveForwardOwnerResponse {
        map: Some(new_map),
        owner: Some(target),
        reason: None,
    }))
}

async fn retry_pending_ended_owner_handoff(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    domain_key: &str,
) -> Result<Option<ResolveForwardOwnerResponse>, CallError> {
    let Some((ended_slot, pending_target, pending_epoch)) =
        state.pending_ended_owner_handoff(crawl_id, domain_key)
    else {
        return Ok(None);
    };
    if !is_partition_slot_live(state, peer, &pending_target).await {
        return Ok(None);
    }
    if drain_ended_owner_to_live_target(
        peer,
        crawl_id,
        &ended_slot,
        &pending_target,
        domain_key,
        pending_epoch,
    )
    .await
    {
        return commit_and_broadcast_drained_owner(
            state,
            peer,
            crawl_id,
            domain_key,
            pending_target,
        )
        .await;
    }
    Ok(Some(ResolveForwardOwnerResponse {
        map: None,
        owner: None,
        reason: Some(ResolveForwardOwnerReason::HandoffUnavailable),
    }))
}

async fn choose_next_live_owner(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    map: &PartitionMap,
    domain_key: &str,
    excluded: &mut BTreeSet<u32>,
) -> Option<PartitionSlot> {
    let candidates: Vec<PartitionSlot> = map
        .ranked_owners_of(domain_key)
        .into_iter()
        .filter(|slot| !excluded.contains(&slot.partition))
        .cloned()
        .collect();
    for slot in candidates {
        if is_partition_slot_live(state, peer, &slot).await {
            return Some(slot);
        }
        excluded.insert(slot.partition);
    }
    None
}

async fn drain_and_publish_ended_owner(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    domain_key: &str,
    current_owner: PartitionSlot,
    target: PartitionSlot,
    base_epoch: u64,
) -> Result<Option<ResolveForwardOwnerResponse>, CallError> {
    let source_to_drain = state
        .pending_ended_owner_handoff(crawl_id, domain_key)
        .map_or(current_owner, |(original_ended, _, _)| original_ended);
    let drain_epoch = base_epoch.saturating_add(1);
    state.set_pending_ended_owner_handoff(
        crawl_id.clone(),
        domain_key.to_owned(),
        source_to_drain.clone(),
        target.clone(),
        drain_epoch,
    );
    if !drain_ended_owner_to_live_target(
        peer,
        crawl_id,
        &source_to_drain,
        &target,
        domain_key,
        drain_epoch,
    )
    .await
    {
        return Ok(Some(ResolveForwardOwnerResponse {
            map: None,
            owner: None,
            reason: Some(ResolveForwardOwnerReason::HandoffUnavailable),
        }));
    }
    commit_and_broadcast_drained_owner(state, peer, crawl_id, domain_key, target).await
}

async fn resolve_forward_owner_inner(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    req: ResolveForwardOwnerRequest,
) -> Result<ResolveForwardOwnerResponse, CallError> {
    let lock = state
        .resolve_owner_locks
        .one(&req.crawl_id, &req.domain_key);
    let _guard = lock.lock().await;

    if let Some(resp) =
        retry_pending_ended_owner_handoff(state, peer, &req.crawl_id, &req.domain_key).await?
    {
        return Ok(resp);
    }

    let mut excluded = BTreeSet::from([req.ended_partition]);
    for _attempt in 0..4_u32 {
        let Some(snapshot) = state.get_known(&req.crawl_id) else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!("unknown Partitioned crawl `{}`", req.crawl_id),
            ));
        };
        let base_epoch = snapshot.map.map_epoch;
        let current_owner = snapshot.map.owner_of(&req.domain_key).clone();
        if is_partition_slot_live(state, peer, &current_owner).await {
            publish_assignment(state, Some(peer), &req.crawl_id, &snapshot.map).await?;
            state.clear_pending_ended_owner_handoff(&req.crawl_id, &req.domain_key);
            return Ok(ResolveForwardOwnerResponse {
                map: Some(snapshot.map),
                owner: Some(current_owner),
                reason: None,
            });
        }
        excluded.insert(current_owner.partition);

        let Some(target) =
            choose_next_live_owner(state, peer, &snapshot.map, &req.domain_key, &mut excluded)
                .await
        else {
            return Ok(ResolveForwardOwnerResponse {
                map: Some(snapshot.map),
                owner: None,
                reason: Some(ResolveForwardOwnerReason::NoLiveOwner),
            });
        };

        if let Some(resp) = drain_and_publish_ended_owner(
            state,
            peer,
            &req.crawl_id,
            &req.domain_key,
            current_owner,
            target,
            base_epoch,
        )
        .await?
        {
            return Ok(resp);
        }
    }
    Err(CallError::protocol(
        ProtocolFailure::InternalError,
        format!(
            "concurrent partition-map epoch updates prevented resolving live owner for `{}` on crawl `{}`",
            req.domain_key, req.crawl_id
        ),
    ))
}

impl PeerExtensionHandler for ResolveForwardOwnerHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ResolveForwardOwnerRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.resolve_owner` payload: {error}"),
                    )
                })?;
            state.hydrate().await?;
            let Some(peer) = state.peer() else {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "{HOST_HANDLES_UNINITIALIZED} for `partition.resolve_owner` on `{}`",
                        req.crawl_id
                    ),
                ));
            };
            let resp = resolve_forward_owner_inner(&state, &peer, req).await?;
            Ok(serde_json::to_value(resp).expect("invariant: ResolveForwardOwnerResponse encodes"))
        })
    }
}

pub(in crate::coordinator) struct ReportIncompleteForwardHandler(
    pub(in crate::coordinator) Arc<State>,
);

impl PeerExtensionHandler for ReportIncompleteForwardHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ReportIncompleteForwardRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.report_incomplete_forward` payload: {error}"),
                    )
                })?;
            state.hydrate().await?;
            state
                .record_forwarding(&req.crawl_id, Some(req.record), req.settlement)
                .await?;
            Ok(json!({ "ok": true }))
        })
    }
}

pub(in crate::coordinator) struct ForwardRecoveredHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for ForwardRecoveredHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: crate::handoff::ForwardRecoveredRequest = serde_json::from_value(payload)
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid forwarding recovery: {error}"),
                    )
                })?;
            state.hydrate().await?;
            state
                .record_forwarding(&req.crawl_id, None, Some(req.settlement))
                .await?;
            Ok(json!({ "ok": true }))
        })
    }
}

pub(in crate::coordinator) struct ForwardStatusHandler(pub(in crate::coordinator) Arc<State>);

impl PeerExtensionHandler for ForwardStatusHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ForwardStatusRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.forward_status` payload: {error}"),
                )
            })?;
            state.hydrate().await?;
            let status = state.forwarder_status(&req.run_id).ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    "forwarder status unavailable",
                )
            })?;
            Ok(serde_json::to_value(status).expect("invariant: ForwardStatusResponse encodes"))
        })
    }
}

async fn install_transferred_refetch_stops(
    state: &State,
    run_index: Option<&RunIndex>,
    target_run_id: &RunId,
    domain_key: &str,
    stops: Vec<TransferredRefetchStop>,
) -> Result<Vec<String>, CallError> {
    if stops.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(per_major) = state.per_major() {
        let index_path = per_major.join(RUN_INDEX);
        if index_path.is_file() {
            let target = target_run_id.clone();
            let stops_for_tx = stops.clone();
            return state
                .run_blocking(move || {
                    insert_transferred_refetch_stops_atomic(&index_path, &target, &stops_for_tx)
                })
                .await
                .map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!(
                            "failed recording transferred refetch stop on `{target_run_id}` for domain `{domain_key}`: {error}"
                        ),
                    )
                });
        }
    }
    let Some(run_index) = run_index else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "cannot record {} transferred refetch stop(s) on `{target_run_id}` without a Run index handle",
                stops.len()
            ),
        ));
    };
    let mut inserted_stop_domains = Vec::new();
    for stop in stops {
        let stop_domain = stop.domain.clone();
        if let Err(error) = run_index
            .record_transferred_refetch_stop(stop.into_index(target_run_id.clone()))
            .await
        {
            rollback_inserted_refetch_stops(
                state,
                Some(run_index),
                target_run_id,
                &inserted_stop_domains,
            )
            .await;
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "failed recording transferred refetch stop on `{target_run_id}` for domain `{domain_key}`: {error}"
                ),
            ));
        }
        if !inserted_stop_domains.contains(&stop_domain) {
            inserted_stop_domains.push(stop_domain);
        }
    }
    Ok(inserted_stop_domains)
}

async fn rollback_inserted_refetch_stops(
    state: &State,
    run_index: Option<&RunIndex>,
    target_run_id: &RunId,
    inserted_domains: &[String],
) {
    if inserted_domains.is_empty() {
        return;
    }
    if let Some(per_major) = state.per_major() {
        let index_path = per_major.join(RUN_INDEX);
        if index_path.is_file() {
            let target = target_run_id.clone();
            let domains = inserted_domains.to_vec();
            if let Err(error) = state
                .run_blocking(move || delete_refetch_stops_atomic(&index_path, &target, &domains))
                .await
            {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    target_run_id = %target_run_id,
                    domains = ?inserted_domains,
                    %error,
                    "failed rolling back newly inserted refetch stops after handoff install failure"
                );
            }
            return;
        }
    }
    if let Some(run_index) = run_index {
        for domain in inserted_domains {
            if let Err(error) = run_index.remove_refetch_stop(target_run_id, domain).await {
                tracing::warn!(
                    target: super::LOG_TARGET,
                    target_run_id = %target_run_id,
                    domain = %domain,
                    %error,
                    "failed rolling back newly inserted refetch stop after handoff install failure"
                );
            }
        }
    }
}
