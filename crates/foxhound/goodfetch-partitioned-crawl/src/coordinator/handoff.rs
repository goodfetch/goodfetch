//! Partitioned crawl handoff peer-extension handlers, membership rebalancing,
//! removal drain orchestration, and departing-Partition archival (ADRs 0052,
//! 0054, 0055 and 0142).
//!
//! Size: one concern, the Partitioned crawl handoff and Group membership
//! lifecycle routines (`partition.publish_map`, `partition.drain_domains`,
//! `partition.handoff_domain`, `partition.activate_domain`,
//! `partition.remove_member_map`, `partition.reroute_adopted_domain`,
//! `partition.list_domains`, `partition.archive_partition`, and
//! `PartitionMembershipHook`) kept together so live/ended handoff
//! orchestration, activation, and archival stay coherent.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_crawl::partition::DomainHandoffSnapshot;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_engine::{
    CallError, GroupMembershipContext, GroupMembershipHook, GroupPeer, PeerExtensionAnswer,
    PeerExtensionHandler, RunIndex,
};
use goodfetch_protocol::foxhound::crawl::{CRAWL_START, CrawlStartParams};
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::dataset_view::{DATASET_LIST, DatasetList};
use goodfetch_protocol::group::LeadEpoch;
use goodfetch_protocol::home::{RUN_FILE, RUN_INDEX};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Lifecycle, RUN_ABORT, RUN_BUSY, RUN_PROGRESS_READ, RUN_REPORT, RUN_USAGE, RunAbortParams,
    RunDetails, RunId, RunProgress, RunReport, RunUsage,
};
use serde_json::{Value, json};

use super::{
    ActivatedHandoffKey, HOST_HANDLES_UNINITIALIZED, OutboundHandoffKey, OutboundHandoffPhase,
    PEER_PREPARE_MEMBER, PEER_REGISTER, PreparedPartition, ReconcileControl, State,
    best_effort_unprepare_slot, build_member_start_params, is_host_handles_uninitialized,
    prepare_response_supports_marker, warm_member_host_handles,
};
use crate::handoff::{
    ActivateDomainRequest, ArchivePartitionRequest, DomainMove, DrainDomainsRequest,
    DrainDomainsResponse, EndedSourceError, FencedDomainMove, ForwardStatusRequest,
    HandoffDomainRequest, HandoffDomainResponse, ListDomainsRequest, ListDomainsResponse,
    PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION, PEER_DRAIN_DOMAINS, PEER_HANDOFF_DOMAIN,
    PEER_LIST_DOMAINS, PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP, PublishMapRequest,
    RemoveMemberMapRequest, RemoveMemberMapResponse, ReportIncompleteForwardRequest,
    RerouteAdoptedDomainRequest, RerouteAdoptedDomainResponse, ResolveForwardOwnerReason,
    ResolveForwardOwnerRequest, ResolveForwardOwnerResponse, TransferredRefetchStop, compute_moves,
    delete_refetch_stops_atomic, insert_transferred_refetch_stops_atomic,
    install_ended_domain_snapshot, map_with_added_member, map_without_member,
    read_ended_domain_snapshots, read_partition_records_offline, remove_ended_domain_state,
    trace_ack_handoff, trace_admit_domain, trace_drain_inflight, trace_fence_domain,
    trace_publish_map, trace_send_handoff,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ArchivedPartition, PartitionedCrawlRecord, PublicationSource};

/// Result of installing a transferred domain snapshot on a receiving Partition.
pub(super) enum HandoffInstall {
    /// Snapshot was durably committed into the live Partition's run state.
    Installed(usize),
    /// Target Partition is no longer live; nothing was written.
    TargetNotLive,
}

/// Origin of exported domain snapshots during `execute_domain_handoffs`.
enum HandoffSource {
    Live {
        run_epoch: u64,
        snapshots: Vec<DomainHandoffSnapshot>,
    },
    Ended {
        run_file: PathBuf,
        per_major: Option<PathBuf>,
        run_epoch: u64,
        snapshots: Vec<DomainHandoffSnapshot>,
    },
}

impl HandoffSource {
    fn into_parts(self) -> (SourceCleanup, u64, Vec<DomainHandoffSnapshot>) {
        match self {
            Self::Live {
                run_epoch,
                snapshots,
            } => (SourceCleanup::Live, run_epoch, snapshots),
            Self::Ended {
                run_file,
                per_major,
                run_epoch,
                snapshots,
            } => (
                SourceCleanup::Ended {
                    run_file,
                    per_major,
                    run_epoch,
                },
                run_epoch,
                snapshots,
            ),
        }
    }
}

/// Whether `execute_domain_handoffs` runs on a surviving Partition (rebalance,
/// where failed/unacked domains must roll back `draining_out` so the source
/// completes instead of deadlocking) or on a departing member (`on_removal_drain`,
/// where failed/unacked domains stay fenced on disk for `runs adopt`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HandoffOrigin {
    Rebalance,
    RemovalDrain,
}

/// Source-side post-ack cleanup metadata for a single handoff batch.
#[derive(Clone)]
pub(super) enum SourceCleanup {
    Live,
    Ended {
        run_file: PathBuf,
        per_major: Option<PathBuf>,
        run_epoch: u64,
    },
}

