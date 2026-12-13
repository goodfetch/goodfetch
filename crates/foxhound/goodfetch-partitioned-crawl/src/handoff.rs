//! Fenced domain handoff when Group members change, per-domain state transfer
//! (including Wall allowance refetch stops, ADR 0052), TLA+ trace emission
//! (`goodfetch::partition`, ADR 0060), and `runs adopt` completion from a
//! removed Group member's kept volume (ADR 0054 and ADR 0055).
//!
//! Size: one concern, the Partitioned crawl handoff wire types, TLA+ trace
//! emitters, map-transition helpers, kept-volume reader, and `PartitionAdoptHook`
//! kept together so handoff protocol definitions and `runs adopt` orchestration
//! stay coherent.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_crawl::partition::{
    ADOPTED_DOMAIN_STATE_AREA, ARCHIVED_DOMAIN_STATE_AREA, DomainHandoffItem,
    DomainHandoffSnapshot, PARTITION_SENTINEL_DOMAIN_KEY, collect_domain_seen_fingerprints,
    distinct_handoff_visited_domains,
};
use goodfetch_engine::{
    AdoptHookOutcome, AdoptPeerClient, CallError, RefetchStopped, RunAdoptHook,
};
use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{AdoptedRun, RunId};
use rusqlite::{Connection, OptionalExtension as _};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::read_partition_membership;

mod ended_source;

pub(crate) use ended_source::{
    EndedSourceError, delete_refetch_stops_atomic, insert_transferred_refetch_stops_atomic,
    install_ended_domain_snapshot, lookup_run_folder_in_index, read_ended_domain_snapshots,
    read_partition_dataset_records_offline, read_partition_records_offline,
    remove_ended_domain_state,
};

/// Tracing target for `PartitionHandoff.tla` / `TracePartitionHandoff.tla`
/// transitions (ADRs 0054 and 0060).
pub const TARGET: &str = "goodfetch::partition";

/// Peer extension method broadcasting a newly published [`PartitionMap`] at a
/// higher `partition_map_epoch` and fencing moving domains on old/new owners.
pub const PEER_PUBLISH_MAP: &str = "partition.publish_map";

/// Peer extension method instructing an old owner Partition to fence, wait for
/// in-flight requests, seal its Run-state batch, and hand off its moving
/// domains to their new owners.
pub const PEER_DRAIN_DOMAINS: &str = "partition.drain_domains";

/// Peer extension method delivering one moving domain's pending URLs, seen
/// fingerprints, Wall allowance refetch stops, and attached per-domain state to
/// its new owner Partition (returning an acknowledgement before the new owner
/// begins admitting).
pub const PEER_HANDOFF_DOMAIN: &str = "partition.handoff_domain";

/// Peer extension method lifting the handoff fence on the new owner once the
/// handoff has been acknowledged.
pub const PEER_ACTIVATE_DOMAIN: &str = "partition.activate_domain";

/// Peer extension method on the Lead Daemon used by a leaving member or
/// `runs adopt` to remove a departed member from a crawl's [`PartitionMap`]
/// under a higher `partition_map_epoch` and return the current map.
pub const PEER_REMOVE_MEMBER_MAP: &str = "partition.remove_member_map";

/// Peer extension method querying a Partition for all distinct domain keys it
/// has discovered (after sealing its open Run-state batch, ADRs 0054 and 0142).
pub const PEER_LIST_DOMAINS: &str = "partition.list_domains";

/// Peer extension method archiving a departing Partition's final `RunReport`,
/// `RunUsage`, and committed `DatasetRecord`s on the Lead Daemon before
/// removal (ADR 0054).
pub const PEER_ARCHIVE_PARTITION: &str = "partition.archive_partition";

/// Peer extension method on the Lead Daemon used during `runs adopt` when a
/// domain with pending work items cannot be accepted by its primary rendezvous
/// owner (already `Lifecycle::Finished`): assigns an explicit `domain_overrides`
/// entry to the next live Partition at `map_epoch + 1`, or returns `map: None`
/// when no live Partition remains (#4501).
pub const PEER_REROUTE_ADOPTED_DOMAIN: &str = "partition.reroute_adopted_domain";

/// Peer extension method on the Lead Daemon used by a link forwarder after
/// consecutive `run_not_found` replies to re-resolve the live owner of a
/// domain (transferring seen fingerprints and ADR 0052 site-access decisions
/// from an ended Partition without reopening it, ADR 0054, Q22, #4478).
pub const PEER_RESOLVE_FORWARD_OWNER: &str = "partition.resolve_owner";

/// Peer extension method on the Lead Daemon recording a structured terminal
/// forwarding failure so `run.report` surfaces `Completeness::Incomplete` with
/// structured error details (ADR 0054, Q22, #4478).
pub const PEER_REPORT_INCOMPLETE_FORWARD: &str = "partition.report_incomplete_forward";

/// Peer extension method querying a Partition member's active link forwarder
/// for pending outbound count and any terminal incomplete error (#4478).
pub const PEER_FORWARD_STATUS: &str = "partition.forward_status";

/// Serializable representation of a Wall allowance [`RefetchStopped`] entry
/// moved with its domain key during Partition handoff or `runs adopt`
/// (ADRs 0052 and 0054).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferredRefetchStop {
    /// Registrable domain key.
    pub domain: String,
    /// Unix epoch milliseconds when refetch first stopped.
    pub first_stopped_ms: u64,
    /// Last Run ID where refetch stopped (rebound to the new owner Partition on
    /// install).
    pub last_run: RunId,
    /// Cause string recorded by the Wall allowance.
    pub cause: String,
    /// Project configuration file that supplied `wall.refetch_domains`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_file: Option<String>,
}

