//! Domain transfer between Partitions (ADRs 0052, 0054, 0055 and 0142).
//!
//! Size: assignment publication, source fencing, transfer, activation and
//! cleanup must agree on which owner can admit a domain after a lost reply.
//! Peer requests and Group membership changes both drive this sequence.

mod handlers;
mod membership;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_crawl::partition::DomainHandoffSnapshot;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::{CallError, GroupPeer, RunIndex};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{Lifecycle, RunId};
use serde_json::Value;

pub(super) use self::handlers::{
    ActivateDomainHandler, ArchivePartitionHandler, DrainDomainsHandler, ForwardRecoveredHandler,
    ForwardStatusHandler, HandoffDomainHandler, ListDomainsHandler, PublishMapHandler,
    RemoveMemberMapHandler, ReportIncompleteForwardHandler, RerouteAdoptedDomainHandler,
    ResolveForwardOwnerHandler,
};
#[cfg(test)]
pub(super) use self::membership::ensure_added_handoff_reconciler;
pub(super) use self::membership::{PartitionMembershipHook, resume_publications};
use super::{
    HOST_HANDLES_UNINITIALIZED, OutboundHandoffKey, OutboundHandoffPhase, State,
    is_host_handles_uninitialized, warm_member_host_handles,
};
use crate::handoff::{
    ActivateDomainRequest, DomainMove, EndedSourceError, HandoffDomainRequest,
    HandoffDomainResponse, PEER_ACTIVATE_DOMAIN, PEER_HANDOFF_DOMAIN, PEER_PUBLISH_MAP,
    PublishMapRequest, TransferredRefetchStop, compute_moves, map_without_member,
    read_ended_domain_snapshots, remove_ended_domain_state, trace_drain_inflight,
    trace_fence_domain, trace_publish_map, trace_send_handoff,
};
use crate::rendezvous::PartitionMap;
use crate::store::{PartitionedCrawlRecord, PublicationSource};

// Keep the original tracing target when a handler moves into a child module.
const LOG_TARGET: &str = module_path!();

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