pub(super) struct PublishMapHandler(pub(super) Arc<State>);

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
                Some(super::Incoming {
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

pub(super) struct DrainDomainsHandler(pub(super) Arc<State>);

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

pub(super) struct HandoffDomainHandler(pub(super) Arc<State>);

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

pub(super) struct ActivateDomainHandler(pub(super) Arc<State>);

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

fn removal_holds(
    old_map: &PartitionMap,
    new_map: &PartitionMap,
    member: &str,
    domains: &[String],
    mut holds: BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, Vec<String>> {
    for mv in compute_moves(old_map, new_map, domains) {
        if mv.from_member == member {
            holds.entry(mv.to_member).or_default().push(mv.domain_key);
        }
    }
    for domains in holds.values_mut() {
        domains.sort_unstable();
        domains.dedup();
    }
    holds
}

/// Every map advance retains unacknowledged sources from prior departures.
/// A later change may have replaced the provisional destination. Derive
/// recipients from the committed map on each attempt.
async fn publish_assignment(
    state: &Arc<State>,
    peer: Option<&Arc<dyn GroupPeer>>,
    crawl_id: &RunId,
    map: &PartitionMap,
) -> Result<(), CallError> {
    let superseded = || {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("assignment changed during publication of Partitioned crawl `{crawl_id}`"),
        )
    };
    let Some(publication) = state.pending_publication(crawl_id) else {
        return if state
            .get_known(crawl_id)
            .is_some_and(|record| record.map == *map)
        {
            Ok(())
        } else {
            Err(superseded())
        };
    };
    if publication.epoch != map.map_epoch {
        return Err(superseded());
    }
    let peer = peer.ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("{HOST_HANDLES_UNINITIALIZED} when publishing assignment for `{crawl_id}`"),
        )
    })?;
    let mut holds = BTreeMap::<String, Vec<String>>::new();
    let mut sources = BTreeMap::<String, BTreeMap<String, String>>::new();
    for (domain, source) in &publication.sources {
        let target = &map.owner_of(domain).member;
        holds
            .entry(target.clone())
            .or_default()
            .push(domain.clone());
        sources
            .entry(target.clone())
            .or_default()
            .insert(domain.clone(), source.member.clone());
    }
    trace_publish_map(publication.epoch);
    broadcast_publish_map(peer, crawl_id, map, &holds, &sources).await?;
    let (acknowledged, _) = state
        .commit_known_record(crawl_id, move |record, pending| {
            pending.acknowledge(&publication, &record.map)
        })
        .await?;
    if !acknowledged {
        return Err(superseded());
    }
    Ok(())
}

async fn remove_member(
    state: &Arc<State>,
    peer: Option<&Arc<dyn GroupPeer>>,
    crawl_id: &RunId,
    member: &str,
    moving: Vec<String>,
    proposed: BTreeMap<String, Vec<String>>,
) -> Result<PartitionedCrawlRecord, CallError> {
    let domains = state.known_domains_of(crawl_id).await;
    let removed = member.to_owned();
    let ((), updated) = state
        .change_assignment(crawl_id, move |record, sources, deferred| {
            deferred.remove(&removed);
            record.known_domains.extend(moving);
            if let Some(new_map) = map_without_member(&record.map, &removed) {
                let mut keys: BTreeSet<_> = domains.into_iter().collect();
                keys.extend(record.known_domains.iter().cloned());
                let holds = removal_holds(
                    &record.map,
                    &new_map,
                    &removed,
                    &keys.into_iter().collect::<Vec<_>>(),
                    proposed,
                );
                for domain in holds.into_values().flatten() {
                    sources.entry(domain).or_insert_with(|| PublicationSource {
                        member: removed.clone(),
                        drain: None,
                    });
                }
                record.map = new_map;
            }
        })
        .await?;
    publish_assignment(state, peer, crawl_id, &updated.map).await?;
    Ok(updated)
}

pub(super) struct RemoveMemberMapHandler(pub(super) Arc<State>);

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

pub(super) struct ListDomainsHandler(pub(super) Arc<State>);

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

pub(super) struct ArchivePartitionHandler(pub(super) Arc<State>);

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
                let record_json = serde_json::to_value(&updated)
                    .expect("invariant: PartitionedCrawlRecord encodes");
                for slot in &updated.map.slots {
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

pub(super) struct RerouteAdoptedDomainHandler(pub(super) Arc<State>);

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

pub(super) struct ResolveForwardOwnerHandler(pub(super) Arc<State>);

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

pub(super) struct ReportIncompleteForwardHandler(pub(super) Arc<State>);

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

pub(super) struct ForwardRecoveredHandler(pub(super) Arc<State>);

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

pub(super) struct ForwardStatusHandler(pub(super) Arc<State>);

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
                    target_run_id = %target_run_id,
                    domain = %domain,
                    %error,
                    "failed rolling back newly inserted refetch stop after handoff install failure"
                );
            }
        }
    }
}

async fn send_handoff_with_retry(
    peer: &Arc<dyn GroupPeer>,
    clock: &Clock,
    mv: &DomainMove,
    payload: &Value,
) -> Result<HandoffDomainResponse, CallError> {
    let mut last_err = None;
    let mut raw_opt = None;
    for attempt in 0..8_u32 {
        match peer
            .call_member_extension(
                mv.to_member.clone(),
                mv.to_peer_address.clone(),
                PEER_HANDOFF_DOMAIN.to_owned(),
                payload.clone(),
            )
            .await
        {
            Ok(raw) => {
                raw_opt = Some(raw);
                break;
            }
            Err(error) => {
                if is_host_handles_uninitialized(&error) {
                    warm_member_host_handles(
                        peer,
                        &mv.to_member,
                        &mv.to_peer_address,
                        &mv.to_run_id,
                    )
                    .await;
                }
                last_err = Some(error);
                if attempt + 1 < 8 {
                    clock.sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }
    let Some(raw) = raw_opt else {
        return Err(last_err.expect("invariant: loop ran at least once"));
    };
    serde_json::from_value(raw).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("decoding handoff ack failed: {error}"),
        )
    })
}