impl TransferredRefetchStop {
    /// Converts a [`RefetchStopped`] from the Run index into its wire form.
    #[must_use]
    pub fn from_index(stop: RefetchStopped) -> Self {
        let first_stopped_ms = u64::try_from(
            stop.first_stopped
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(0);
        Self {
            domain: stop.domain,
            first_stopped_ms,
            last_run: stop.last_run,
            cause: stop.cause,
            project_file: stop.project_file,
        }
    }

    /// Converts back into a [`RefetchStopped`] bound to `target_run_id` for the
    /// receiving Partition's Run index.
    #[must_use]
    pub fn into_index(self, target_run_id: RunId) -> RefetchStopped {
        RefetchStopped {
            domain: self.domain,
            first_stopped: UNIX_EPOCH + Duration::from_millis(self.first_stopped_ms),
            last_run: target_run_id,
            cause: self.cause,
            project_file: self.project_file,
        }
    }
}

/// One domain moving from `from` to `to` under `map_epoch`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DomainMove {
    /// Moving domain key.
    pub domain_key: String,
    /// Old owning Partition index.
    pub from_partition: u32,
    /// Old owning Group member name.
    pub from_member: String,
    /// Old owning Partition Run ID.
    pub from_run_id: RunId,
    /// New owning Partition index.
    pub to_partition: u32,
    /// New owning Group member name.
    pub to_member: String,
    /// New owning Partition Run ID.
    pub to_run_id: RunId,
    /// New owning Group member peer address.
    pub to_peer_address: String,
    /// Partition-map epoch that caused this move.
    pub map_epoch: u64,
}

/// Payload for `partition.publish_map`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublishMapRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Newly published [`PartitionMap`] at a strictly higher `map_epoch`.
    pub map: PartitionMap,
    /// Domains moving INTO this member's Partition (held fenced until handoff
    /// acknowledgement).
    #[serde(default)]
    pub hold_incoming_domains: Vec<String>,
    /// Source member (`domain_key -> from_member`) whose removal or handoff
    /// placed each `hold_incoming_domains` fence, so stale withdrawn-target
    /// reconciliation only lifts holds placed by that same withdrawn member
    /// (#4512).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hold_incoming_from: BTreeMap<String, String>,
    /// Target Partition Run ID on this member, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_run_id: Option<RunId>,
}

/// Payload for `partition.drain_domains`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DrainDomainsRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Old owning Partition Run ID on the receiving member.
    pub source_run_id: RunId,
    /// Old owning Partition index.
    pub source_partition: u32,
    /// Partition-map epoch under which these domains are moving.
    pub map_epoch: u64,
    /// Moving domains and their target Partition slots.
    pub moves: Vec<DomainMove>,
    /// `true` when Lead is reconciling an unconfirmed member-addition move
    /// whose destination member was withdrawn from the cluster map before
    /// handoff completed (#4512).
    #[serde(default)]
    pub reconcile_withdrawn_target: bool,
}

/// Response for `partition.drain_domains`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DrainDomainsResponse {
    /// Domains handed off and acknowledged by their new owners.
    pub handed_off: Vec<String>,
}

/// Payload for `partition.handoff_domain`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffDomainRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Old owning Partition index.
    pub from_partition: u32,
    /// Old owning Group member name.
    pub from_member: String,
    /// New owning Partition index.
    pub to_partition: u32,
    /// New owning Partition Run ID.
    pub to_run_id: RunId,
    /// New owning Group member name.
    pub to_member: String,
    /// Partition-map epoch of this handoff.
    pub map_epoch: u64,
    /// Sender's run epoch (fences stale senders).
    pub sender_run_epoch: u64,
    /// Exported pending URLs, seen fingerprints, and generic per-domain state.
    pub snapshot: DomainHandoffSnapshot,
    /// Wall allowance refetch stops carried with this domain key (ADR 0052).
    #[serde(default)]
    pub refetch_stops: Vec<TransferredRefetchStop>,
    /// Whether this handoff was completed offline by `runs adopt`.
    #[serde(default)]
    pub adopted: bool,
}

/// Acknowledgement for `partition.handoff_domain`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffDomainResponse {
    /// `true` once state (including any Wall allowance refetch stops) is
    /// durably installed on a live target Partition; `false` when the target
    /// Partition is no longer live (nothing was written; both live and ended
    /// sources retain pending `work_items`, `payloads`, `visited`,
    /// `partition_domain_state`, and `refetch_stops` for `runs adopt`).
    pub acked: bool,
    /// Map epoch confirmed by the new owner.
    pub map_epoch: u64,
    /// Number of pending work items installed.
    pub installed: usize,
    /// `true` when `runs adopt` reached a receiver that already activated this
    /// exact `(target_run_id, from_member, from_partition, domain_key, map_epoch)`
    /// source handoff during an earlier delivery (so nothing was re-fenced and
    /// `runs adopt` must not re-emit trace transitions).
    #[serde(default)]
    pub already_activated: bool,
    /// `true` when `runs adopt` reached a receiver that already emitted
    /// `ack_handoff` for this exact source handoff during `on_removal_drain`
    /// (`handoffState[d] = "acked"`) before `activate_domain` completed, so
    /// `runs adopt` skips `fence_domain`/`adopt_handoff` and calls
    /// `activate_domain` directly (`admit_domain` from `"acked"`, #4505).
    #[serde(default)]
    pub already_acked: bool,
}

/// Payload for `partition.activate_domain`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivateDomainRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Departing Group member whose handoff was acknowledged.
    #[serde(default)]
    pub from_member: String,
    /// Departing Partition index whose handoff was acknowledged.
    #[serde(default)]
    pub from_partition: u32,
    /// New owning Partition Run ID.
    pub target_run_id: RunId,
    /// New owning Group member name.
    pub member: String,
    /// Domain key whose handoff was acknowledged.
    pub domain_key: String,
    /// Partition-map epoch of the completed handoff.
    pub map_epoch: u64,
    /// `true` when Lead is reconciling a stuck `held_incoming` domain whose
    /// source member was withdrawn from the cluster map (#4512).
    #[serde(default)]
    pub reconcile_withdrawn_source: bool,
}

/// A domain handoff already fenced during `on_removal_drain` for a specific
/// `(domain_key, from_member, to_member, map_epoch)` transition so a later
/// `runs adopt` emits `adopt_handoff` directly without duplicating
/// `fence_domain` (ADRs 0054 and 0060).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FencedDomainMove {
    /// Domain key whose handoff was fenced.
    pub domain_key: String,
    /// Departing Group member that fenced the domain.
    pub from_member: String,
    /// Target owning Group member under `map_epoch`.
    pub to_member: String,
    /// Partition-map epoch under which `fence_domain` was emitted.
    pub map_epoch: u64,
}

