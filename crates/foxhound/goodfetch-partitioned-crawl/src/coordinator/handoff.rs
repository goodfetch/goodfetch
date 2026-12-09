//! Partitioned crawl handoff peer-extension handlers, membership rebalancing,
//! removal drain orchestration, and departing-Partition archival (ADRs 0052,
//! 0054, 0055 and 0142).
//!
//! Size: one concern, the Partitioned crawl handoff and Group membership
//! lifecycle routines (`partition.publish_map`, `partition.drain_domains`,
//! `partition.handoff_domain`, `partition.activate_domain`,
//! `partition.remove_member_map`, `partition.list_domains`,
//! `partition.archive_partition`, and `PartitionMembershipHook`) kept together
//! so live/ended handoff orchestration, activation, and archival stay coherent.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_crawl::partition::DomainHandoffSnapshot;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::{
    CallError, GroupMembershipContext, GroupMembershipHook, GroupPeer, PeerExtensionAnswer,
    PeerExtensionHandler, RunIndex,
};
use goodfetch_protocol::foxhound::crawl::{CRAWL_START, CrawlStartParams};
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::dataset_view::{DATASET_LIST, DatasetList};
use goodfetch_protocol::group::LeadEpoch;
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{
    Lifecycle, RUN_PROGRESS_READ, RUN_REPORT, RUN_USAGE, RunId, RunProgress, RunReport, RunUsage,
};
use serde_json::{Value, json};

use super::{PEER_PREPARE_MEMBER, PEER_REGISTER, PreparedPartition, State};
use crate::handoff::{
    ActivateDomainRequest, ArchivePartitionRequest, DrainDomainsRequest, DrainDomainsResponse,
    EndedSourceError, FencedDomainMove, HandoffDomainRequest, HandoffDomainResponse,
    ListDomainsRequest, ListDomainsResponse, PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION,
    PEER_DRAIN_DOMAINS, PEER_HANDOFF_DOMAIN, PEER_LIST_DOMAINS, PEER_PUBLISH_MAP,
    PEER_REMOVE_MEMBER_MAP, PublishMapRequest, RemoveMemberMapRequest, RemoveMemberMapResponse,
    RerouteAdoptedDomainRequest, RerouteAdoptedDomainResponse, TransferredRefetchStop,
    compute_moves, install_ended_domain_snapshot, map_with_added_member, map_without_member,
    read_ended_domain_snapshots, read_partition_records_offline, remove_ended_domain_state,
    trace_ack_handoff, trace_admit_domain, trace_drain_inflight, trace_fence_domain,
    trace_publish_map, trace_send_handoff,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{ArchivedPartition, PartitionedCrawlRecord};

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

/// Source-side post-ack cleanup metadata for a single handoff batch.
enum SourceCleanup {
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
            let record = match state.get_known(&req.crawl_id) {
                Some(mut existing) => {
                    existing.map = req.map.clone();
                    existing
                }
                None => PartitionedCrawlRecord {
                    crawl_id: req.crawl_id.clone(),
                    map: req.map.clone(),
                    created_at: 0,
                    domain_keys: BTreeMap::new(),
                    start_params: None,
                    known_domains: BTreeSet::new(),
                    departed: Vec::new(),
                },
            };
            state.persist_local_sqlite(&record);
            state.cache_record(record);
            if !req.hold_incoming_domains.is_empty()
                && let Some(target_run_id) = req.target_run_id
            {
                state
                    .hold_incoming_domains_if_live(&target_run_id, req.hold_incoming_domains)
                    .await;
            }
            Ok(json!({ "ok": true, "map_epoch": req.map.map_epoch }))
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
                    "drain_domains invoked without active host handles",
                ));
            };
            let handed_off = execute_domain_handoffs(
                &state,
                &peer,
                &run_index,
                &clock,
                &req.crawl_id,
                &req.source_run_id,
                req.source_partition,
                req.map_epoch,
                req.moves,
            )
            .await?;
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
            Err(EndedSourceError::NotEnded { .. }) => return Ok(false),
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
    target_run_id: &RunId,
    snapshot: DomainHandoffSnapshot,
    initially_live: bool,
    offline_adopt_eligible: bool,
) -> Result<Option<usize>, CallError> {
    if initially_live {
        match state
            .install_domain_handoff_if_live(target_run_id, snapshot.clone())
            .await?
        {
            HandoffInstall::Installed(installed) => Ok(Some(installed)),
            HandoffInstall::TargetNotLive if offline_adopt_eligible => Ok(
                install_offline_adopted_domain(state, target_run_id, snapshot)
                    .await?
                    .then_some(0),
            ),
            HandoffInstall::TargetNotLive => Ok(None),
        }
    } else {
        Ok(
            install_offline_adopted_domain(state, target_run_id, snapshot)
                .await?
                .then_some(0),
        )
    }
}