async fn export_handoff_source(
    state: &State,
    source_run_id: &RunId,
    domains: Vec<String>,
    clock: &Clock,
) -> Result<HandoffSource, CallError> {
    if let Some((run_epoch, snapshots)) = state
        .drain_live_domains(source_run_id, domains.clone(), clock)
        .await?
    {
        return Ok(HandoffSource::Live {
            run_epoch,
            snapshots,
        });
    }
    let folder = state
        .resolve_run_folder(source_run_id)
        .await
        .ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("cannot resolve run folder for ended Partition `{source_run_id}`"),
            )
        })?;
    let run_file = folder.join(RUN_FILE);
    let per_major = state.per_major();
    for attempt in 0..100_u32 {
        let export_path = run_file.clone();
        let export_per_major = per_major.clone();
        let domains_for_read = domains.clone();
        match state
            .run_blocking(move || {
                read_ended_domain_snapshots(
                    &export_path,
                    export_per_major.as_deref(),
                    &domains_for_read,
                )
            })
            .await
        {
            Ok(export) => {
                return Ok(HandoffSource::Ended {
                    run_file,
                    per_major,
                    run_epoch: export.run_epoch,
                    snapshots: export.snapshots,
                });
            }
            Err(EndedSourceError::NotEnded {
                lifecycle: Lifecycle::Running,
            }) if attempt + 1 < 100 && !state.runtime.is_live(source_run_id).await => {
                clock.sleep(Duration::from_millis(20)).await;
                if state.runtime.is_live(source_run_id).await {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!(
                            "ended Partition `{source_run_id}` (`{}`) resumed while waiting for final lifecycle commit",
                            run_file.display()
                        ),
                    ));
                }
            }
            Err(error) => {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "failed exporting ended Partition `{source_run_id}` (`{}`): {error}",
                        run_file.display()
                    ),
                ));
            }
        }
    }
    unreachable!("invariant: loop always returns on final attempt")
}

async fn read_source_refetch_stops(
    run_index: &RunIndex,
    source_run_id: &RunId,
    domain_key: &str,
) -> Result<Vec<TransferredRefetchStop>, CallError> {
    run_index
        .refetch_stops_for_run_domain(source_run_id, domain_key)
        .await
        .map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "failed reading refetch stops for `{source_run_id}` domain `{domain_key}`: {error}"
                ),
            )
        })
        .map(|stops| {
            stops
                .into_iter()
                .map(TransferredRefetchStop::from_index)
                .collect()
        })
}

async fn cleanup_reowned_source_domain(
    state: &State,
    source_run_id: &RunId,
    domain_key: &str,
    map_epoch: u64,
    cleanup: &SourceCleanup,
) -> bool {
    if !matches!(cleanup, SourceCleanup::Live) {
        return true;
    }
    let preserve_held_incoming =
        state.has_newer_held_incoming(source_run_id, domain_key, map_epoch);
    if let Err(error) = state
        .clear_draining_out_if_live(
            source_run_id,
            domain_key.to_owned(),
            map_epoch,
            preserve_held_incoming,
        )
        .await
    {
        tracing::warn!(
            run_id = %source_run_id,
            domain = %domain_key,
            map_epoch,
            %error,
            "failed clearing stale draining_out fence on re-owned live source; keeping PendingActivate for retry"
        );
        return false;
    }
    true
}