/// Payload for `partition.remove_member_map`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoveMemberMapRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Removed Group member name.
    pub member: String,
    /// Pre-computed `member -> incoming domains` map to fence on new owners
    /// when Lead broadcasts `partition.publish_map` (ADR 0054).
    #[serde(default)]
    pub hold_by_member: BTreeMap<String, Vec<String>>,
    /// All moving domain keys known to the departing Partition so Lead can
    /// also compute fences from its authoritative map.
    #[serde(default)]
    pub moving_domains: Vec<String>,
    /// `true` when sent by `on_removal_drain` (skips `runs adopt` remote-slot
    /// warmup). Fencing confirmation is sent separately in `confirm_fenced`
    /// only after `fence_live_domains` completes (#4505).
    #[serde(default)]
    pub from_removal_drain: bool,
    /// Explicit domain moves confirmed fenced on the departing member AFTER
    /// `fence_live_domains` succeeded, recorded on Lead so `runs adopt` skips
    /// duplicate `fence_domain` only when fencing actually happened (#4505).
    #[serde(default)]
    pub confirm_fenced: Vec<FencedDomainMove>,
}

/// Response for `partition.remove_member_map`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoveMemberMapResponse {
    /// Current [`PartitionMap`] without the removed member.
    pub map: PartitionMap,
    /// Domain handoffs already fenced by `on_removal_drain` for this departed
    /// member so `runs adopt` skips re-emitting `fence_domain` for the same
    /// `(domain_key, from_member, to_member, map_epoch)` transition.
    #[serde(default)]
    pub already_fenced_domains: Vec<FencedDomainMove>,
}

/// Payload for `partition.list_domains`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListDomainsRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Target Partition Run ID to seal and enumerate.
    pub run_id: RunId,
}

/// Response for `partition.list_domains`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListDomainsResponse {
    /// Distinct domain keys currently held in memory or persisted on the
    /// Partition after sealing its open Run-state batch.
    pub domains: Vec<String>,
}

/// Payload for `partition.archive_partition`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchivePartitionRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Archived final outputs of the departing Partition.
    pub archived: crate::store::ArchivedPartition,
}

/// Payload for `partition.reroute_adopted_domain` (#4501).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RerouteAdoptedDomainRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Domain key whose primary rendezvous owner returned `acked: false`.
    pub domain_key: String,
    /// Partition indices already tried and known closed for this domain.
    #[serde(default)]
    pub excluded_partitions: Vec<u32>,
}

/// Response for `partition.reroute_adopted_domain` (#4501).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RerouteAdoptedDomainResponse {
    /// Updated [`PartitionMap`] at `map_epoch + 1` with `domain_overrides`
    /// pointing to a live Partition, or `None` when no live Partition remains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<PartitionMap>,
    /// Live target Partition chosen by the reroute, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<PartitionSlot>,
}

/// Payload for `partition.resolve_owner` (ADR 0054, Q22, #4478).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolveForwardOwnerRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Domain key whose forwarded links repeatedly received `run_not_found`.
    pub domain_key: String,
    /// Partition index that answered `run_not_found` (must never be reopened).
    pub ended_partition: u32,
    /// Sender's current `partition_map_epoch`.
    pub known_map_epoch: u64,
}

/// Machine-readable reason returned by `partition.resolve_owner` when no live
/// owner slot is immediately ready (ADR 0054, Q22, #4478).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveForwardOwnerReason {
    /// No live Partition remains in the crawl to accept forwarded links.
    NoLiveOwner,
    /// A candidate live Partition exists, but draining state from the ended
    /// Partition is transiently unavailable; retry under the delivery deadline.
    HandoffUnavailable,
}

impl ResolveForwardOwnerReason {
    /// Snake-case wire representation of this reason.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoLiveOwner => "no_live_owner",
            Self::HandoffUnavailable => "handoff_unavailable",
        }
    }
}

impl std::fmt::Display for ResolveForwardOwnerReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Response for `partition.resolve_owner` (ADR 0054, Q22, #4478).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResolveForwardOwnerResponse {
    /// Authoritative [`PartitionMap`] from Lead (may carry a higher epoch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<PartitionMap>,
    /// Resolved live owner Partition slot for `domain_key`, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<PartitionSlot>,
    /// Machine-readable reason when `owner` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<ResolveForwardOwnerReason>,
}

/// Payload for `partition.report_incomplete_forward` (ADR 0054, Q22, #4478).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReportIncompleteForwardRequest {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Structured terminal forwarding failure to persist on the crawl record.
    pub record: crate::store::ForwardingIncompleteRecord,
}

/// Payload for `partition.forward_status` (#4478).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardStatusRequest {
    /// Partition Run ID whose forwarder status is being queried.
    pub run_id: RunId,
}

/// Response for `partition.forward_status` (#4478).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardStatusResponse {
    /// Number of unacked forwarded links currently queued, in flight, or spilled.
    pub pending: u64,
    /// Terminal incomplete forwarding record, if the forwarder ended with
    /// undelivered links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<crate::store::ForwardingIncompleteRecord>,
}

/// Emits an `assign_initial` transition for `PartitionHandoff.tla`.
pub fn trace_assign_initial(domain: &str, member: &str) {
    tracing::trace!(
        target: TARGET,
        transition = "assign_initial",
        domain,
        member,
        map_epoch = 1_u64,
    );
}

/// Emits a `publish_map` transition for `PartitionHandoff.tla`.
pub fn trace_publish_map(map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "publish_map",
        map_epoch,
    );
}

/// Emits a `fence_domain` transition for `PartitionHandoff.tla`.
pub fn trace_fence_domain(domain: &str, from: &str, to: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "fence_domain",
        domain,
        from,
        to,
        map_epoch,
    );
}

/// Emits a `drain_inflight` transition for `PartitionHandoff.tla`.
pub fn trace_drain_inflight(domain: &str, member: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "drain_inflight",
        domain,
        member,
        map_epoch,
    );
}