fn decline_not_live_handoff(req: &HandoffDomainRequest, domain_key: &str) -> Value {
    tracing::warn!(
        crawl_id = %req.crawl_id,
        target_run_id = %req.to_run_id,
        domain = %domain_key,
        map_epoch = req.map_epoch,
        "declining domain handoff because target Partition is not live"
    );
    serde_json::to_value(HandoffDomainResponse {
        acked: false,
        map_epoch: req.map_epoch,
        installed: 0,
        already_activated: false,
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
            let domain_key = req.snapshot.domain_key.clone();
            if req.adopted && state.is_activated(&req.to_run_id, &domain_key, req.map_epoch) {
                return Ok(serde_json::to_value(HandoffDomainResponse {
                    acked: true,
                    map_epoch: req.map_epoch,
                    installed: 0,
                    already_activated: true,
                })
                .expect("invariant: HandoffDomainResponse encodes"));
            }
            let offline_adopt_eligible = req.adopted && req.snapshot.pending.is_empty();
            let initially_live = state.runtime.is_live(&req.to_run_id).await;
            if !initially_live && !offline_adopt_eligible {
                return Ok(decline_not_live_handoff(&req, &domain_key));
            }
            let run_index = state.run_index();
            if !req.refetch_stops.is_empty() && run_index.is_none() {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "cannot record {} transferred refetch stop(s) on `{}` without a Run index handle",
                        req.refetch_stops.len(),
                        req.to_run_id
                    ),
                ));
            }
            // Step 1: Write transferred Wall allowance refetch stops to
            // `run-index.sqlite` BEFORE committing the snapshot to `run.sqlite`
            // (ADRs 0052 and 0054, #4502).
            let inserted_stop_domains = if let Some(ref run_index) = run_index {
                install_transferred_refetch_stops(
                    run_index,
                    &req.to_run_id,
                    &domain_key,
                    req.refetch_stops.clone(),
                )
                .await?
            } else {
                Vec::new()
            };
            // Step 2: Commit snapshot into live `run.sqlite` (with durable
            // `__goodfetch_held_incoming`), or fall back to offline install for
            // `runs adopt` when `pending.is_empty()` and the target Partition
            // is already ended (#4501).
            let installed = match commit_handoff_snapshot_or_offline(
                &state,
                &req.to_run_id,
                req.snapshot.clone(),
                initially_live,
                offline_adopt_eligible,
            )
            .await
            {
                Ok(Some(installed)) => installed,
                Ok(None) => {
                    if let Some(ref run_index) = run_index {
                        rollback_inserted_refetch_stops(
                            run_index,
                            &req.to_run_id,
                            &inserted_stop_domains,
                        )
                        .await;
                    }
                    return Ok(decline_not_live_handoff(&req, &domain_key));
                }
                Err(error) => {
                    if let Some(ref run_index) = run_index {
                        rollback_inserted_refetch_stops(
                            run_index,
                            &req.to_run_id,
                            &inserted_stop_domains,
                        )
                        .await;
                    }
                    return Err(error);
                }
            };
            state.record_domains(&req.crawl_id, [domain_key.clone()]);
            if !req.adopted {
                trace_ack_handoff(&domain_key, &req.from_member, &req.to_member, req.map_epoch);
            }
            Ok(serde_json::to_value(HandoffDomainResponse {
                acked: true,
                map_epoch: req.map_epoch,
                installed,
                already_activated: false,
            })
            .expect("invariant: HandoffDomainResponse encodes"))
        })
    }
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
            if !state.is_activated(&req.target_run_id, &req.domain_key, req.map_epoch) {
                state
                    .unfence_domain_if_live(&req.target_run_id, req.domain_key.clone())
                    .await?;
                if state.record_activated(&req.target_run_id, &req.domain_key, req.map_epoch) {
                    trace_admit_domain(&req.domain_key, &req.member, req.map_epoch);
                }
            }
            Ok(json!({ "ok": true }))
        })
    }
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
            let Some(mut record) = state.get_known(&req.crawl_id) else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{}`", req.crawl_id),
                ));
            };
            if !req.moving_domains.is_empty() {
                state.record_domains(&req.crawl_id, req.moving_domains.iter().cloned());
                record
                    .known_domains
                    .extend(req.moving_domains.iter().cloned());
            }
            let old_map = record.map.clone();
            if let Some(new_map) = map_without_member(&old_map, &req.member) {
                let mut all_domains: BTreeSet<String> =
                    state.known_domains_of(&req.crawl_id).into_iter().collect();
                all_domains.extend(req.moving_domains.iter().cloned());
                let domain_list: Vec<String> = all_domains.into_iter().collect();
                let req_moving: BTreeSet<&str> =
                    req.moving_domains.iter().map(String::as_str).collect();
                let mut hold_by_member = req.hold_by_member;
                let mut fenced_moves = Vec::new();
                for mv in compute_moves(&old_map, &new_map, &domain_list) {
                    if mv.from_member == req.member {
                        if req.from_removal_drain && req_moving.contains(mv.domain_key.as_str()) {
                            fenced_moves.push(FencedDomainMove {
                                domain_key: mv.domain_key.clone(),
                                from_member: mv.from_member,
                                to_member: mv.to_member.clone(),
                                map_epoch: new_map.map_epoch,
                            });
                        }
                        let entry = hold_by_member.entry(mv.to_member).or_default();
                        if !entry.contains(&mv.domain_key) {
                            entry.push(mv.domain_key);
                        }
                    }
                }
                if !fenced_moves.is_empty() {
                    state.record_fenced_removals(&req.crawl_id, fenced_moves);
                }
                trace_publish_map(new_map.map_epoch);
                record.map = new_map.clone();
                state.persist_local_sqlite(&record);
                state.cache_record(record.clone());
                if let Some(peer) = state.peer() {
                    broadcast_publish_map(&peer, &req.crawl_id, &new_map, &hold_by_member).await;
                }
            }
            let already_fenced_domains = state.fenced_removals_for(&req.crawl_id, &req.member);
            Ok(serde_json::to_value(RemoveMemberMapResponse {
                map: record.map,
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
            let domains = state.seal_and_list_domains(&req.run_id).await;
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
            let Some(mut record) = state.get_known(&req.crawl_id) else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{}`", req.crawl_id),
                ));
            };
            if let Some(existing) = record
                .departed
                .iter_mut()
                .find(|entry| entry.run_id == req.archived.run_id)
            {
                *existing = req.archived;
            } else {
                record.departed.push(req.archived);
            }
            state.persist_local_sqlite(&record);
            state.cache_record(record.clone());
            if let Some(peer) = state.peer() {
                let record_json = serde_json::to_value(&record)
                    .expect("invariant: PartitionedCrawlRecord encodes");
                for slot in &record.map.slots {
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
            let Some(mut record) = state.get_known(&req.crawl_id) else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{}`", req.crawl_id),
                ));
            };
            let Some(peer) = state.peer() else {
                return Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                    map: None,
                    target: None,
                })
                .expect("invariant: RerouteAdoptedDomainResponse encodes"));
            };
            let candidates: Vec<PartitionSlot> = record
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
            let Some(new_map) = record
                .map
                .with_domain_override(req.domain_key.clone(), target.partition)
            else {
                return Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                    map: None,
                    target: None,
                })
                .expect("invariant: RerouteAdoptedDomainResponse encodes"));
            };
            trace_publish_map(new_map.map_epoch);
            record.map = new_map.clone();
            record.known_domains.insert(req.domain_key.clone());
            state.record_domains(&req.crawl_id, [req.domain_key.clone()]);
            state.persist_local_sqlite(&record);
            state.cache_record(record);
            let mut hold_by_member = BTreeMap::new();
            hold_by_member.insert(target.member.clone(), vec![req.domain_key]);
            broadcast_publish_map(&peer, &req.crawl_id, &new_map, &hold_by_member).await;
            Ok(serde_json::to_value(RerouteAdoptedDomainResponse {
                map: Some(new_map),
                target: Some(target),
            })
            .expect("invariant: RerouteAdoptedDomainResponse encodes"))
        })
    }
}

async fn install_transferred_refetch_stops(
    run_index: &RunIndex,
    target_run_id: &RunId,
    domain_key: &str,
    stops: Vec<TransferredRefetchStop>,
) -> Result<Vec<String>, CallError> {
    let mut inserted_stop_domains = Vec::new();
    for stop in stops {
        let stop_domain = stop.domain.clone();
        let existed = match run_index
            .refetch_stops_for_run_domain(target_run_id, &stop_domain)
            .await
        {
            Ok(existing) => !existing.is_empty(),
            Err(error) => {
                rollback_inserted_refetch_stops(run_index, target_run_id, &inserted_stop_domains)
                    .await;
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "failed checking existing refetch stop on `{target_run_id}` for domain `{stop_domain}`: {error}"
                    ),
                ));
            }
        };
        if let Err(error) = run_index
            .record_transferred_refetch_stop(stop.into_index(target_run_id.clone()))
            .await
        {
            rollback_inserted_refetch_stops(run_index, target_run_id, &inserted_stop_domains).await;
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "failed recording transferred refetch stop on `{target_run_id}` for domain `{domain_key}`: {error}"
                ),
            ));
        }
        if !existed && !inserted_stop_domains.contains(&stop_domain) {
            inserted_stop_domains.push(stop_domain);
        }
    }
    Ok(inserted_stop_domains)
}

async fn rollback_inserted_refetch_stops(
    run_index: &RunIndex,
    target_run_id: &RunId,
    inserted_domains: &[String],
) {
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

async fn send_handoff_with_retry(
    peer: &Arc<dyn GroupPeer>,
    clock: &Clock,
    mv: &crate::handoff::DomainMove,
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

async fn cleanup_acked_source_domain(
    state: &State,
    run_index: &RunIndex,
    source_run_id: &RunId,
    domain_key: &str,
    had_refetch_stops: bool,
    cleanup: &SourceCleanup,
    transferred_areas: Vec<String>,
) {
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
            if let Err(error) = state
                .commit_drained_domain_if_live(source_run_id, domain_key.to_owned())
                .await
            {
                tracing::warn!(
                    run_id = %source_run_id,
                    domain = %domain_key,
                    %error,
                    "failed committing drained domain rows on live source after ack"
                );
            }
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
        }
        SourceCleanup::Ended { .. } => {}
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
/// 4. Removes transferred refetch stops (and ended-source `partition_domain_state`)
///    from the old owner only after ack and sends `partition.activate_domain` so
///    the new owner starts admitting ONLY after acknowledgement (ADR 0054).
#[expect(
    clippy::too_many_arguments,
    reason = "handoff coordinator helper passing peer, run_index, clock, crawl/run ids, epoch and domain moves"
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
    moves: Vec<crate::handoff::DomainMove>,
) -> Result<Vec<String>, CallError> {
    if moves.is_empty() {
        return Ok(Vec::new());
    }
    let from_member = peer.member_name().to_owned();
    let domains: Vec<String> = moves.iter().map(|m| m.domain_key.clone()).collect();
    // Fence moving domains in the Admission gate first so no new fetch can
    // start after `trace_fence_domain` is emitted, keeping `PartitionHandoff.tla`
    // (`fenced` -> `drained` -> `sent` -> `acked` -> `admit`) exact.
    state
        .fence_live_domains(source_run_id, domains.clone())
        .await;
    for mv in &moves {
        trace_fence_domain(&mv.domain_key, &from_member, &mv.to_member, map_epoch);
    }
    let (cleanup, run_epoch, snapshots) =
        export_handoff_source(state, source_run_id, domains, clock)
            .await?
            .into_parts();
    let mut by_domain: BTreeMap<String, _> = snapshots
        .into_iter()
        .map(|s| (s.domain_key.clone(), s))
        .collect();
    let mut handed_off = Vec::new();
    for mv in moves {
        trace_drain_inflight(&mv.domain_key, &from_member, map_epoch);
        let Some(snapshot) = by_domain.remove(&mv.domain_key) else {
            continue;
        };
        let refetch_stops =
            read_source_refetch_stops(run_index, source_run_id, &mv.domain_key).await?;
        let had_refetch_stops = !refetch_stops.is_empty();
        let transferred_areas: Vec<String> = snapshot.domain_state.keys().cloned().collect();
        trace_send_handoff(&mv.domain_key, &from_member, &mv.to_member, map_epoch);
        let req = HandoffDomainRequest {
            crawl_id: crawl_id.clone(),
            from_partition: source_partition,
            from_member: from_member.clone(),
            to_partition: mv.to_partition,
            to_run_id: mv.to_run_id.clone(),
            to_member: mv.to_member.clone(),
            map_epoch,
            sender_run_epoch: run_epoch,
            snapshot,
            refetch_stops,
            adopted: false,
        };
        let payload = serde_json::to_value(&req).expect("invariant: HandoffDomainRequest encodes");
        let ack = send_handoff_with_retry(peer, clock, &mv, &payload).await?;
        if ack.acked {
            if let Err(error) = activate_acked_domain(peer, crawl_id, &mv, map_epoch).await {
                tracing::warn!(
                    crawl_id = %crawl_id,
                    source_run_id = %source_run_id,
                    target_run_id = %mv.to_run_id,
                    to_member = %mv.to_member,
                    domain = %mv.domain_key,
                    map_epoch,
                    %error,
                    "failed activating acked domain on receiver; skipping source cleanup and continuing remaining handoffs"
                );
                continue;
            }
            cleanup_acked_source_domain(
                state,
                run_index,
                source_run_id,
                &mv.domain_key,
                had_refetch_stops,
                &cleanup,
                transferred_areas,
            )
            .await;
            handed_off.push(mv.domain_key);
        } else {
            log_unacked_domain_handoff(
                crawl_id,
                source_run_id,
                &mv.to_run_id,
                &mv.domain_key,
                map_epoch,
                &cleanup,
            );
        }
    }
    Ok(handed_off)
}

async fn activate_acked_domain(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    mv: &crate::handoff::DomainMove,
    map_epoch: u64,
) -> Result<(), CallError> {
    let activate = ActivateDomainRequest {
        crawl_id: crawl_id.clone(),
        target_run_id: mv.to_run_id.clone(),
        member: mv.to_member.clone(),
        domain_key: mv.domain_key.clone(),
        map_epoch,
    };
    let _ = peer
        .call_member_extension(
            mv.to_member.clone(),
            mv.to_peer_address.clone(),
            PEER_ACTIVATE_DOMAIN.to_owned(),
            serde_json::to_value(&activate).expect("invariant: ActivateDomainRequest encodes"),
        )
        .await?;
    Ok(())
}

async fn broadcast_publish_map(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    new_map: &PartitionMap,
    hold_by_member: &BTreeMap<String, Vec<String>>,
) {
    for slot in &new_map.slots {
        let req = PublishMapRequest {
            crawl_id: crawl_id.clone(),
            map: new_map.clone(),
            hold_incoming_domains: hold_by_member
                .get(&slot.member)
                .cloned()
                .unwrap_or_default(),
            target_run_id: Some(slot.run_id.clone()),
        };
        let _ = peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_PUBLISH_MAP.to_owned(),
                serde_json::to_value(&req).expect("invariant: PublishMapRequest encodes"),
            )
            .await;
    }
}

/// [`GroupMembershipHook`] handling Group member additions, removals, and
/// removal drains for live Partitioned crawls (ADRs 0054 and 0055).
pub(super) struct PartitionMembershipHook(pub(super) Arc<State>);

async fn rebalance_crawl_for_added_member(
    state: &State,
    mut record: PartitionedCrawlRecord,
    member: &str,
    peer_address: &str,
    ctx: &GroupMembershipContext,
) {
    let Some(params) = state
        .get_start_params(&record.crawl_id)
        .or_else(|| record.start_params.clone())
    else {
        return;
    };
    if !any_partition_running(&ctx.peer, &record.map).await {
        return;
    }
    let old_map = record.map.clone();
    let Some((new_map, new_slot)) = map_with_added_member(
        &old_map,
        &record.crawl_id,
        member.to_owned(),
        peer_address.to_owned(),
    ) else {
        return;
    };
    // Query every existing Partition (sealing open batches) so domains
    // dynamically discovered on remote worker Partitions are fenced on the new
    // member before draining/transferring (ADRs 0054 and 0142).
    let mut domain_set: BTreeSet<String> = state
        .known_domains_of(&record.crawl_id)
        .into_iter()
        .collect();
    for slot in &old_map.slots {
        let req = ListDomainsRequest {
            crawl_id: record.crawl_id.clone(),
            run_id: slot.run_id.clone(),
        };
        if let Ok(raw) = ctx
            .peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_LIST_DOMAINS.to_owned(),
                serde_json::to_value(&req).expect("invariant: ListDomainsRequest encodes"),
            )
            .await
            && let Ok(resp) = serde_json::from_value::<ListDomainsResponse>(raw)
        {
            domain_set.extend(resp.domains);
        }
    }
    state.record_domains(&record.crawl_id, domain_set.iter().cloned());
    record.known_domains.extend(domain_set.iter().cloned());
    let domains: Vec<String> = domain_set.into_iter().collect();
    let moves = compute_moves(&old_map, &new_map, &domains);
    let held_for_new: Vec<String> = moves.iter().map(|m| m.domain_key.clone()).collect();

    if !prepare_and_start_added_partition(
        &record.crawl_id,
        &new_map,
        &new_slot,
        &held_for_new,
        &params,
        ctx,
    )
    .await
    {
        return;
    }

    trace_publish_map(new_map.map_epoch);
    record.map = new_map.clone();
    state.persist_local_sqlite(&record);
    state.cache_record(record.clone());

    let mut hold_by_member = BTreeMap::new();
    hold_by_member.insert(new_slot.member.clone(), held_for_new.clone());
    broadcast_publish_map(&ctx.peer, &record.crawl_id, &new_map, &hold_by_member).await;
    drain_and_activate_added_domains(
        &ctx.peer,
        &record.crawl_id,
        &old_map,
        &new_map,
        &new_slot,
        moves,
        held_for_new,
    )
    .await;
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
    ctx: &GroupMembershipContext,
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
    let mut prepared_ok = false;
    for attempt in 0..30_u32 {
        if ctx
            .peer
            .call_member_extension(
                new_slot.member.clone(),
                new_slot.peer_address.clone(),
                PEER_PREPARE_MEMBER.to_owned(),
                prepared_payload.clone(),
            )
            .await
            .is_ok()
        {
            prepared_ok = true;
            break;
        }
        if attempt + 1 < 30 {
            ctx.clock.sleep(Duration::from_millis(100)).await;
        }
    }
    if !prepared_ok {
        return false;
    }
    let mut member_params = params.clone();
    member_params.run_id = Some(new_slot.run_id.as_str().to_owned());
    member_params.partitions = None;
    member_params.group_member = None;
    member_params.limits.clear();
    if params.extraction.is_some() || params.declaration.is_some() {
        member_params.detached = true;
    }
    ctx.peer
        .call_member_rpc(
            new_slot.member.clone(),
            new_slot.peer_address.clone(),
            CRAWL_START.name.to_owned(),
            serde_json::to_value(&member_params).expect("invariant: CrawlStartParams encodes"),
        )
        .await
        .is_ok()
}

async fn drain_and_activate_added_domains(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    old_map: &PartitionMap,
    new_map: &PartitionMap,
    new_slot: &PartitionSlot,
    moves: Vec<crate::handoff::DomainMove>,
    held_for_new: Vec<String>,
) {
    let mut moves_by_old: BTreeMap<u32, Vec<crate::handoff::DomainMove>> = BTreeMap::new();
    for mv in moves {
        moves_by_old.entry(mv.from_partition).or_default().push(mv);
    }
    let mut activated = BTreeSet::new();
    for (old_part, part_moves) in moves_by_old {
        let Some(old_slot) = old_map.slot(old_part) else {
            continue;
        };
        let drain_req = DrainDomainsRequest {
            crawl_id: crawl_id.clone(),
            source_run_id: old_slot.run_id.clone(),
            source_partition: old_slot.partition,
            map_epoch: new_map.map_epoch,
            moves: part_moves,
        };
        match peer
            .call_member_extension(
                old_slot.member.clone(),
                old_slot.peer_address.clone(),
                PEER_DRAIN_DOMAINS.to_owned(),
                serde_json::to_value(&drain_req).expect("invariant: DrainDomainsRequest encodes"),
            )
            .await
        {
            Ok(raw) => match serde_json::from_value::<DrainDomainsResponse>(raw) {
                Ok(resp) => {
                    activated.extend(resp.handed_off);
                }
                Err(error) => {
                    tracing::warn!(
                        crawl_id = %crawl_id,
                        source_run_id = %old_slot.run_id,
                        from_member = %old_slot.member,
                        map_epoch = new_map.map_epoch,
                        %error,
                        "failed decoding `partition.drain_domains` response during member addition"
                    );
                }
            },
            Err(error) => {
                tracing::warn!(
                    crawl_id = %crawl_id,
                    source_run_id = %old_slot.run_id,
                    from_member = %old_slot.member,
                    map_epoch = new_map.map_epoch,
                    %error,
                    "`partition.drain_domains` failed during member addition"
                );
            }
        }
    }
    for domain_key in held_for_new {
        if !activated.contains(&domain_key) {
            tracing::warn!(
                crawl_id = %crawl_id,
                target_run_id = %new_slot.run_id,
                to_member = %new_slot.member,
                domain = %domain_key,
                map_epoch = new_map.map_epoch,
                "domain was not acked during member-addition drain; leaving fenced on new Partition"
            );
        }
    }
}

impl GroupMembershipHook for PartitionMembershipHook {
    fn on_member_added(
        &self,
        member: String,
        peer_address: String,
        ctx: GroupMembershipContext,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            state.remember_membership_context(&ctx);
            let local_member = ctx.peer.member_name();
            for record in state.all_known_crawls() {
                for slot in &record.map.slots {
                    if slot.member == local_member {
                        let _ = state.resolve_run_folder(&slot.run_id).await;
                    }
                }
                rebalance_crawl_for_added_member(&state, record, &member, &peer_address, &ctx)
                    .await;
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
            for mut record in state.all_known_crawls() {
                let old_map = record.map.clone();
                if let Some(new_map) = map_without_member(&old_map, &member) {
                    let domains = state.known_domains_of(&record.crawl_id);
                    let mut hold_by_member: BTreeMap<String, Vec<String>> = BTreeMap::new();
                    for mv in compute_moves(&old_map, &new_map, &domains) {
                        if mv.from_member == member {
                            hold_by_member
                                .entry(mv.to_member)
                                .or_default()
                                .push(mv.domain_key);
                        }
                    }
                    trace_publish_map(new_map.map_epoch);
                    record.map = new_map.clone();
                    state.persist_local_sqlite(&record);
                    state.cache_record(record.clone());
                    broadcast_publish_map(&ctx.peer, &record.crawl_id, &new_map, &hold_by_member)
                        .await;
                }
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
            state.remember_membership_context(&ctx);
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
    let mut domains: BTreeSet<String> = state.known_domains_of(crawl_id).into_iter().collect();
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

    let now = ctx.clock.now();
    if now >= deadline {
        if !moves.is_empty() {
            let move_domains: Vec<String> = moves.iter().map(|m| m.domain_key.clone()).collect();
            state.fence_live_domains(part_run_id, move_domains).await;
            for mv in &moves {
                trace_fence_domain(&mv.domain_key, member, &mv.to_member, new_map.map_epoch);
            }
        }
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
    let mut hold_by_member: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Some(expected_new_map) = map_without_member(old_map, member) {
        for mv in compute_moves(old_map, &expected_new_map, domain_list) {
            if mv.from_member == member {
                hold_by_member
                    .entry(mv.to_member)
                    .or_default()
                    .push(mv.domain_key);
            }
        }
    }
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
            })
            .expect("invariant: RemoveMemberMapRequest encodes"),
        )
        .await
        .ok()?;
    serde_json::from_value::<RemoveMemberMapResponse>(raw)
        .ok()
        .map(|resp| resp.map)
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