/// Keep a newer assignment fenced while committing the older outbound handoff.
async fn preserve_incoming_hold(
    state: &State,
    crawl_id: &RunId,
    source_run_id: &RunId,
    domain_key: &str,
    map_epoch: u64,
) -> Result<bool, CallError> {
    if state.has_newer_held_incoming(source_run_id, domain_key, map_epoch) {
        return Ok(true);
    }
    let Some(newer_epoch) =
        state.domain_reassigned_to_source_in_map(crawl_id, source_run_id, domain_key, map_epoch)
    else {
        return Ok(false);
    };
    state
        .hold_incoming_domains_if_live(source_run_id, vec![domain_key.to_owned()])
        .await?;
    state.record_held_incoming_fences(
        source_run_id,
        newer_epoch,
        [(domain_key.to_owned(), None)],
        false,
    );
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "cleanup helper needs crawl/source identifiers, epoch guards, refetch-stop flag, cleanup mode, and transferred areas"
)]
async fn cleanup_acked_source_domain(
    state: &State,
    run_index: &RunIndex,
    crawl_id: &RunId,
    source_run_id: &RunId,
    domain_key: &str,
    map_epoch: u64,
    had_refetch_stops: bool,
    cleanup: &SourceCleanup,
    transferred_areas: Vec<String>,
) -> bool {
    let domain_lock = state.handoff_locks.one(source_run_id, domain_key);
    let _domain_guard = domain_lock.lock().await;
    if state.has_newer_draining_out(source_run_id, domain_key, map_epoch) {
        return true;
    }
    if state.domain_reassigned_to_source_since(source_run_id, domain_key, map_epoch) {
        return cleanup_reowned_source_domain(state, source_run_id, domain_key, map_epoch, cleanup)
            .await;
    }
    if had_refetch_stops
        && let Err(error) = run_index
            .remove_refetch_stop(source_run_id, domain_key)
            .await
    {
        tracing::warn!(
            run_id = %source_run_id,
            domain = %domain_key,
            %error,
            "failed removing transferred refetch stop from source after ack"
        );
    }
    match cleanup {
        SourceCleanup::Live => {
            let preserve_held_incoming =
                match preserve_incoming_hold(state, crawl_id, source_run_id, domain_key, map_epoch)
                    .await
                {
                    Ok(held) => held,
                    Err(error) => {
                        tracing::warn!(%error, "could not preserve the new owner's incoming hold");
                        return false;
                    }
                };
            if let Err(error) = state
                .commit_drained_domain_if_live(
                    source_run_id,
                    domain_key.to_owned(),
                    map_epoch,
                    preserve_held_incoming,
                )
                .await
            {
                tracing::warn!(
                    run_id = %source_run_id,
                    domain = %domain_key,
                    %error,
                    "failed committing drained domain rows on live source after ack; keeping durable draining_out fence and excluding from handed_off"
                );
                return false;
            }
            true
        }
        SourceCleanup::Ended {
            run_file,
            per_major,
            run_epoch,
        } if !transferred_areas.is_empty() => {
            let cleanup_path = run_file.clone();
            let cleanup_per_major = per_major.clone();
            let expected_run_epoch = *run_epoch;
            let domain = domain_key.to_owned();
            if let Err(error) = state
                .run_blocking(move || {
                    remove_ended_domain_state(
                        &cleanup_path,
                        cleanup_per_major.as_deref(),
                        expected_run_epoch,
                        &domain,
                        &transferred_areas,
                    )
                })
                .await
            {
                tracing::warn!(
                    run_id = %source_run_id,
                    domain = %domain_key,
                    path = %run_file.display(),
                    expected_run_epoch,
                    %error,
                    "failed removing transferred partition_domain_state from ended source after ack"
                );
            }
            true
        }
        SourceCleanup::Ended { .. } => true,
    }
}

fn log_unacked_domain_handoff(
    crawl_id: &RunId,
    source_run_id: &RunId,
    target_run_id: &RunId,
    domain_key: &str,
    map_epoch: u64,
    cleanup: &SourceCleanup,
) {
    match cleanup {
        SourceCleanup::Ended { .. } => {
            tracing::warn!(
                crawl_id = %crawl_id,
                source_run_id = %source_run_id,
                target_run_id = %target_run_id,
                domain = %domain_key,
                map_epoch,
                "receiver returned acked=false for ended-source domain handoff; retaining partition_domain_state, visited, and refetch_stops for `runs adopt`"
            );
        }
        SourceCleanup::Live => {
            tracing::warn!(
                crawl_id = %crawl_id,
                source_run_id = %source_run_id,
                target_run_id = %target_run_id,
                domain = %domain_key,
                map_epoch,
                "receiver returned acked=false for live-source domain handoff; retaining pending work_items, payloads, visited, partition_domain_state, and refetch_stops"
            );
        }
    }
}

/// Executes fenced domain handoffs from `source_run_id` to their new owners:
/// 1. Fences moving domains on `source_run_id`, waits for in-flight requests,
///    seals the current Run-state batch, and exports pending URLs, seen
///    fingerprints, and attached per-domain state (or exports an ended
///    Partition's `run.sqlite` once its final lifecycle commit lands).
/// 2. Reads Wall allowance refetch stops for each moving domain from `run_index`.
/// 3. Sends `partition.handoff_domain` to each new owner and waits for ack.
/// 4. Persists durable `__goodfetch_draining_out` on a live source before
///    sending `partition.activate_domain` (so the new owner starts admitting
///    ONLY after acknowledgement and a source crash/resume never fetches
///    concurrently), retries idempotent `partition.activate_domain` with
///    bounded backoff, and removes source rows and transferred refetch stops
///    after activation succeeds (ADR 0054, #4475, #4502). On a surviving live
///    source (`HandoffOrigin::Rebalance`), pre-activation failures roll back
///    `draining_out` so the source never deadlocks; once
///    `partition.activate_domain` is dispatched, `draining_out` is NEVER
///    rolled back (keeping `__goodfetch_draining_out` fenced on unrecovered
///    error preserves `NoConcurrentFetch` even if the RPC succeeded remotely
///    before its response dropped).
struct AckedMoveContext<'a> {
    state: &'a State,
    peer: &'a Arc<dyn GroupPeer>,
    run_index: &'a RunIndex,
    clock: &'a Clock,
    crawl_id: &'a RunId,
    source_run_id: &'a RunId,
    map_epoch: u64,
    cleanup: &'a SourceCleanup,
    rollback_live: bool,
}