/// Emits a `send_handoff` transition for `PartitionHandoff.tla`.
pub fn trace_send_handoff(domain: &str, from: &str, to: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "send_handoff",
        domain,
        from,
        to,
        map_epoch,
    );
}

/// Emits an `ack_handoff` transition for `PartitionHandoff.tla`.
pub fn trace_ack_handoff(domain: &str, from: &str, to: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "ack_handoff",
        domain,
        from,
        to,
        map_epoch,
    );
}

/// Emits an `adopt_handoff` transition for `PartitionHandoff.tla`.
pub fn trace_adopt_handoff(domain: &str, from: &str, to: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "adopt_handoff",
        domain,
        from,
        to,
        map_epoch,
    );
}

/// Emits an `admit_domain` transition for `PartitionHandoff.tla`.
pub fn trace_admit_domain(domain: &str, member: &str, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "admit_domain",
        domain,
        member,
        map_epoch,
    );
}

/// Emits a `start_fetch` transition for `PartitionHandoff.tla`.
pub fn trace_start_fetch(domain: &str, member: &str) {
    tracing::trace!(
        target: TARGET,
        transition = "start_fetch",
        domain,
        member,
    );
}

/// Emits a `finish_fetch` transition for `PartitionHandoff.tla`.
pub fn trace_finish_fetch(domain: &str, member: &str) {
    tracing::trace!(
        target: TARGET,
        transition = "finish_fetch",
        domain,
        member,
    );
}

/// Emits a `reroute_forward` transition for `PartitionHandoff.tla`.
pub fn trace_reroute_forward(domain: &str, from: &str, to: &str, old_epoch: u64, map_epoch: u64) {
    tracing::trace!(
        target: TARGET,
        transition = "reroute_forward",
        domain,
        from,
        to,
        old_epoch,
        map_epoch,
    );
}

/// Builds a new [`PartitionMap`] at `old_map.map_epoch + 1` adding `member`
/// as a new Partition slot, or returns `None` if `member` is already present.
#[must_use]
pub fn map_with_added_member(
    old_map: &PartitionMap,
    crawl_id: &RunId,
    member: String,
    peer_address: String,
) -> Option<(PartitionMap, PartitionSlot)> {
    if old_map.slots.iter().any(|slot| slot.member == member) {
        return None;
    }
    let next_partition = old_map
        .slots
        .iter()
        .map(|slot| slot.partition)
        .max()
        .map_or(0, |max| max + 1);
    let run_id = RunId::parse(&format!("{}-p{next_partition}", crawl_id.as_str()))
        .unwrap_or_else(|_| crawl_id.clone());
    let new_slot = PartitionSlot {
        partition: next_partition,
        member,
        run_id,
        peer_address,
    };
    let mut slots = old_map.slots.clone();
    slots.push(new_slot.clone());
    let mut next = PartitionMap::new(old_map.map_epoch.saturating_add(1), slots);
    next.domain_overrides = old_map.domain_overrides.clone();
    Some((next, new_slot))
}

/// Builds a new [`PartitionMap`] at `old_map.map_epoch + 1` removing `member`,
/// or returns `None` if `member` is not in `old_map` or is the only remaining
/// Partition.
#[must_use]
pub fn map_without_member(old_map: &PartitionMap, member: &str) -> Option<PartitionMap> {
    if !old_map.slots.iter().any(|slot| slot.member == member) {
        return None;
    }
    let remaining: Vec<PartitionSlot> = old_map
        .slots
        .iter()
        .filter(|slot| slot.member != member)
        .cloned()
        .collect();
    if remaining.is_empty() {
        return None;
    }
    let mut next = PartitionMap::new(old_map.map_epoch.saturating_add(1), remaining);
    next.domain_overrides = old_map
        .domain_overrides
        .iter()
        .filter(|(_, part)| next.slot(**part).is_some())
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    Some(next)
}

/// Computes the exact minimal set of [`DomainMove`]s between `old_map` and
/// `new_map` for `domains`: only domains whose rendezvous owner changed move
/// (ADR 0054).
#[must_use]
pub fn compute_moves(
    old_map: &PartitionMap,
    new_map: &PartitionMap,
    domains: &[String],
) -> Vec<DomainMove> {
    let mut moves = Vec::new();
    for domain_key in domains {
        let old_owner = old_map.owner_of(domain_key);
        let new_owner = new_map.owner_of(domain_key);
        if old_owner.member != new_owner.member {
            moves.push(DomainMove {
                domain_key: domain_key.clone(),
                from_partition: old_owner.partition,
                from_member: old_owner.member.clone(),
                from_run_id: old_owner.run_id.clone(),
                to_partition: new_owner.partition,
                to_member: new_owner.member.clone(),
                to_run_id: new_owner.run_id.clone(),
                to_peer_address: new_owner.peer_address.clone(),
                map_epoch: new_map.map_epoch,
            });
        }
    }
    moves
}

/// Attaches per-domain state for `area` under `domain_key` in a Partition's
/// run file (`partition_domain_state`), so it moves automatically on Partition
/// handoff and `runs adopt` (ADR 0054).
///
/// # Errors
///
/// SQLite errors while writing `partition_domain_state`.
pub fn attach_domain_state(
    connection: &Connection,
    domain_key: &str,
    area: &str,
    value: &Value,
) -> rusqlite::Result<()> {
    let encoded = serde_json::to_string(value).expect("invariant: Value encodes as JSON");
    connection
        .prepare_cached(
            "INSERT INTO partition_domain_state (domain_key, area, state_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (domain_key, area) DO UPDATE SET state_json = excluded.state_json",
        )?
        .execute((domain_key, area, encoded))?;
    Ok(())
}

/// Reads attached per-domain state for `area` under `domain_key` from a
/// Partition's run file.
///
/// # Errors
///
/// SQLite errors while querying `partition_domain_state`.
pub fn read_domain_state(
    connection: &Connection,
    domain_key: &str,
    area: &str,
) -> rusqlite::Result<Option<Value>> {
    use rusqlite::OptionalExtension as _;
    let raw: Option<String> = connection
        .prepare_cached(
            "SELECT state_json FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2",
        )?
        .query_row((domain_key, area), |row| row.get(0))
        .optional()?;
    Ok(raw.and_then(|s| serde_json::from_str(&s).ok()))
}