async fn activate_and_cleanup_acked_move(
    ctx: &AckedMoveContext<'_>,
    mv: DomainMove,
    outbound_key: OutboundHandoffKey,
    had_refetch_stops: bool,
    cleanup: &SourceCleanup,
    transferred_areas: Vec<String>,
) -> Option<String> {
    if let Err(error) =
        activate_acked_domain(ctx.peer, ctx.clock, ctx.crawl_id, &mv, ctx.map_epoch).await
    {
        tracing::warn!(
            crawl_id = %ctx.crawl_id,
            source_run_id = %ctx.source_run_id,
            target_run_id = %mv.to_run_id,
            to_member = %mv.to_member,
            domain = %mv.domain_key,
            map_epoch = ctx.map_epoch,
            %error,
            "failed activating acked domain on receiver after retries; keeping durable draining_out fence and skipping source cleanup"
        );
        return None;
    }
    let cleaned = cleanup_acked_source_domain(
        ctx.state,
        ctx.run_index,
        ctx.crawl_id,
        ctx.source_run_id,
        &mv.domain_key,
        ctx.map_epoch,
        had_refetch_stops,
        cleanup,
        transferred_areas,
    )
    .await;
    if cleaned {
        ctx.state
            .set_outbound_handoff_phase(outbound_key, OutboundHandoffPhase::Completed);
        Some(mv.domain_key)
    } else {
        None
    }
}

async fn finish_acked_or_unacked_move(
    ctx: &AckedMoveContext<'_>,
    mv: DomainMove,
    acked: bool,
    had_refetch_stops: bool,
    transferred_areas: Vec<String>,
) -> Option<String> {
    if !acked {
        log_unacked_domain_handoff(
            ctx.crawl_id,
            ctx.source_run_id,
            &mv.to_run_id,
            &mv.domain_key,
            ctx.map_epoch,
            ctx.cleanup,
        );
        if ctx.rollback_live {
            ctx.state
                .rollback_drained_domains_if_live(
                    ctx.source_run_id,
                    vec![mv.domain_key],
                    ctx.map_epoch,
                )
                .await;
        }
        return None;
    }
    if matches!(ctx.cleanup, SourceCleanup::Live)
        && let Err(error) = ctx
            .state
            .mark_draining_out_durable_if_live(
                ctx.source_run_id,
                mv.domain_key.clone(),
                ctx.map_epoch,
            )
            .await
    {
        tracing::warn!(
            crawl_id = %ctx.crawl_id,
            source_run_id = %ctx.source_run_id,
            domain = %mv.domain_key,
            map_epoch = ctx.map_epoch,
            %error,
            "failed persisting durable draining_out fence before receiver activation; leaving receiver fenced and skipping activation"
        );
        if ctx.rollback_live {
            ctx.state
                .rollback_drained_domains_if_live(
                    ctx.source_run_id,
                    vec![mv.domain_key],
                    ctx.map_epoch,
                )
                .await;
        }
        return None;
    }
    let outbound_key = OutboundHandoffKey {
        source_run_id: ctx.source_run_id.clone(),
        to_run_id: mv.to_run_id.clone(),
        domain_key: mv.domain_key.clone(),
        map_epoch: ctx.map_epoch,
    };
    ctx.state.set_outbound_handoff_phase(
        outbound_key.clone(),
        OutboundHandoffPhase::PendingActivate {
            had_refetch_stops,
            cleanup: ctx.cleanup.clone(),
            transferred_areas: transferred_areas.clone(),
        },
    );
    activate_and_cleanup_acked_move(
        ctx,
        mv,
        outbound_key,
        had_refetch_stops,
        ctx.cleanup,
        transferred_areas,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "builds the wire handoff payload from source/target partition metadata and snapshot"
)]
fn build_handoff_payload(
    crawl_id: &RunId,
    source_partition: u32,
    from_member: &str,
    mv: &DomainMove,
    map_epoch: u64,
    sender_run_epoch: u64,
    snapshot: DomainHandoffSnapshot,
    refetch_stops: Vec<crate::handoff::TransferredRefetchStop>,
) -> Value {
    let req = HandoffDomainRequest {
        crawl_id: crawl_id.clone(),
        from_partition: source_partition,
        from_member: from_member.to_owned(),
        to_partition: mv.to_partition,
        to_run_id: mv.to_run_id.clone(),
        to_member: mv.to_member.clone(),
        map_epoch,
        sender_run_epoch,
        snapshot,
        refetch_stops,
        adopted: false,
    };
    serde_json::to_value(&req).expect("invariant: HandoffDomainRequest encodes")
}

async fn rollback_live_if_enabled(
    state: &State,
    rollback_live: bool,
    source_run_id: &RunId,
    map_epoch: u64,
    domains: impl IntoIterator<Item = String>,
) {
    if rollback_live {
        state
            .rollback_drained_domains_if_live(
                source_run_id,
                domains.into_iter().collect(),
                map_epoch,
            )
            .await;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "helper fencing live domains, emitting fence traces, and exporting source snapshots with rollback on error"
)]
async fn fence_and_export_handoff_source(
    state: &State,
    clock: &Clock,
    source_run_id: &RunId,
    from_member: &str,
    map_epoch: u64,
    moves: &[DomainMove],
    domains: &[String],
    origin: HandoffOrigin,
) -> Result<(SourceCleanup, u64, Vec<DomainHandoffSnapshot>), CallError> {
    if origin != HandoffOrigin::RemovalDrain {
        state
            .fence_live_domains(source_run_id, domains.to_vec())
            .await;
        for mv in moves {
            trace_fence_domain(&mv.domain_key, from_member, &mv.to_member, map_epoch);
        }
    }
    match export_handoff_source(state, source_run_id, domains.to_vec(), clock).await {
        Ok(source) => {
            let parts = source.into_parts();
            if matches!(parts.0, SourceCleanup::Live) {
                state.record_draining_out_epochs(source_run_id, map_epoch, domains.iter().cloned());
            }
            Ok(parts)
        }
        Err(error) => {
            rollback_live_if_enabled(
                state,
                origin == HandoffOrigin::Rebalance,
                source_run_id,
                map_epoch,
                domains.iter().cloned(),
            )
            .await;
            Err(error)
        }
    }
}