fn has_sqlite_table(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .query_row([table], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Reads all distinct domain keys present in a Partition's run file
/// (`work_items`, `partition_domain_state`, and transferred `visited` rows),
/// recovering WAL-without-`-shm` via [`ended_source::with_offline_read`] and
/// propagating SQLite open or query errors so callers fail closed (#4500).
///
/// # Errors
///
/// Returns any [`rusqlite::Error`] encountered while opening or querying
/// `run_file`.
pub(crate) fn try_distinct_domains_in_run_file(
    run_file: &Path,
    per_major: Option<&Path>,
) -> rusqlite::Result<Vec<String>> {
    ended_source::with_offline_read(
        run_file,
        per_major,
        |conn| {
            ended_source::in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                let mut domains = BTreeSet::new();
                let mut work_stmt = conn.prepare_cached(
                    "SELECT DISTINCT domain_key FROM work_items
                     WHERE domain_key IS NOT NULL AND domain_key <> ''",
                )?;
                for domain in work_stmt.query_map([], |row| row.get::<_, String>(0))? {
                    domains.insert(domain?);
                }
                let mut state_stmt = conn.prepare_cached(
                    "SELECT DISTINCT domain_key FROM partition_domain_state
                     WHERE substr(area, 1, 12) <> '__goodfetch_'",
                )?;
                for domain in state_stmt.query_map([], |row| row.get::<_, String>(0))? {
                    domains.insert(domain?);
                }
                domains.extend(distinct_handoff_visited_domains(conn)?);
                Ok(domains.into_iter().collect())
            })
        },
        ended_source::is_readonly_recovery,
    )
}

/// Reads all distinct domain keys present in a Partition's run file
/// (`work_items`, `partition_domain_state`, transferred `visited`), returning
/// an empty list if the file cannot be opened or queried.
pub fn distinct_domains_in_run_file(run_file: &Path) -> Vec<String> {
    try_distinct_domains_in_run_file(run_file, None).unwrap_or_default()
}

/// Exported offline Partition state read from a kept volume for `runs adopt`.
pub struct KeptPartitionExport {
    /// Partitioned crawl ID.
    pub crawl_id: RunId,
    /// Departed Partition index.
    pub partition_index: u32,
    /// Departed Partition Run ID.
    pub run_id: RunId,
    /// Departed Group member name (inferred from saved `PartitionMap`).
    pub departed_member: String,
    /// Per-domain snapshots ready to hand off to their new owners.
    pub snapshots: Vec<DomainHandoffSnapshot>,
    /// Wall allowance refetch stops grouped by domain key.
    pub refetch_stops: BTreeMap<String, Vec<TransferredRefetchStop>>,
    /// Whether this kept Partition's final outputs have already been archived
    /// on the Lead Daemon (`__goodfetch_archived` sentinel, #4501).
    pub already_archived: bool,
}

#[derive(Debug, thiserror::Error)]
enum AdoptReadError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{0}")]
    Call(CallError),
}

/// Inspects a kept Run `folder` on a removed Group member's volume and, if it
/// belongs to a Partition of a Partitioned crawl, extracts all remaining
/// pending work items, seen fingerprints (including completed visited-only and
/// `handoff:<domain_key>` domains), attached per-domain state, and Wall
/// allowance refetch stops (from the kept volume's `run-index.sqlite`) so
/// `runs adopt` can hand them to their current owners (ADRs 0052, 0054, 0055,
/// #4500).
///
/// # Errors
///
/// SQLite or JSON errors when reading a Partition's `run.sqlite`.
pub fn read_kept_partition_for_adopt(
    folder: &Path,
) -> Result<Option<KeptPartitionExport>, CallError> {
    let run_file = folder.join(RUN_FILE);
    let on_disk = run_file.is_file();
    match ended_source::with_offline_read(
        &run_file,
        None,
        |conn| {
            ended_source::in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                read_kept_partition_in_txn(conn, folder)
            })
        },
        |err| matches!(err, AdoptReadError::Sqlite(sql_err) if ended_source::is_readonly_recovery(sql_err)),
    ) {
        Ok(export) => Ok(export),
        Err(AdoptReadError::Sqlite(ref sql_err))
            if !on_disk && sql_err.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen) =>
        {
            Ok(None)
        }
        Err(AdoptReadError::Call(call)) => Err(call),
        Err(AdoptReadError::Sqlite(sql_err)) => Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "reading kept Partition run file `{}` failed: {sql_err}",
                run_file.display()
            ),
        )),
    }
}