async fn reconcile_withdrawn_target_moves(
    state: &State,
    run_index: &RunIndex,
    crawl_id: &RunId,
    source_run_id: &RunId,
    map_epoch: u64,
    moves: Vec<DomainMove>,
) -> Result<Vec<String>, CallError> {
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    let outbound_lock = state.outbound_handoff_locks.one(source_run_id);
    let _outbound_guard = outbound_lock.lock().await;
    let mut reconciled = Vec::with_capacity(moves.len());
    for mv in moves {
        let key = OutboundHandoffKey {
            source_run_id: source_run_id.clone(),
            to_run_id: mv.to_run_id.clone(),
            domain_key: mv.domain_key.clone(),
            map_epoch,
        };
        match state.outbound_handoff_phase(&key) {
            Some(OutboundHandoffPhase::Completed) => {
                reconciled.push(mv.domain_key);
            }
            Some(OutboundHandoffPhase::PendingActivate {
                had_refetch_stops,
                cleanup,
                transferred_areas,
            }) => {
                // Withdrawn target already durably acked `PEER_HANDOFF_DOMAIN`:
                // commit source cleanup so this Partition clears `__goodfetch_draining_out`
                // without double-fetching (or clear only stale `draining_out` when
                // the domain was reassigned/re-adopted back to this source at a newer
                // epoch, #4512).
                if cleanup_acked_source_domain(
                    state,
                    run_index,
                    crawl_id,
                    source_run_id,
                    &mv.domain_key,
                    map_epoch,
                    had_refetch_stops,
                    &cleanup,
                    transferred_areas,
                )
                .await
                {
                    state.set_outbound_handoff_phase(key, OutboundHandoffPhase::Completed);
                    reconciled.push(mv.domain_key);
                }
            }
            None => {
                // Withdrawn target never acked `PEER_HANDOFF_DOMAIN` from this source:
                // this Partition still holds the authoritative pending items, so lift
                // ONLY a `PublishMap` `held_incoming` fence placed by that withdrawn
                // target's removal — never a newer epoch's fence from another member
                // or an installed snapshot awaiting `ActivateDomain` (#4512).
                let domain_lock = state.handoff_locks.one(source_run_id, &mv.domain_key);
                let _domain_guard = domain_lock.lock().await;
                if let Some(lift_epoch) = state.can_lift_withdrawn_target_hold(
                    crawl_id,
                    source_run_id,
                    &mv.domain_key,
                    &mv.to_member,
                    map_epoch,
                ) {
                    state
                        .unfence_domain_if_live(
                            source_run_id,
                            mv.domain_key.clone(),
                            Some(lift_epoch),
                        )
                        .await?;
                }
                reconciled.push(mv.domain_key);
            }
        }
    }
    Ok(reconciled)
}

#[expect(
    clippy::too_many_arguments,
    reason = "resumes prior outbound handoff phases for one drain_domains batch"
)]
async fn resume_prior_outbound_handoffs(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    run_index: &RunIndex,
    clock: &Clock,
    crawl_id: &RunId,
    source_run_id: &RunId,
    map_epoch: u64,
    moves: Vec<DomainMove>,
) -> (Vec<String>, Vec<DomainMove>) {
    let mut handed_off = Vec::new();
    let mut pending_activations = Vec::new();
    let mut fresh_moves = Vec::new();
    for mv in moves {
        let key = OutboundHandoffKey {
            source_run_id: source_run_id.clone(),
            to_run_id: mv.to_run_id.clone(),
            domain_key: mv.domain_key.clone(),
            map_epoch,
        };
        match state.outbound_handoff_phase(&key) {
            Some(OutboundHandoffPhase::Completed) => {
                handed_off.push(mv.domain_key);
            }
            Some(OutboundHandoffPhase::PendingActivate {
                had_refetch_stops,
                cleanup,
                transferred_areas,
            }) => {
                pending_activations.push((mv, key, had_refetch_stops, cleanup, transferred_areas));
            }
            None => fresh_moves.push(mv),
        }
    }
    for (mv, key, had_refetch_stops, cleanup, transferred_areas) in pending_activations {
        let retry_ctx = AckedMoveContext {
            state,
            peer,
            run_index,
            clock,
            crawl_id,
            source_run_id,
            map_epoch,
            cleanup: &cleanup,
            rollback_live: false,
        };
        if let Some(done_domain) = activate_and_cleanup_acked_move(
            &retry_ctx,
            mv,
            key,
            had_refetch_stops,
            &cleanup,
            transferred_areas,
        )
        .await
        {
            handed_off.push(done_domain);
        }
    }
    (handed_off, fresh_moves)
}

async fn send_and_finish_fresh_move(
    ctx: &AckedMoveContext<'_>,
    source_partition: u32,
    from_member: &str,
    run_epoch: u64,
    mv: DomainMove,
    snapshot: DomainHandoffSnapshot,
    remaining_domains: &mut BTreeSet<String>,
) -> Result<Option<String>, CallError> {
    let refetch_stops =
        match read_source_refetch_stops(ctx.run_index, ctx.source_run_id, &mv.domain_key).await {
            Ok(stops) => stops,
            Err(error) => {
                rollback_live_if_enabled(
                    ctx.state,
                    ctx.rollback_live,
                    ctx.source_run_id,
                    ctx.map_epoch,
                    std::mem::take(remaining_domains),
                )
                .await;
                return Err(error);
            }
        };
    let had_refetch_stops = !refetch_stops.is_empty();
    let transferred_areas: Vec<String> = snapshot.domain_state.keys().cloned().collect();
    trace_send_handoff(&mv.domain_key, from_member, &mv.to_member, ctx.map_epoch);
    let payload = build_handoff_payload(
        ctx.crawl_id,
        source_partition,
        from_member,
        &mv,
        ctx.map_epoch,
        run_epoch,
        snapshot,
        refetch_stops,
    );
    let ack = match send_handoff_with_retry(ctx.peer, ctx.clock, &mv, &payload).await {
        Ok(ack) => ack,
        Err(error) => {
            rollback_live_if_enabled(
                ctx.state,
                ctx.rollback_live,
                ctx.source_run_id,
                ctx.map_epoch,
                std::mem::take(remaining_domains),
            )
            .await;
            return Err(error);
        }
    };
    remaining_domains.remove(&mv.domain_key);
    Ok(
        finish_acked_or_unacked_move(ctx, mv, ack.acked, had_refetch_stops, transferred_areas)
            .await,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "handoff coordinator helper passing peer, run_index, clock, crawl/run ids, epoch, moves and origin"
)]
async fn execute_domain_handoffs(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    run_index: &RunIndex,
    clock: &Clock,
    crawl_id: &RunId,
    source_run_id: &RunId,
    source_partition: u32,
    map_epoch: u64,
    moves: Vec<DomainMove>,
    origin: HandoffOrigin,
) -> Result<Vec<String>, CallError> {
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    let outbound_lock = state.outbound_handoff_locks.one(source_run_id);
    let _outbound_guard = outbound_lock.lock().await;

    let (mut handed_off, fresh_moves) = resume_prior_outbound_handoffs(
        state,
        peer,
        run_index,
        clock,
        crawl_id,
        source_run_id,
        map_epoch,
        moves,
    )
    .await;
    if fresh_moves.is_empty() {
        return Ok(handed_off);
    }

    let from_member = peer.member_name().to_owned();
    let domains: Vec<String> = fresh_moves.iter().map(|m| m.domain_key.clone()).collect();
    let (cleanup, run_epoch, snapshots) = fence_and_export_handoff_source(
        state,
        clock,
        source_run_id,
        &from_member,
        map_epoch,
        &fresh_moves,
        &domains,
        origin,
    )
    .await?;
    let rollback_live =
        matches!(cleanup, SourceCleanup::Live) && origin == HandoffOrigin::Rebalance;
    let move_ctx = AckedMoveContext {
        state,
        peer,
        run_index,
        clock,
        crawl_id,
        source_run_id,
        map_epoch,
        cleanup: &cleanup,
        rollback_live,
    };
    let mut remaining_domains: BTreeSet<String> = domains.into_iter().collect();
    let mut by_domain: BTreeMap<String, _> = snapshots
        .into_iter()
        .map(|s| (s.domain_key.clone(), s))
        .collect();
    for mv in fresh_moves {
        trace_drain_inflight(&mv.domain_key, &from_member, map_epoch);
        let Some(snapshot) = by_domain.remove(&mv.domain_key) else {
            remaining_domains.remove(&mv.domain_key);
            rollback_live_if_enabled(
                state,
                rollback_live,
                source_run_id,
                map_epoch,
                [mv.domain_key],
            )
            .await;
            continue;
        };
        if let Some(done_domain) = send_and_finish_fresh_move(
            &move_ctx,
            source_partition,
            &from_member,
            run_epoch,
            mv,
            snapshot,
            &mut remaining_domains,
        )
        .await?
        {
            handed_off.push(done_domain);
        }
    }
    Ok(handed_off)
}

const ACTIVATE_MAX_ATTEMPTS: u32 = 5;
const ACTIVATE_INITIAL_BACKOFF: Duration = Duration::from_millis(25);

async fn activate_acked_domain(
    peer: &Arc<dyn GroupPeer>,
    clock: &Clock,
    crawl_id: &RunId,
    mv: &DomainMove,
    map_epoch: u64,
) -> Result<(), CallError> {
    let activate = ActivateDomainRequest {
        crawl_id: crawl_id.clone(),
        from_member: mv.from_member.clone(),
        from_partition: mv.from_partition,
        target_run_id: mv.to_run_id.clone(),
        member: mv.to_member.clone(),
        domain_key: mv.domain_key.clone(),
        map_epoch,
        reconcile_withdrawn_source: false,
    };
    let payload =
        serde_json::to_value(&activate).expect("invariant: ActivateDomainRequest encodes");
    let mut last_err = None;
    for attempt in 0..ACTIVATE_MAX_ATTEMPTS {
        match peer
            .call_member_extension(
                mv.to_member.clone(),
                mv.to_peer_address.clone(),
                PEER_ACTIVATE_DOMAIN.to_owned(),
                payload.clone(),
            )
            .await
            .and_then(|reply| activate.confirm(&reply))
        {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_err = Some(error);
                if attempt + 1 < ACTIVATE_MAX_ATTEMPTS {
                    let backoff = ACTIVATE_INITIAL_BACKOFF.saturating_mul(1_u32 << attempt.min(4));
                    clock.sleep(backoff).await;
                }
            }
        }
    }
    Err(last_err.expect("invariant: activate_acked_domain ran at least one attempt"))
}