fn read_kept_partition_in_txn(
    conn: &Connection,
    folder: &Path,
) -> Result<Option<KeptPartitionExport>, AdoptReadError> {
    if !has_sqlite_table(conn, "partitioned_crawl_membership")? {
        return Ok(None);
    }
    let Some((crawl_id, partition_index, saved_map)) = read_partition_membership(conn)? else {
        return Ok(None);
    };
    let slot = saved_map.slot(partition_index).cloned().ok_or_else(|| {
        AdoptReadError::Call(CallError::protocol(
            ProtocolFailure::InternalError,
            format!("Partition index {partition_index} not found in saved PartitionMap"),
        ))
    })?;

    let mut domains = BTreeSet::new();
    for domain in conn
        .prepare_cached(
            "SELECT DISTINCT domain_key FROM work_items
             WHERE domain_key IS NOT NULL AND domain_key <> ''",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
    {
        domains.insert(domain?);
    }
    for domain in conn
        .prepare_cached(
            "SELECT DISTINCT domain_key FROM partition_domain_state
             WHERE substr(area, 1, 12) <> '__goodfetch_'",
        )?
        .query_map([], |row| row.get::<_, String>(0))?
    {
        domains.insert(domain?);
    }
    domains.extend(distinct_handoff_visited_domains(conn)?);

    // Read Wall allowance refetch stops from sibling `run-index.sqlite` on the
    // kept volume (`<per_major>/runs/<run_id>` -> `<per_major>/run-index.sqlite`),
    // recovering WAL-without-`-shm` and propagating SQLite errors (#4502).
    let mut refetch_stops: BTreeMap<String, Vec<TransferredRefetchStop>> = BTreeMap::new();
    if let Some(index_path) = ended_source::sibling_run_index_path(folder)
        && index_path.is_file()
    {
        for stop in ended_source::read_refetch_stops_offline(&index_path, &slot.run_id)? {
            domains.insert(stop.domain.clone());
            refetch_stops
                .entry(stop.domain.clone())
                .or_default()
                .push(stop);
        }
    }

    let already_archived = conn
        .prepare_cached(
            "SELECT 1 FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2 LIMIT 1",
        )?
        .query_row(
            (PARTITION_SENTINEL_DOMAIN_KEY, ARCHIVED_DOMAIN_STATE_AREA),
            |_| Ok(()),
        )
        .optional()?
        .is_some();

    for adopted in conn
        .prepare_cached("SELECT domain_key FROM partition_domain_state WHERE area = ?1")?
        .query_map([ADOPTED_DOMAIN_STATE_AREA], |row| row.get::<_, String>(0))?
    {
        let adopted = adopted?;
        domains.remove(&adopted);
        refetch_stops.remove(&adopted);
    }

    let has_payloads = has_sqlite_table(conn, "payloads")?;
    let mut snapshots = Vec::with_capacity(domains.len());
    for domain_key in domains {
        snapshots.push(read_kept_domain_snapshot(conn, domain_key, has_payloads)?);
    }

    Ok(Some(KeptPartitionExport {
        crawl_id,
        partition_index,
        run_id: slot.run_id,
        departed_member: slot.member,
        snapshots,
        refetch_stops,
        already_archived,
    }))
}

fn read_kept_domain_snapshot(
    conn: &Connection,
    domain_key: String,
    has_payloads: bool,
) -> Result<DomainHandoffSnapshot, AdoptReadError> {
    let mut pending = Vec::new();
    let rows = conn
        .prepare_cached(
            "SELECT w.id, w.url, w.method, w.body, w.label, w.depth, w.priority, w.forefront,
                    (SELECT v.identity FROM visited AS v WHERE v.crawl_request = w.id LIMIT 1)
             FROM work_items AS w
             WHERE w.domain_key = ?1 AND w.status IN ('pending', 'leased')
             ORDER BY w.position",
        )?
        .query_map([domain_key.as_str()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
                row.get::<_, Option<String>>(8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, url, method_str, body_bytes, label, depth, priority, forefront, visited_identity) in
        rows
    {
        let payload = if has_payloads {
            goodfetch_frontier::payload::of_request(conn, &id)?
        } else {
            None
        };
        let method = HttpMethod::parse(&method_str).unwrap_or_else(|_| HttpMethod::get());
        let body = body_bytes.map(HttpBody::new);
        let key = visited_identity
            .as_deref()
            .and_then(goodfetch_frontier::declared_key_of)
            .map(str::to_owned);
        pending.push(DomainHandoffItem {
            url,
            label,
            payload,
            method,
            body,
            key,
            priority,
            forefront: forefront.is_some(),
            depth: u32::try_from(depth).unwrap_or(0),
            domain_key: domain_key.clone(),
        });
    }

    let seen = collect_domain_seen_fingerprints(conn, &domain_key)?;

    let mut domain_state = BTreeMap::new();
    let state_rows = conn
        .prepare_cached(
            "SELECT area, state_json FROM partition_domain_state
             WHERE domain_key = ?1 AND substr(area, 1, 12) <> '__goodfetch_'",
        )?
        .query_map([domain_key.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (area, json_str) in state_rows {
        let val = serde_json::from_str::<Value>(&json_str).map_err(|error| {
            AdoptReadError::Call(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "invalid `partition_domain_state.state_json` for domain `{domain_key}` area `{area}`: {error}"
                ),
            ))
        })?;
        domain_state.insert(area, val);
    }

    Ok(DomainHandoffSnapshot {
        domain_key,
        pending,
        seen_fingerprints: seen.into_iter().collect(),
        domain_state,
    })
}

/// [`RunAdoptHook`] registered by `goodfetch-partitioned-crawl`: completes any
/// Partition handoff that the removal drain grace period did not cover by
/// handing the remaining domains (with their pending URLs, seen fingerprints,
/// Wall allowance refetch stops, and attached per-domain state) to their owners
/// under the current [`PartitionMap`] rather than resuming the Partition as a
/// standalone Run (ADRs 0052, 0054 and 0055).
pub struct PartitionAdoptHook;

struct AdoptTarget<'a> {
    peer: &'a Arc<dyn AdoptPeerClient>,
    crawl_id: &'a RunId,
    partition_index: u32,
    departed: &'a str,
    already_fenced: &'a BTreeSet<FencedDomainMove>,
}

async fn activate_adopted_domain(
    target: &AdoptTarget<'_>,
    owner: &PartitionSlot,
    domain_key: String,
    map_epoch: u64,
    already_acked: bool,
) -> Result<(), CallError> {
    // Align with `PartitionHandoff.tla`:
    // - If `on_removal_drain` already received `ack_handoff` (`already_acked`),
    //   `handoffState[d]` is already `"acked"` — skip both `fence_domain` and
    //   `adopt_handoff` and go straight to `activate_domain` (`admit_domain`).
    // - Otherwise `AdoptHandoff` requires `handoffState[d] \in {"fenced", "drained", "sent"}`,
    //   so skip `fence_domain` only when `on_removal_drain` confirmed it fenced
    //   this exact `(domain, from, to, map_epoch)` move.
    if !already_acked {
        let fenced_move = FencedDomainMove {
            domain_key: domain_key.clone(),
            from_member: target.departed.to_owned(),
            to_member: owner.member.clone(),
            map_epoch,
        };
        if !target.already_fenced.contains(&fenced_move) {
            trace_fence_domain(&domain_key, target.departed, &owner.member, map_epoch);
        }
        trace_adopt_handoff(&domain_key, target.departed, &owner.member, map_epoch);
    }
    let activate = ActivateDomainRequest {
        crawl_id: target.crawl_id.clone(),
        from_member: target.departed.to_owned(),
        from_partition: target.partition_index,
        target_run_id: owner.run_id.clone(),
        member: owner.member.clone(),
        domain_key,
        map_epoch,
        reconcile_withdrawn_source: false,
    };
    let _ = target
        .peer
        .call_member_extension(
            owner.member.clone(),
            owner.peer_address.clone(),
            PEER_ACTIVATE_DOMAIN.to_owned(),
            serde_json::to_value(&activate).expect("invariant: ActivateDomainRequest encodes"),
        )
        .await?;
    Ok(())
}

async fn adopt_one_domain_snapshot(
    target: &AdoptTarget<'_>,
    current_map: &mut PartitionMap,
    snapshot: DomainHandoffSnapshot,
    stops: Vec<TransferredRefetchStop>,
) -> Result<Option<AdoptedRun>, CallError> {
    let domain_key = snapshot.domain_key.clone();
    let has_pending = !snapshot.pending.is_empty();
    let mut excluded_partitions = Vec::new();
    let max_attempts = current_map.slots.len().saturating_add(1).max(2);
    for _ in 0..max_attempts {
        let owner = current_map.owner_of(&domain_key).clone();
        let req = HandoffDomainRequest {
            crawl_id: target.crawl_id.clone(),
            from_partition: target.partition_index,
            from_member: target.departed.to_owned(),
            to_partition: owner.partition,
            to_run_id: owner.run_id.clone(),
            to_member: owner.member.clone(),
            map_epoch: current_map.map_epoch,
            sender_run_epoch: 1,
            snapshot: snapshot.clone(),
            refetch_stops: stops.clone(),
            adopted: true,
        };
        let raw = target
            .peer
            .call_member_extension(
                owner.member.clone(),
                owner.peer_address.clone(),
                PEER_HANDOFF_DOMAIN.to_owned(),
                serde_json::to_value(&req).expect("invariant: HandoffDomainRequest encodes"),
            )
            .await?;
        let ack: HandoffDomainResponse = serde_json::from_value(raw).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding handoff ack during `runs adopt` failed: {error}"),
            )
        })?;
        if ack.acked {
            if !ack.already_activated {
                activate_adopted_domain(
                    target,
                    &owner,
                    domain_key,
                    current_map.map_epoch,
                    ack.already_acked,
                )
                .await?;
            }
            return Ok(Some(AdoptedRun {
                run_id: owner.run_id,
                owner: owner.member,
                run_epoch: current_map.map_epoch,
            }));
        }
        if !has_pending {
            return Ok(None);
        }
        if !excluded_partitions.contains(&owner.partition) {
            excluded_partitions.push(owner.partition);
        }
        let reroute_raw = target
            .peer
            .call_lead_extension(
                PEER_REROUTE_ADOPTED_DOMAIN.to_owned(),
                serde_json::to_value(RerouteAdoptedDomainRequest {
                    crawl_id: target.crawl_id.clone(),
                    domain_key: domain_key.clone(),
                    excluded_partitions: excluded_partitions.clone(),
                })
                .expect("invariant: RerouteAdoptedDomainRequest encodes"),
            )
            .await?;
        let reroute: RerouteAdoptedDomainResponse =
            serde_json::from_value(reroute_raw).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("decoding `partition.reroute_adopted_domain` failed: {error}"),
                )
            })?;
        let Some(next_map) = reroute.map else {
            return Ok(None);
        };
        if reroute.target.is_none() {
            return Ok(None);
        }
        *current_map = next_map;
    }
    Ok(None)
}