async fn broadcast_publish_map(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    new_map: &PartitionMap,
    hold_by_member: &BTreeMap<String, Vec<String>>,
    hold_from_by_member: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<(), CallError> {
    let mut result = Ok(());
    for slot in &new_map.slots {
        let req = PublishMapRequest {
            crawl_id: crawl_id.clone(),
            map: new_map.clone(),
            hold_incoming_domains: hold_by_member
                .get(&slot.member)
                .cloned()
                .unwrap_or_default(),
            hold_incoming_from: hold_from_by_member
                .get(&slot.member)
                .cloned()
                .unwrap_or_default(),
            target_run_id: Some(slot.run_id.clone()),
        };
        let reply = peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_PUBLISH_MAP.to_owned(),
                serde_json::to_value(&req).expect("invariant: PublishMapRequest encodes"),
            )
            .await;
        // Continue delivery to every surviving member. Older peers may
        // acknowledge without reporting their effective epoch (ADR 0055).
        result = result.and(reply.and_then(|payload| {
            if payload.get("ok").is_some_and(|ok| ok.as_bool() != Some(true))
                || payload.get("map_epoch").is_some_and(|epoch| epoch.as_u64() != Some(new_map.map_epoch))
            {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("member `{}` did not acknowledge epoch {} for Partitioned crawl `{crawl_id}`", slot.member, new_map.map_epoch),
                ));
            }
            Ok(())
        }));
    }
    result
}

/// [`GroupMembershipHook`] handling Group member additions, removals, and
/// removal drains for live Partitioned crawls (ADRs 0054 and 0055).
pub(super) struct PartitionMembershipHook(pub(super) Arc<State>);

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
                    tracing::warn!(%crawl_id, %member, %error, "could not recheck deferred member");
                    continue;
                }
                Ok(Some(_)) => {}
            }
            match peer.is_lead().await {
                Ok(false) => return,
                Err(error) => {
                    tracing::warn!(%crawl_id, %error, "could not recheck leadership for deferred member");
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
                if pending.deferred.len() >= super::MAX_PARTITION_RUN_ENTRIES {
                    return false;
                }
                pending.deferred.insert(joining);
                true
            })
            .await
        {
            Ok((true, _)) => return,
            Ok((false, _)) => {
                tracing::error!(%crawl_id, "too many deferred Partition additions");
                return;
            }
            Err(error) => {
                tracing::warn!(%crawl_id, %member, %error, "could not record the deferred Partition addition");
            }
        }
    }
    tracing::error!(%crawl_id, %member, "exhausted deferred Partition addition retries");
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
                    tracing::warn!(%crawl_id, %error, "could not clear a departed member");
                    false
                }
            }
        }
        Err(error) => {
            tracing::warn!(%crawl_id, %error, "could not resolve deferred member");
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
        tracing::error!(%error, "could not commit the added Partition");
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

async fn send_drain_domains_with_warm_retry(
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

pub(super) fn ensure_added_handoff_reconciler(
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

fn wake_or_spawn_added_handoff_reconciler(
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
            tracing::warn!(%crawl_id, %error, "could not republish the Partition assignment");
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
            tracing::warn!(%crawl_id, %error, "could not persist confirmed domain transfers");
            (true, false)
        }
    }
}

/// Store hydration and Group connection can finish in either order. The
/// existing per-crawl reconciler bounds retries and coalesces wakeups.
pub(super) fn resume_publications(state: &Arc<State>) {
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
        let state = Arc::clone(&self.0);
        let run_id = run_id.clone();
        let policy = super::ForwardDurabilityPolicy::from_resolved(settings);
        Box::pin(async move {
            state.hydrate().await?;
            let Some((crawl, index)) = state.partition_of(&run_id) else {
                return Ok(());
            };
            let slot = crawl
                .map
                .slot(index)
                .filter(|slot| {
                    slot.run_id == run_id
                        && state
                            .peer()
                            .is_some_and(|peer| peer.member_name() == slot.member)
                })
                .ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        "the Partition has no local owner",
                    )
                })?;
            state
                .commit_report_budget(
                    &crawl.crawl_id,
                    policy.report_domain_bytes,
                    Some(slot.clone()),
                )
                .await?;
            state.set_durability_policy(run_id, policy);
            Ok(())
        })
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
            .user_store(&super::STORE)
            .expect("invariant: Partitioned crawl contribution registers its store");
        state.bind_store(store.clone());
        state.remember_engine(engine);
        Box::pin(async move {
            if let Err(error) = state.hydrate().await {
                tracing::error!(%error, "could not restore Partition ownership");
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
                tracing::error!(%error, "could not restore Partitions for membership change");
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
                tracing::error!(%error, "could not restore Partitions for membership change");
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
                    tracing::error!(%error, "could not commit and publish the removed Partition");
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
                tracing::error!(%error, "could not restore Partitions for removal");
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
                    run_id = %part_run_id,
                    %error,
                    "removal drain handoff failed; skipping archival for `runs adopt`"
                );
            }
            Some(Ok(ref handed_off)) => {
                tracing::warn!(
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