async fn archive_adopted_partition(
    peer: &Arc<dyn AdoptPeerClient>,
    folder: &Path,
    crawl_id: &RunId,
    partition_index: u32,
    departed: &str,
    run_id: &RunId,
) -> Result<(), CallError> {
    let archived =
        ended_source::read_kept_partition_archive(folder, partition_index, departed, run_id)
            .map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "reading kept Partition archive from `{}` failed: {error}",
                        folder.display()
                    ),
                )
            })?;
    let _ = peer
        .call_lead_extension(
            PEER_ARCHIVE_PARTITION.to_owned(),
            serde_json::to_value(ArchivePartitionRequest {
                crawl_id: crawl_id.clone(),
                archived,
            })
            .expect("invariant: ArchivePartitionRequest encodes"),
        )
        .await?;
    ended_source::mark_kept_partition_archived(folder);
    Ok(())
}

async fn adopt_empty_kept_partition(
    peer: &Arc<dyn AdoptPeerClient>,
    folder: &Path,
    export: &KeptPartitionExport,
    departed: &str,
) -> Result<AdoptHookOutcome, CallError> {
    if export.already_archived {
        return Ok(AdoptHookOutcome::Handled {
            adopted: Vec::new(),
            skipped: vec![export.run_id.as_str().to_owned()],
        });
    }
    let _ = peer
        .call_lead_extension(
            PEER_REMOVE_MEMBER_MAP.to_owned(),
            serde_json::to_value(RemoveMemberMapRequest {
                crawl_id: export.crawl_id.clone(),
                member: departed.to_owned(),
                hold_by_member: BTreeMap::new(),
                moving_domains: Vec::new(),
                from_removal_drain: false,
                confirm_fenced: Vec::new(),
            })
            .expect("invariant: RemoveMemberMapRequest encodes"),
        )
        .await?;
    archive_adopted_partition(
        peer,
        folder,
        &export.crawl_id,
        export.partition_index,
        departed,
        &export.run_id,
    )
    .await?;
    Ok(AdoptHookOutcome::Handled {
        adopted: Vec::new(),
        skipped: Vec::new(),
    })
}

impl RunAdoptHook for PartitionAdoptHook {
    fn try_adopt_folder(
        &self,
        folder: PathBuf,
        from_member: Option<String>,
        peer: Arc<dyn AdoptPeerClient>,
    ) -> Pin<Box<dyn Future<Output = Result<AdoptHookOutcome, CallError>> + Send>> {
        Box::pin(async move {
            let Some(mut export) = read_kept_partition_for_adopt(&folder)? else {
                return Ok(AdoptHookOutcome::NotMine);
            };
            let departed = from_member.unwrap_or_else(|| export.departed_member.clone());
            if export.snapshots.is_empty() && export.refetch_stops.is_empty() {
                return adopt_empty_kept_partition(&peer, &folder, &export, &departed).await;
            }
            let moving_domains: Vec<String> = export
                .snapshots
                .iter()
                .map(|s| s.domain_key.clone())
                .collect();
            let map_resp_raw = peer
                .call_lead_extension(
                    PEER_REMOVE_MEMBER_MAP.to_owned(),
                    serde_json::to_value(RemoveMemberMapRequest {
                        crawl_id: export.crawl_id.clone(),
                        member: departed.clone(),
                        hold_by_member: BTreeMap::new(),
                        moving_domains,
                        from_removal_drain: false,
                        confirm_fenced: Vec::new(),
                    })
                    .expect("invariant: RemoveMemberMapRequest encodes"),
                )
                .await?;
            let map_resp: RemoveMemberMapResponse =
                serde_json::from_value(map_resp_raw).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("decoding `partition.remove_member_map` failed: {error}"),
                    )
                })?;

            let total_snapshots = export.snapshots.len();
            let mut current_map = map_resp.map;
            let already_fenced: BTreeSet<FencedDomainMove> =
                map_resp.already_fenced_domains.into_iter().collect();
            let adopt_target = AdoptTarget {
                peer: &peer,
                crawl_id: &export.crawl_id,
                partition_index: export.partition_index,
                departed: &departed,
                already_fenced: &already_fenced,
            };
            let mut adopted = Vec::new();
            let mut handed_to_members = BTreeSet::new();
            let mut acked_domains = Vec::new();
            for snapshot in export.snapshots {
                let domain_key = snapshot.domain_key.clone();
                let stops = export.refetch_stops.remove(&domain_key).unwrap_or_default();
                match adopt_one_domain_snapshot(&adopt_target, &mut current_map, snapshot, stops)
                    .await
                {
                    Ok(Some(run)) => {
                        acked_domains.push(domain_key);
                        if handed_to_members.insert(run.run_id.clone()) {
                            adopted.push(run);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        ended_source::mark_kept_partition_adopted(
                            &folder,
                            &export.run_id,
                            &acked_domains,
                        );
                        return Err(error);
                    }
                }
            }
            ended_source::mark_kept_partition_adopted(&folder, &export.run_id, &acked_domains);
            let skipped = if acked_domains.len() < total_snapshots {
                vec![export.run_id.as_str().to_owned()]
            } else {
                if !export.already_archived {
                    archive_adopted_partition(
                        &peer,
                        &folder,
                        &export.crawl_id,
                        export.partition_index,
                        &departed,
                        &export.run_id,
                    )
                    .await?;
                }
                Vec::new()
            };
            Ok(AdoptHookOutcome::Handled { adopted, skipped })
        })
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_protocol::run::RunId;
    use serde_json::json;

    use super::{
        attach_domain_state, compute_moves, map_with_added_member, map_without_member,
        read_domain_state,
    };
    use crate::rendezvous::{PartitionMap, PartitionSlot};
    use crate::store::RUN_STATE_TABLES;

    fn sample_map() -> PartitionMap {
        PartitionMap::new(
            1,
            vec![
                PartitionSlot {
                    partition: 0,
                    member: "lead".to_owned(),
                    run_id: RunId::parse("crawl-1-p0").unwrap(),
                    peer_address: "127.0.0.1:7000".to_owned(),
                },
                PartitionSlot {
                    partition: 1,
                    member: "worker-a".to_owned(),
                    run_id: RunId::parse("crawl-1-p1").unwrap(),
                    peer_address: "127.0.0.1:7001".to_owned(),
                },
            ],
        )
    }

    /// Adding a Group member publishes a map at epoch+1 and moves ONLY domains
    /// won by the new member; removing a Group member publishes a map at
    /// epoch+1 and moves ONLY domains held by the removed member.
    /// Covers: story:3-118
    #[test]
    fn membership_change_bumps_epoch_and_moves_only_affected_domains() {
        let crawl_id = RunId::parse("crawl-1").unwrap();
        let map1 = sample_map();
        let domains: Vec<String> = (0..40).map(|i| format!("site-{i}.test")).collect();

        // Add worker-b -> epoch 2.
        let (map2, added_slot) = map_with_added_member(
            &map1,
            &crawl_id,
            "worker-b".to_owned(),
            "127.0.0.1:7002".to_owned(),
        )
        .expect("worker-b added");
        assert_eq!(map2.map_epoch, 2);
        assert_eq!(added_slot.partition, 2);

        let add_moves = compute_moves(&map1, &map2, &domains);
        assert!(!add_moves.is_empty(), "new member should win some domains");
        assert!(
            add_moves.len() < domains.len(),
            "existing members should keep their unaffected domains"
        );
        for mv in &add_moves {
            assert_eq!(mv.to_member, "worker-b");
            assert_eq!(mv.map_epoch, 2);
        }

        // Remove worker-a -> epoch 3.
        let map3 = map_without_member(&map2, "worker-a").expect("worker-a removed");
        assert_eq!(map3.map_epoch, 3);
        let remove_moves = compute_moves(&map2, &map3, &domains);
        assert_ne!(remove_moves.len(), 0);
        for mv in &remove_moves {
            assert_eq!(mv.from_member, "worker-a");
            assert_ne!(mv.to_member, "worker-a");
            assert_eq!(mv.map_epoch, 3);
        }
    }

    /// Per-domain state attached to a domain key persists and round-trips in
    /// `partition_domain_state`.
    /// Covers: story:3-118
    #[test]
    fn per_domain_state_attaches_and_reads_round_trip() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for stmt in RUN_STATE_TABLES.statements {
            conn.execute_batch(stmt).unwrap();
        }
        attach_domain_state(
            &conn,
            "walled.test",
            "wall_allowance",
            &json!({ "refetch_stopped": true, "cause": "challenge" }),
        )
        .unwrap();
        let read = read_domain_state(&conn, "walled.test", "wall_allowance")
            .unwrap()
            .expect("attached state present");
        assert_eq!(read["cause"], "challenge");
    }
}
