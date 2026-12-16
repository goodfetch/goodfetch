//! Partitioned crawl coordinator, operation guards, and mTLS peer-link
//! extension handlers (ADRs 0054, 0056, 0087, 0095 and 0140).
//!
//! Size: one concern, the Partitioned crawl coordinator contribution, its
//! shared state registry, link forwarder, and run/dataset fan-out handlers
//! (`crawl.start`, `run.*`, `dataset.*`, `partition.register`,
//! `partition.prepare_member`, `partition.forward_links`,
//! `partition.read_records`); handoff RPC handlers, membership rebalancing,
//! removal drain, and archival live in `coordinator::handoff`.

mod forwarder;
mod handoff;
#[cfg(test)]
mod handoff_tests;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_crawl::CrawlRuntime;
use goodfetch_crawl::partition::{DomainHandoffSnapshot, PartitionRouter, PartitionStartOptions};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::run::{open_run_settings, run_id};
use goodfetch_engine::tasks::{BlockingThreads, TaskStarter};
use goodfetch_engine::user_store::UserStore;
use goodfetch_engine::{
    Answered, CallContext, CallError, Contribution, GroupMembershipContext, GroupPeer, Guard,
    PeerExtensionAnswer, PeerExtensionHandler, RunIndex, give_scoped_limits,
};
use goodfetch_frontier::{DomainKeys, host_of};
use goodfetch_protocol::catalog::{ErrorGroup, Operation, Product};
use goodfetch_protocol::checkpoint::{
    RUN_CHECKPOINT, RUN_PAUSE, RunCheckpointParams, RunResumeParams,
};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_START, CrawlStartParams, CrawlStarted, Partitions, Seed, StartedPartition,
};
use goodfetch_protocol::foxhound::dataset::{
    DatasetRecord, RECORD, RUN_RECORDS, RecordRead, RecordsRead, RunRecordsParams,
};
use goodfetch_protocol::foxhound::dataset_view::{
    DATASET_LIST, DATASET_PAGE, DATASET_PAGE_DEFAULT, DatasetList, DatasetListParams, DatasetPage,
    DatasetPageParams,
};
use goodfetch_protocol::foxhound::usage::PARTITIONED_CRAWL;
use goodfetch_protocol::group::{LeadEpoch, PlacementRequest};
use goodfetch_protocol::home::{RUN_FILE, RUNS};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::proxy::{PROXY_PROVIDER, PROXY_SERVER};
use goodfetch_protocol::run::{
    AxisReason, Checkpoint, Completeness, EndingError, Lifecycle, LimitScope, RUN_ABORT, RUN_BUSY,
    RUN_IN_USE, RUN_NOT_FOUND, RUN_PROGRESS_READ, RUN_REPORT, RUN_STOP, RUN_USAGE, RunAbortParams,
    RunDetails, RunId, RunParams, RunProgress, RunProgressParams, RunReport, RunStarted,
    RunStopParams, RunUsage, StartedAs,
};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{SESSION_SOURCE, TIMEOUT_RUN};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use self::forwarder::{
    DEFAULT_FORWARD_DELIVERY_DEADLINE, DomainBudget, ForwardDurabilityPolicy, ForwarderHandle,
    ForwarderTarget, prepare_forwarder,
};
use self::handoff::{
    ActivateDomainHandler, ArchivePartitionHandler, DrainDomainsHandler, ForwardStatusHandler,
    HandoffDomainHandler, HandoffInstall, ListDomainsHandler, PartitionMembershipHook,
    PublishMapHandler, RemoveMemberMapHandler, ReportIncompleteForwardHandler,
    RerouteAdoptedDomainHandler, ResolveForwardOwnerHandler, SourceCleanup,
};
use crate::aggregation::{aggregate_lifecycle, aggregate_reports, running_placeholder, sum_usage};
use crate::forwarding::{
    ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, PEER_FORWARD_LINKS, classify_incoming,
};
use crate::handoff::{
    FencedDomainMove, ForwardStatusRequest, ForwardStatusResponse, PEER_ACTIVATE_DOMAIN,
    PEER_ARCHIVE_PARTITION, PEER_DRAIN_DOMAINS, PEER_FORWARD_STATUS, PEER_HANDOFF_DOMAIN,
    PEER_LIST_DOMAINS, PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP, PEER_REPORT_INCOMPLETE_FORWARD,
    PEER_REROUTE_ADOPTED_DOMAIN, PEER_RESOLVE_FORWARD_OWNER, PartitionAdoptHook,
    lookup_run_folder_in_index, read_partition_dataset_records_offline, trace_assign_initial,
    trace_reroute_forward, try_distinct_domains_in_run_file,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    self, ActivatedHandoffKey, FailedStartGuard, ForwardingIncompleteRecord, ForwardingSettlement,
    MAX_START_ATTEMPTS, PartitionedCrawlRecord, PendingRebalance, RUN_STATE_TABLES,
    RegistrationAttempts, STORE, SUPERSEDED_START_TOKEN, StartAttempt, read_partition_limit_scopes,
    write_partition_membership,
};
use crate::sync::{AsyncMutex, AtomicU64, Mutex, Ordering, RwLock};
use crate::validation::{
    PartitionedStartCheck, ValidatedPartitions, check_session_source_for_partitions,
    validate_and_select,
};

/// Peer extension method that persists & caches a [`PartitionedCrawlRecord`].
const PEER_REGISTER: &str = "partition.register";
/// Sent only to peers which acknowledged a startup barrier on preparation.
const PEER_RELEASE_MEMBER: &str = "partition.release_member";
/// Peer extension method that reclaims a failed-start [`PartitionedCrawlRecord`]
/// from memory and `partitioned-crawls.sqlite` (ADR 0055, #4426). Older minor
/// peers that do not register this handler return `MethodNotFound`, which
/// callers treat as a clean no-op downgrade.
const PEER_UNREGISTER: &str = "partition.unregister";
/// Peer extension method that prepares a target Group member to start a
/// Partition Run with its own `PartitionMap` and initial seeds.
const PEER_PREPARE_MEMBER: &str = "partition.prepare_member";
/// Peer extension method that removes a pending [`PreparedPartition`] on a
/// target Group member when Phase 1, Phase 2, or scale-up fails (ADR 0055,
/// #4426). Older minor peers that do not register this handler return
/// `MethodNotFound`, which callers treat as a clean no-op downgrade.
const PEER_UNPREPARE_MEMBER: &str = "partition.unprepare_member";
/// Capability field returned by `partition.prepare_member` advertising support
/// for the Phase 2 `crawl.start` partition-start marker (ADR 0055, #4426).
const PREPARED_MARKER_CAPABILITY: &str = "prepared_marker";
/// Internal marker injected into `CrawlStartParams::settings` by Phase 2
/// `launch_partitions` and scale-up `prepare_and_start_added_partition` (when
/// the worker advertised [`PREPARED_MARKER_CAPABILITY`]) and stripped by
/// `build_crawl_start_guard` before settings resolution so a missing/expired
/// `PreparedPartition` fails closed instead of launching an unpartitioned
/// crawl (#4426).
const PARTITION_MEMBER_START_MARKER: &str = "__goodfetch_partition_member_start";
/// Monotonic TTL for pending [`PreparedPartition`] entries before lazy sweep
/// reclaims abandoned preparations. Strictly exceeds the 10 s default peer
/// opening RPC timeout so valid in-flight Phase 1 -> Phase 2 handoffs never
/// expire prematurely (#4426).
const PREPARED_TTL: Duration = Duration::from_secs(60);
/// Monotonic TTL for pending Partition-start fail-closed markers recorded on
/// fresh registration so delayed Phase 2 `crawl.start` calls from older minor
/// coordinators (without [`PARTITION_MEMBER_START_MARKER`], ADR 0055) still
/// fail closed past [`PREPARED_TTL`] without blocking unrelated historical or
/// remote `run_id` collisions forever (#4426).
const PENDING_PARTITION_START_TTL: Duration = PREPARED_TTL.saturating_mul(2);
/// Hard cap on concurrent in-flight [`PreparedPartition`] entries per Daemon
/// (`STYLE.md` collection bound). Full tables fail closed with retryable
/// `run_busy` rather than silently evicting in-flight preparations (#4426).
const MAX_PREPARED_ENTRIES: usize = 64;
/// Hard cap on in-memory `CrawlRegistry::known` records per Daemon
/// (`STYLE.md` collection bound). Oldest inactive crawls are evicted from the
/// in-memory cache while persisted rows remain in `partitioned-crawls.sqlite`
/// (#4426).
const MAX_KNOWN_CRAWLS: usize = 1024;
/// Hard cap on per-Partition-Run in-memory caches (`run_folders`,
/// `domain_keys`, `durability_policies`, `active_forwarders`,
/// `pending_partition_starts`) (`STYLE.md` collection bound, #4426).
const MAX_PARTITION_RUN_ENTRIES: usize = 4096;
/// Hard cap on cached domain-key entries per Partitioned crawl
/// (`known_domains`, `fenced_removals`, `pending_added_handoffs`) (`STYLE.md`
/// collection bound, #4426).
const MAX_KNOWN_DOMAINS_PER_CRAWL: usize = 65_536;
/// Hard cap on handoff deduplication/tracking collections (`acked_domains`,
/// `activated_domains`, `outbound_handoffs`, `pending_ended_owner_handoffs`)
/// (`STYLE.md` collection bound, #4426).
const MAX_HANDOFF_HISTORY_ENTRIES: usize = 16_384;
/// Peer extension method that reads committed Dataset Records from a local
/// Partition's run file so `run.records` returns the union across Partitions.
const PEER_READ_RECORDS: &str = "partition.read_records";

/// Error marker returned by peer-extension handlers (`partition.read_records`,
/// `partition.handoff_domain`, `partition.drain_domains`,
/// `partition.list_domains`) when a freshly restarted Worker Daemon has not yet
/// populated its `HostHandles`, signaling callers to hydrate the member via a
/// unary `run.progress` RPC and retry rather than silently dropping records or
/// domains (#4504).
const HOST_HANDLES_UNINITIALIZED: &str = "host handles not initialized";

fn is_host_handles_uninitialized(error: &CallError) -> bool {
    error.to_string().contains(HOST_HANDLES_UNINITIALIZED)
}

async fn warm_member_host_handles(
    peer: &Arc<dyn GroupPeer>,
    member: &str,
    peer_address: &str,
    run_id: &RunId,
) {
    let _ = peer
        .call_member_rpc(
            member.to_owned(),
            peer_address.to_owned(),
            RUN_PROGRESS_READ.name.to_owned(),
            json!({ "run_id": run_id }),
        )
        .await;
}

/// Operations intercepted when their `run_id` names a Partitioned crawl.
const PARTITIONED_RUN_OPS: &[&str] = &[
    RUN_REPORT.name,
    RUN_USAGE.name,
    RUN_PROGRESS_READ.name,
    RUN_STOP.name,
    RUN_PAUSE.name,
    RUN_ABORT.name,
    RUN_CHECKPOINT.name,
    "run.resume",
    RUN_RECORDS.name,
    DATASET_PAGE.name,
    DATASET_LIST.name,
];

/// Pending Partition preparation delivered to a member right before its
/// `crawl.start` RPC arrives.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PreparedPartition {
    crawl_id: RunId,
    partition: u32,
    run_id: RunId,
    map: PartitionMap,
    initial_seeds: Vec<Seed>,
    #[serde(default)]
    initial_held_domains: Vec<String>,
}

/// One slot owns the Run from preparation through the Engine's open. A
/// confirmed release keeps only a short-lived receipt for a lost reply.
struct MemberStart {
    crawl_id: RunId,
    admission: Option<StartTicket>,
    phase: StartPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpeningState {
    /// Pre-launch (before `attach_forwarder`) for all starts, and post-attach
    /// for ticketed starts (where `StartAdmission` holds the driver until
    /// `release_start`). `unprepare_member` cancels with 0 requests spent.
    Cancellable { cancelled: bool },
    /// Post-attach for unticketed (`admission: None`) starts: no
    /// `StartAdmission` barrier exists, so `start_partition` launches unheld.
    /// `unprepare_member(None)` returns `removed: false` and `admitted()`
    /// returns `true`.
    UnheldLaunched,
}

enum StartPhase {
    Prepared(PreparedPartition, tokio::time::Instant),
    Opening(OpeningState),
    Waiting(tokio::time::Instant),
    Released(tokio::time::Instant),
}

struct OpeningPartition {
    registry: Arc<RwLock<CrawlRegistry>>,
    active_forwarders: Arc<Mutex<BTreeMap<RunId, Arc<ForwarderHandle>>>>,
    run_id: RunId,
    ticket: Option<StartTicket>,
    attached: Option<Arc<ForwarderHandle>>,
    inserted_held_domains: Vec<(String, u64)>,
    settled: bool,
}

impl OpeningPartition {
    fn record_attached(&mut self, handle: &Arc<ForwarderHandle>) {
        self.attached = Some(Arc::clone(handle));
    }

    fn record_inserted_held_domains(&mut self, inserted: Vec<(String, u64)>) {
        self.inserted_held_domains = inserted;
    }

    fn inserted_held_domains(&self) -> &[(String, u64)] {
        &self.inserted_held_domains
    }

    fn finish_ended(mut self) {
        self.settled = true;
        let mut registry = self.registry.write();
        if registry.prepared.get(&self.run_id).is_some_and(|entry| {
            entry.admission == self.ticket && matches!(entry.phase, StartPhase::Opening(_))
        }) {
            registry.prepared.remove(&self.run_id);
        }
    }

    fn admitted(mut self, now: tokio::time::Instant) -> bool {
        self.settled = true;
        let forwarders = self.active_forwarders.lock();
        let mut registry = self.registry.write();
        let matches_open = registry
            .prepared
            .get(&self.run_id)
            .is_some_and(|entry| entry.admission == self.ticket);
        let admitted = if matches_open {
            match registry.prepared.get_mut(&self.run_id) {
                Some(entry)
                    if matches!(
                        entry.phase,
                        StartPhase::Opening(OpeningState::Cancellable { cancelled: false })
                    ) =>
                {
                    if entry.admission.is_some() {
                        entry.phase = StartPhase::Waiting(now + PREPARED_TTL);
                    } else {
                        registry.prepared.remove(&self.run_id);
                    }
                    true
                }
                Some(entry)
                    if matches!(
                        entry.phase,
                        StartPhase::Opening(OpeningState::UnheldLaunched)
                    ) =>
                {
                    registry.prepared.remove(&self.run_id);
                    true
                }
                Some(entry)
                    if matches!(
                        entry.phase,
                        StartPhase::Opening(OpeningState::Cancellable { cancelled: true })
                    ) =>
                {
                    if let Some(ticket) = self.ticket.as_ref()
                        && let Some(handle) = forwarders.get(&self.run_id)
                    {
                        let _ = handle.cancel_start(ticket);
                    }
                    registry.prepared.remove(&self.run_id);
                    false
                }
                _ => false,
            }
        } else {
            false
        };
        if !admitted && !self.inserted_held_domains.is_empty() {
            registry
                .remove_unmodified_held_incoming_fences(&self.run_id, &self.inserted_held_domains);
        }
        admitted
    }
}

impl Drop for OpeningPartition {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let Some(mut forwarders) = self.active_forwarders.lock_on_drop() else {
            return;
        };
        let Some(mut registry) = self.registry.write_if_live() else {
            return;
        };
        let is_unheld_launched = registry
            .prepared
            .get(&self.run_id)
            .filter(|entry| {
                entry.admission == self.ticket && matches!(entry.phase, StartPhase::Opening(_))
            })
            .map(|entry| {
                matches!(
                    entry.phase,
                    StartPhase::Opening(OpeningState::UnheldLaunched)
                )
            });
        if is_unheld_launched.is_some() {
            registry.prepared.remove(&self.run_id);
        }
        if is_unheld_launched != Some(true) {
            let owns_current = forwarders.get(&self.run_id).is_some_and(|current| {
                self.attached
                    .as_ref()
                    .is_some_and(|attached| Arc::ptr_eq(current, attached))
                    || self
                        .ticket
                        .as_ref()
                        .is_some_and(|ticket| current.has_start_ticket_on_drop(ticket))
            });
            if owns_current {
                if let Some(current) = forwarders.remove(&self.run_id) {
                    current.cancel_on_drop();
                }
            } else if let Some(attached) = &self.attached {
                attached.cancel_on_drop();
            }
            if !self.inserted_held_domains.is_empty() {
                registry.remove_unmodified_held_incoming_fences(
                    &self.run_id,
                    &self.inserted_held_domains,
                );
            }
        }
    }
}

/// RAII fence held on the `UserStore` writer across SQLite `DELETE` + `COMMIT`
/// until the post-commit callback clears in-memory state, blocking concurrent
/// `insert_prepared`, `take_prepared`, and `run.resume` for `crawl_id`.
struct UnregisterLease {
    registry: Arc<RwLock<CrawlRegistry>>,
    crawl_id: RunId,
    armed: bool,
}

impl UnregisterLease {
    fn clear_locked(&mut self, registry: &mut CrawlRegistry) {
        if self.armed && registry.unregistering.as_ref() == Some(&self.crawl_id) {
            registry.unregistering = None;
        }
        self.armed = false;
    }
}

impl Drop for UnregisterLease {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(mut registry) = self.registry.write_if_live()
            && registry.unregistering.as_ref() == Some(&self.crawl_id)
        {
            registry.unregistering = None;
        }
        self.armed = false;
    }
}

struct OpeningStartScope {
    run_id: RunId,
    ticket: Option<StartTicket>,
    domain_keys: Arc<DomainKeys>,
    durability: ForwardDurabilityPolicy,
    run_folder: Option<PathBuf>,
}

tokio::task_local! {
    static OPENING_START_SCOPE: OpeningStartScope;
}

/// A delayed start or release must never consume a later preparation of the
/// same Run. The sending coordinator and Lead epoch must also match.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StartTicket {
    sender: String,
    epoch: LeadEpoch,
    token: String,
}

#[derive(Deserialize, Serialize)]
struct PrepareMemberRequest {
    #[serde(flatten)]
    prepared: PreparedPartition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct ReleaseMemberRequest {
    run_id: RunId,
    admission: String,
}

enum ForwarderFor {
    /// Initial attachment from `start_prepared_partition` before `start_partition`.
    Start {
        ticket: Option<StartTicket>,
        max_replaceable_seq: u64,
    },
    /// Driver resume invoked synchronously inside `start_prepared_partition`'s
    /// own `resume_from_start`, proven by `OPENING_START_SCOPE` + `CRAWL_START`.
    StartResume(Option<StartTicket>),
    /// Standalone `run.resume`, `run.retry_failed`, auto-resume, or raw
    /// `crawl.start`: never inherits `StartPhase::Opening`'s `StartTicket`.
    StandaloneResume,
}

/// Short-lived fail-closed marker for a freshly registered Partition Run ID
/// awaiting Phase 2 `crawl.start` (#4426).
#[derive(Clone, Debug)]
struct PendingPartitionStart {
    crawl_id: RunId,
    member: String,
    expires_at: tokio::time::Instant,
}

/// Request payload for `partition.unprepare_member` (#4426).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UnprepareMemberRequest {
    run_id: RunId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<String>,
}

/// Request payload for `partition.unregister` (#4426).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct UnregisterCrawlRequest {
    crawl_id: RunId,
    /// When set, deletion only applies if the stored record matches this
    /// `created_at` timestamp at `map_epoch == 1`, preventing failed-start
    /// cleanup from touching a pre-existing or already-rebalanced crawl.
    #[serde(default)]
    expected_created_at: Option<i64>,
    /// Optional per-attempt start token distinguishing start attempts created
    /// within the same wall-clock millisecond (ADR 0055, #4426).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_start_token: Option<String>,
}

/// Request payload for `partition.read_records`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReadRecordsRequest {
    run_id: RunId,
    dataset: String,
    after: u64,
    #[serde(default)]
    through: Option<u64>,
    #[serde(default)]
    wall: Option<bool>,
}

/// Response payload for `partition.read_records`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReadRecordsResponse {
    records: Vec<DatasetRecord>,
}

/// Lazily populated handles to the host engine, grouped under one lock so
/// first-call initialization updates them together without holding strong
/// `EngineContext` or `Runs` references.
#[derive(Default)]
struct HostHandles {
    /// Tracked blocking threads handle from the engine's task owner (no strong
    /// `EngineContext` or `Runs` reference, so no shutdown `Arc` cycle).
    blocking: Option<BlockingThreads>,
    /// Shared engine-owned store, also bound before the first peer request.
    store: Option<UserStore>,
    /// Weak handle to the engine's `GroupPeer` (never strong, avoiding any
    /// `EngineContext <-> State` shutdown `Arc` cycle).
    peer_weak: Option<Weak<dyn GroupPeer>>,
    /// Local Run index handle for moving Wall allowance refetch stops
    /// (ADR 0052 and 0054; holds no `EngineContext`).
    run_index: Option<RunIndex>,
    /// Engine clock for deterministic retry and commit-wait sleeps (ADR 0059).
    clock: Option<Clock>,
    /// Tracked task starter from the engine's task owner so peer-extension
    /// handlers (`RemoveMemberMapHandler`) can respawn the member-addition
    /// handoff reconciler without holding `EngineContext` or `Runs` (#4512).
    task_starter: Option<TaskStarter>,
}

/// Source-side identity of one outbound domain handoff so repeated
/// `partition.drain_domains` calls after a lost drain or activate reply stay
/// idempotent without re-fencing, re-exporting, or duplicating trace events
/// (#4512).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct OutboundHandoffKey {
    source_run_id: RunId,
    to_run_id: RunId,
    domain_key: String,
    map_epoch: u64,
}

/// Source-side progress for an outbound domain handoff (#4512).
#[derive(Clone)]
enum OutboundHandoffPhase {
    /// `partition.handoff_domain` was acked by the destination and durable
    /// `__goodfetch_draining_out` (if live) was persisted on the source; only
    /// `partition.activate_domain` and source cleanup remain.
    PendingActivate {
        had_refetch_stops: bool,
        cleanup: SourceCleanup,
        transferred_areas: Vec<String>,
    },
    /// Destination activation and source cleanup both succeeded.
    Completed,
}

/// Prepared outside the writer. Enqueuing the hold and exposing the map
/// happen in the same post-commit callback, independent of the caller.
struct Incoming {
    target: RunId,
    reserved: Option<goodfetch_crawl::IncomingHold>,
    domains: BTreeMap<String, Option<String>>,
    epoch: u64,
}

type HoldReceipt = Pin<Box<dyn Future<Output = Result<(), CallError>> + Send>>;

impl Incoming {
    fn install(self, state: &State, epoch: u64) -> Option<HoldReceipt> {
        if self.epoch != epoch {
            return None;
        }
        let domains: Vec<_> = self
            .domains
            .into_iter()
            .filter(|(domain, source)| {
                !source
                    .as_ref()
                    .is_some_and(|from| state.activated_from(&self.target, domain, from, epoch))
            })
            .collect();
        if domains.is_empty() {
            return None;
        }
        let keys = domains.iter().map(|(domain, _)| domain.clone()).collect();
        state.record_held_incoming_fences(&self.target, epoch, domains, false);
        self.reserved
            .map(|hold| Box::pin(hold.commit(keys)) as HoldReceipt)
    }
}

/// Control signal for a crawl's tracked member-addition handoff reconciler
/// (#4512).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReconcileControl {
    Active(u64),
    Cancelled,
}

#[derive(Default)]
struct ReconcilerTable {
    next_id: u64,
    active: BTreeMap<RunId, (u64, tokio::sync::watch::Sender<ReconcileControl>)>,
}

/// Unactivated source provenance accumulated across `held_incoming` fence
/// placements on `(partition_run_id, domain_key)` until the fence is lifted
/// or activated (#4512).
#[derive(Clone, Debug, PartialEq, Eq)]
enum FenceSourceProvenance {
    /// Every still-unactivated fence placement came from this single member.
    Single(String),
    /// At least one still-unactivated fence placement had an unknown source
    /// (`None`) or multiple distinct members placed unactivated fences.
    MultipleOrUnknown,
}

impl FenceSourceProvenance {
    fn from_option(from_member: Option<String>) -> Self {
        match from_member {
            Some(member) => Self::Single(member),
            None => Self::MultipleOrUnknown,
        }
    }

    fn merge(&mut self, incoming: Option<String>) {
        match (&*self, incoming) {
            (Self::Single(existing), Some(member)) if *existing == member => {}
            _ => *self = Self::MultipleOrUnknown,
        }
    }

    fn is_sole_member(&self, member: &str) -> bool {
        matches!(self, Self::Single(sole) if sole == member)
    }
}

/// Tracked `held_incoming` fence metadata for `(partition_run_id, domain_key)`
/// so delayed activations, older-epoch drained-source cleanups, and unacked
/// withdrawn-target reconciliations never lift a newer epoch's or different
/// source's `held_incoming` fence (#4512).
#[derive(Clone, Debug, PartialEq, Eq)]
struct HeldIncomingFence {
    map_epoch: u64,
    earliest_epoch: u64,
    sources: FenceSourceProvenance,
    snapshot_installed_epoch: Option<u64>,
    revision: u64,
}

/// While a Lead fans out a resume it may also resume its own Partition.
/// Keep the stricter limit through both commits and any partial failure.
struct ReportLimit {
    bytes: u64,
    pending: usize,
    failed: bool,
}

/// Logically coupled in-memory Partitioned crawl and local Partition metadata,
/// kept under one `RwLock` so `cache_record`, reverse lookups, and domain
/// queries observe a single consistent snapshot without nested locks.
#[derive(Default)]
struct CrawlRegistry {
    /// Known Partitioned crawls keyed by Partitioned crawl ID.
    known: BTreeMap<RunId, PartitionedCrawlRecord>,
    /// Ephemeral restrictions on known crawls, separate from committed settings.
    report_limits: BTreeMap<RunId, ReportLimit>,
    /// Reverse lookup from a Partition's Run ID to `(crawl_id, partition_index)`.
    by_partition_run: BTreeMap<RunId, (RunId, u32)>,
    /// Old routers can still refuse links and a replacement can inherit
    /// a worker failure the local writer could not commit.
    forwarding_sources: forwarder::ForwardingSources,
    /// Pending Partition start preparations keyed by Partition Run ID, bounded
    /// by [`PREPARED_TTL`] and [`MAX_PREPARED_ENTRIES`] (#4426).
    prepared: BTreeMap<RunId, MemberStart>,
    /// Short-lived fail-closed markers for freshly registered Partition Run
    /// IDs awaiting Phase 2 `crawl.start`, bounded by
    /// [`PENDING_PARTITION_START_TTL`] and [`MAX_PARTITION_RUN_ENTRIES`]
    /// (#4426).
    pending_partition_starts: BTreeMap<RunId, PendingPartitionStart>,
    /// Local Partition run folders keyed by Partition Run ID (for read-only
    /// Dataset reads after a Partition finishes).
    run_folders: BTreeMap<RunId, PathBuf>,
    /// Domain-key settings cached per Partition Run ID so resume preserves them.
    domain_keys: BTreeMap<RunId, Arc<DomainKeys>>,
    /// Shared live `PartitionMap` handles per Partitioned crawl ID so
    /// membership changes atomically update every live router and forwarder,
    /// bounded by [`MAX_KNOWN_CRAWLS`] and unreferenced-handle pruning (#4426).
    live_maps: BTreeMap<RunId, Arc<RwLock<Arc<PartitionMap>>>>,
    /// Known domain keys seen/seeded for each Partitioned crawl (used when a
    /// Group member joins to hold incoming moving domains on the new Partition),
    /// bounded by [`MAX_KNOWN_CRAWLS`] x [`MAX_KNOWN_DOMAINS_PER_CRAWL`] (#4426).
    known_domains: BTreeMap<RunId, BTreeSet<String>>,
    /// Source-scoped handoff keys already acknowledged via `trace_ack_handoff`
    /// during live/removal-drain handoff (`handoffState[d] = "acked"`), so a
    /// subsequent `runs adopt` after an `activate_domain` failure skips
    /// `adopt_handoff` and recovers straight via `activate_domain` (`admit_domain`)
    /// (ADRs 0054 and 0060, #4505).
    acked_domains: BTreeSet<ActivatedHandoffKey>,
    /// Empty adoptions committed directly to an ended Run. Retain the
    /// exact source until activation records a durable receipt.
    offline_installs: BTreeSet<ActivatedHandoffKey>,
    /// Source-scoped handoff keys already activated by `ActivateDomainHandler`
    /// so retried/fallback activations for the exact same source Partition stay
    /// idempotent without short-circuiting a different departing source carrying
    /// pending work at the same `map_epoch` (ADR 0054, #4505).
    activated_domains: BTreeSet<ActivatedHandoffKey>,
    /// Domain handoffs already fenced during `on_removal_drain`, keyed by
    /// Partitioned crawl ID, so a later `runs adopt` emits `adopt_handoff`
    /// directly without duplicating `fence_domain` (ADRs 0054 and 0060).
    fenced_removals: BTreeMap<RunId, BTreeSet<FencedDomainMove>>,
    /// Source-side outbound handoff phases so repeated `partition.drain_domains`
    /// calls after a lost drain or activate reply resume idempotently (#4512).
    outbound_handoffs: BTreeMap<OutboundHandoffKey, OutboundHandoffPhase>,
    /// Unconfirmed member-addition domain handoffs awaiting Lead reconciliation
    /// (#4512).
    pending_added_handoffs: BTreeMap<RunId, PendingRebalance>,
    /// Unconfirmed ended-owner forwarding reroute handoffs keyed by
    /// `(crawl_id, domain_key)` -> `(ended_slot, target_slot, map_epoch)` so
    /// retries finish draining seen fingerprints + ADR 0052 refetch stops
    /// before exposing `target_slot` (#4478).
    pending_ended_owner_handoffs: BTreeMap<(RunId, String), (PartitionSlot, PartitionSlot, u64)>,
    /// Effective forwarding durability policy cached per Partition Run ID so
    /// `run.resume` and auto-resume preserve the Run's durability/spill policy
    /// (#4478), bounded by [`MAX_PARTITION_RUN_ENTRIES`] (#4426).
    durability_policies: BTreeMap<RunId, ForwardDurabilityPolicy>,
    /// Highest `map_epoch` and source metadata for an active `held_incoming`
    /// fence on `(partition_run_id, domain_key)`, bounded by
    /// [`MAX_HANDOFF_HISTORY_ENTRIES`], so delayed activations, older-epoch
    /// drained-source cleanups, and unacked withdrawn-target reconciliations
    /// never lift a newer epoch's `held_incoming` fence (#4512).
    held_incoming_fences: BTreeMap<(RunId, String), HeldIncomingFence>,
    /// Highest `map_epoch` that placed a `draining_out` fence on
    /// `(partition_run_id, domain_key)`, bounded by
    /// [`MAX_HANDOFF_HISTORY_ENTRIES`], so delayed activations never clear a
    /// newer epoch's outbound drain and newer activations safely clear stale
    /// older-epoch `draining_out` fences (#4512).
    draining_out_epochs: BTreeMap<(RunId, String), u64>,
    /// Crawl currently executing SQLite `DELETE` + `COMMIT` on the single
    /// `UserStore` writer (`UnregisterLease`), blocking concurrent prepares and
    /// resumes until memory is reconciled.
    unregistering: Option<RunId>,
    /// Strictly increasing sequence stamped on every attached `ForwarderHandle`
    /// so `ForwarderFor::Start` never displaces a concurrent `StandaloneResume`
    /// that attached after `start_prepared_partition`'s liveness check.
    forwarder_seq: u64,
    /// Strictly increasing sequence stamped on every `HeldIncomingFence`
    /// insert or update so `cleanup_failed_partition_start` removes an initial
    /// hold only if no concurrent `PublishMap` or handoff touched it.
    fence_seq: u64,
}

impl CrawlRegistry {
    fn remove_unmodified_held_incoming_fences(
        &mut self,
        part_run_id: &RunId,
        inserted_held_domains: &[(String, u64)],
    ) {
        for (domain, inserted_revision) in inserted_held_domains {
            let key = (part_run_id.clone(), domain.clone());
            let removable = self
                .held_incoming_fences
                .get(&key)
                .is_some_and(|fence| fence.revision == *inserted_revision);
            if removable {
                self.held_incoming_fences.remove(&key);
            }
        }
    }

    fn report_limit(&self, id: &RunId) -> Option<u64> {
        let stored = self
            .known
            .get(id)
            .and_then(|record| record.report_domain_bytes);
        stored
            .into_iter()
            .chain(self.report_limits.get(id).map(|limit| limit.bytes))
            .min()
    }

    fn allows_live_failed_start_removal(
        &self,
        crawl_id: &RunId,
        failed_token: Option<&str>,
        now: tokio::time::Instant,
        forwarders: &BTreeMap<RunId, Arc<ForwarderHandle>>,
    ) -> bool {
        if self
            .known
            .get(crawl_id)
            .is_some_and(|record| record.map.map_epoch != 1)
        {
            return false;
        }
        for entry in self.prepared.values() {
            if entry.crawl_id != *crawl_id {
                continue;
            }
            let blocks = match entry.phase {
                StartPhase::Opening(_) => true,
                StartPhase::Released(deadline) => deadline > now,
                StartPhase::Prepared(_, deadline) | StartPhase::Waiting(deadline) => {
                    deadline > now
                        && entry.admission.as_ref().map(|ticket| ticket.token.as_str())
                            != failed_token
                }
            };
            if blocks {
                return false;
            }
        }
        !forwarders.values().any(|handle| {
            handle.crawl_id() == crawl_id && handle.blocks_failed_start_removal(failed_token, now)
        })
    }

    /// Removes all in-memory state associated with `crawl_id`. When `guard` is
    /// `Some`, refuses to remove any record failing
    /// [`PartitionedCrawlRecord::matches_failed_start`] so failed-start cleanup
    /// never touches a pre-existing, same-millisecond racing, or rebalanced
    /// crawl (#4426).
    fn remove_crawl(
        &mut self,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> Option<Vec<RunId>> {
        if let Some(failed_guard) = guard {
            let record = self.known.get(crawl_id)?;
            if !record.matches_failed_start(failed_guard) {
                return None;
            }
        }
        let removed_record = self.known.remove(crawl_id);
        self.report_limits.remove(crawl_id);
        let mut part_ids = BTreeSet::new();
        if let Some(ref record) = removed_record {
            for slot in &record.map.slots {
                part_ids.insert(slot.run_id.clone());
            }
            for archived in &record.departed {
                part_ids.insert(archived.run_id.clone());
            }
        }
        self.by_partition_run.retain(|part_id, (cid, _)| {
            if cid == crawl_id {
                part_ids.insert(part_id.clone());
                false
            } else {
                true
            }
        });
        self.prepared.retain(|_, entry| {
            entry.crawl_id != *crawl_id || matches!(entry.phase, StartPhase::Opening(_))
        });
        self.pending_partition_starts
            .retain(|_, entry| entry.crawl_id != *crawl_id);
        for part_id in &part_ids {
            self.run_folders.remove(part_id);
            self.domain_keys.remove(part_id);
            self.durability_policies.remove(part_id);
        }
        self.live_maps.remove(crawl_id);
        self.known_domains.remove(crawl_id);
        self.fenced_removals.remove(crawl_id);
        self.pending_added_handoffs.remove(crawl_id);
        self.pending_ended_owner_handoffs
            .retain(|(cid, _), _| cid != crawl_id);
        if !part_ids.is_empty() {
            self.acked_domains
                .retain(|key| !part_ids.contains(&key.target_run_id));
            self.offline_installs
                .retain(|key| !part_ids.contains(&key.target_run_id));
            self.activated_domains
                .retain(|key| !part_ids.contains(&key.target_run_id));
            self.outbound_handoffs.retain(|key, _| {
                !part_ids.contains(&key.source_run_id) && !part_ids.contains(&key.to_run_id)
            });
            self.held_incoming_fences
                .retain(|(run_id, _), _| !part_ids.contains(run_id));
            self.draining_out_epochs
                .retain(|(run_id, _), _| !part_ids.contains(run_id));
        }
        if removed_record.is_some() || !part_ids.is_empty() {
            Some(part_ids.into_iter().collect())
        } else {
            None
        }
    }

    fn evict_oldest_known_if_full(
        &mut self,
        incoming_crawl_id: &RunId,
        protected_crawls: &BTreeSet<RunId>,
        now: tokio::time::Instant,
    ) -> Vec<RunId> {
        if self.known.contains_key(incoming_crawl_id) || self.known.len() < MAX_KNOWN_CRAWLS {
            return Vec::new();
        }
        State::sweep_expired_prepared(&mut self.prepared, now);
        State::sweep_expired_pending_partition_starts(&mut self.pending_partition_starts, now);

        let mut registry_protected: BTreeSet<RunId> = BTreeSet::new();
        for entry in self.prepared.values() {
            registry_protected.insert(entry.crawl_id.clone());
        }
        for entry in self.pending_partition_starts.values() {
            registry_protected.insert(entry.crawl_id.clone());
        }
        for (cid, items) in &self.pending_added_handoffs {
            if !items.is_empty() {
                registry_protected.insert(cid.clone());
            }
        }
        for (cid, _) in self.pending_ended_owner_handoffs.keys() {
            registry_protected.insert(cid.clone());
        }
        for (key, phase) in &self.outbound_handoffs {
            if !matches!(phase, OutboundHandoffPhase::Completed) {
                if let Some((cid, _)) = self.by_partition_run.get(&key.source_run_id) {
                    registry_protected.insert(cid.clone());
                }
                if let Some((cid, _)) = self.by_partition_run.get(&key.to_run_id) {
                    registry_protected.insert(cid.clone());
                }
            }
        }
        for (cid, handle) in &self.live_maps {
            if Arc::strong_count(handle) > 1 {
                registry_protected.insert(cid.clone());
            }
        }

        let mut evicted_parts = Vec::new();
        while self.known.len() >= MAX_KNOWN_CRAWLS {
            let candidate = self
                .known
                .iter()
                .filter(|(cid, _)| {
                    *cid != incoming_crawl_id
                        && !protected_crawls.contains(*cid)
                        && !registry_protected.contains(*cid)
                })
                .min_by_key(|(cid, rec)| (rec.created_at, (*cid).clone()))
                .map(|(cid, _)| cid.clone());
            let Some(victim) = candidate else {
                break;
            };
            if let Some(parts) = self.remove_crawl(&victim, None) {
                evicted_parts.extend(parts);
            }
        }
        evicted_parts
    }

    fn bound_crawl_map<V>(
        map: &mut BTreeMap<RunId, V>,
        known: &BTreeMap<RunId, PartitionedCrawlRecord>,
        incoming: &RunId,
    ) {
        if map.contains_key(incoming) || map.len() < MAX_KNOWN_CRAWLS {
            return;
        }
        map.retain(|cid, _| known.contains_key(cid));
        while map.len() >= MAX_KNOWN_CRAWLS {
            let Some(oldest) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn bound_partition_run_map<V>(
        map: &mut BTreeMap<RunId, V>,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
        incoming: &RunId,
    ) {
        if map.contains_key(incoming) || map.len() < MAX_PARTITION_RUN_ENTRIES {
            return;
        }
        map.retain(|run_id, _| by_partition_run.contains_key(run_id));
        while map.len() >= MAX_PARTITION_RUN_ENTRIES {
            let Some(oldest) = map.keys().next().cloned() else {
                break;
            };
            map.remove(&oldest);
        }
    }

    fn bound_activated_set(
        set: &mut BTreeSet<ActivatedHandoffKey>,
        by_partition_run: &BTreeMap<RunId, (RunId, u32)>,
    ) {
        if set.len() < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        set.retain(|key| by_partition_run.contains_key(&key.target_run_id));
        while set.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
            let Some(victim) = set.iter().min_by_key(|k| k.map_epoch).cloned() else {
                break;
            };
            set.remove(&victim);
        }
    }

    fn bound_outbound_handoffs(&mut self) {
        if self.outbound_handoffs.len() < MAX_HANDOFF_HISTORY_ENTRIES {
            return;
        }
        self.outbound_handoffs.retain(|key, phase| {
            !matches!(phase, OutboundHandoffPhase::Completed)
                || self.by_partition_run.contains_key(&key.source_run_id)
        });
        while self.outbound_handoffs.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
            let victim = self
                .outbound_handoffs
                .iter()
                .filter(|(_, phase)| matches!(phase, OutboundHandoffPhase::Completed))
                .min_by_key(|(key, _)| key.map_epoch)
                .map(|(key, _)| key.clone())
                .or_else(|| {
                    self.outbound_handoffs
                        .keys()
                        .min_by_key(|key| key.map_epoch)
                        .cloned()
                });
            let Some(victim) = victim else {
                break;
            };
            self.outbound_handoffs.remove(&victim);
        }
    }
}

type DomainLock = Arc<AsyncMutex<()>>;

#[derive(Default)]
struct DomainHandoffLocks(Mutex<BTreeMap<(RunId, String), DomainLock>>);

impl DomainHandoffLocks {
    fn one(&self, run_id: &RunId, domain: &str) -> DomainLock {
        self.for_run(run_id)(domain)
    }

    // Drop unused entries once per request, including multi-domain publications.
    fn for_run<'a>(&'a self, run_id: &'a RunId) -> impl FnMut(&str) -> DomainLock + 'a {
        let mut locks = self.0.lock();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        move |domain| {
            Arc::clone(
                locks
                    .entry((run_id.clone(), domain.to_owned()))
                    .or_default(),
            )
        }
    }
}

#[derive(Default)]
struct RunLocks(Mutex<BTreeMap<RunId, Arc<AsyncMutex<()>>>>);

impl RunLocks {
    fn one(&self, id: &RunId) -> Arc<AsyncMutex<()>> {
        let mut locks = self.0.lock();
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        Arc::clone(locks.entry(id.clone()).or_default())
    }
}

#[derive(Clone, Copy)]
enum ForwardingUpdate {
    /// A poll can reveal losses before it can establish delivery.
    Observed,
    /// Direct reports, settled sources in a final poll, and the publication
    /// of an already committed result can confirm a deferred outcome.
    Confirmed,
}

enum RecordChange {
    /// Only a published row owns this metadata. A stale reporter cannot
    /// recreate a deleted crawl or overwrite another writer's fields.
    Metadata,
    /// The map may be known locally before the first registration or
    /// a newer publication reaches the store.
    Assignment,
}

/// Outcome of a local failed-start unregister check against SQLite and the
/// in-memory registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnregisterOutcome {
    /// The crawl was deleted locally (SQLite row and/or in-memory metadata).
    Deleted,
    /// Only this attempt was retired from `RegistrationAttempts::Multiple`
    /// while other attempts remain; remote peers may still hold this attempt
    /// and must be notified.
    RetiredAttempt,
    /// Neither SQLite nor the in-memory registry held this crawl locally (for
    /// example, a non-Lead local commit failure after Lead accepted); remote
    /// peers may still hold this attempt and must be notified.
    Missing,
    /// The crawl exists locally and is protected from failed-start removal
    /// (`map_epoch > 1`, `Committed`, active/prepared Partition, or attempt
    /// mismatch); skip redundant self-Lead unregister when this member is Lead,
    /// while still fanning out guarded `partition.unregister` to remote peers.
    Protected,
}

impl UnregisterOutcome {
    fn deleted(self) -> bool {
        matches!(self, Self::Deleted)
    }
}

/// Shared state of the Partitioned crawl contribution on one engine instance.
///
/// Holds NO strong `EngineContext` or `Runs` handles so shutdown never forms an
/// `Arc` cycle.
struct State {
    runtime: CrawlRuntime,
    /// Engine handles bound during startup or at the first call (`blocking`, `store`, `peer_weak`,
    /// `run_index`).
    host: Mutex<HostHandles>,
    /// Only a complete ownership load permits guard dispatch.
    hydrated: tokio::sync::OnceCell<()>,
    /// In-memory Partitioned crawl records, live map handles, preparations,
    /// run folders, domain keys, and activated domains.
    registry: Arc<RwLock<CrawlRegistry>>,
    /// Per-`(target_run_id, domain_key)` async serialization locks for
    /// `HandoffDomainHandler` so concurrent handoff retries never interleave
    /// `refetch_stops` insert, snapshot commit, and rollback (#4502).
    handoff_locks: DomainHandoffLocks,
    /// Per-`(crawl_id, domain_key)` async serialization locks for
    /// `ResolveForwardOwnerHandler` (kept distinct from `handoff_locks` so
    /// Lead-local handoff installs never deadlock, #4478).
    resolve_owner_locks: DomainHandoffLocks,
    /// Per-`source_run_id` async serialization locks for outbound
    /// `DrainDomainsHandler` retries so a repeated `partition.drain_domains`
    /// waits for an in-flight call and observes its recorded phase (#4512).
    outbound_handoff_locks: RunLocks,
    /// Two independent admission hooks must not prepare the same next slot.
    /// This lock is never held when publishing or draining.
    addition_locks: RunLocks,
    /// Active per-Partition link forwarder handles keyed by Partition Run ID
    /// (#4478).
    active_forwarders: Arc<Mutex<BTreeMap<RunId, Arc<ForwarderHandle>>>>,
    /// Active member-addition reconciliation task channels keyed by crawl ID
    /// (#4512).
    reconcilers: Mutex<ReconcilerTable>,
    /// Per-`State` monotonic nonce mixed with `EngineContext::draw_u64()` to
    /// mint unique per-attempt `start_token` values even within the same wall
    /// millisecond (#4426).
    start_token_nonce: AtomicU64,
}

impl State {
    fn new(runtime: CrawlRuntime) -> Self {
        Self {
            runtime,
            host: Mutex::new(HostHandles::default()),
            hydrated: tokio::sync::OnceCell::new(),
            registry: Arc::new(RwLock::new(CrawlRegistry::default())),
            handoff_locks: DomainHandoffLocks::default(),
            resolve_owner_locks: DomainHandoffLocks::default(),
            outbound_handoff_locks: RunLocks::default(),
            addition_locks: RunLocks::default(),
            active_forwarders: Arc::new(Mutex::new(BTreeMap::new())),
            reconcilers: Mutex::new(ReconcilerTable::default()),
            start_token_nonce: AtomicU64::new(0),
        }
    }

    fn next_start_token(&self, context: &CallContext) -> String {
        let random_bits = context.engine().draw_u64();
        let nonce = self
            .start_token_nonce
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        format!("{random_bits:016x}-{nonce:016x}")
    }

    fn next_crawl_id(&self, context: &CallContext) -> RunId {
        let random_bits = context.engine().draw_u64();
        let nonce = self
            .start_token_nonce
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        RunId::parse(&format!("pc-{random_bits:016x}-{nonce:016x}"))
            .expect("invariant: valid generated Partitioned crawl ID")
    }

    fn forwarder_seq(&self) -> u64 {
        self.registry.read().forwarder_seq
    }

    fn pending_ended_owner_handoff(
        &self,
        crawl_id: &RunId,
        domain_key: &str,
    ) -> Option<(PartitionSlot, PartitionSlot, u64)> {
        self.registry
            .read()
            .pending_ended_owner_handoffs
            .get(&(crawl_id.clone(), domain_key.to_owned()))
            .cloned()
    }

    fn set_pending_ended_owner_handoff(
        &self,
        crawl_id: RunId,
        domain_key: String,
        ended: PartitionSlot,
        target: PartitionSlot,
        map_epoch: u64,
    ) {
        let mut registry = self.registry.write();
        let key = (crawl_id, domain_key);
        let CrawlRegistry {
            known,
            pending_ended_owner_handoffs,
            ..
        } = &mut *registry;
        if !pending_ended_owner_handoffs.contains_key(&key)
            && pending_ended_owner_handoffs.len() >= MAX_HANDOFF_HISTORY_ENTRIES
        {
            pending_ended_owner_handoffs.retain(|(cid, _), _| known.contains_key(cid));
            while pending_ended_owner_handoffs.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
                let Some(victim) = pending_ended_owner_handoffs
                    .iter()
                    .min_by_key(|(_, (_, _, epoch))| *epoch)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                pending_ended_owner_handoffs.remove(&victim);
            }
        }
        pending_ended_owner_handoffs.insert(key, (ended, target, map_epoch));
    }

    fn clear_pending_ended_owner_handoff(&self, crawl_id: &RunId, domain_key: &str) {
        self.registry
            .write()
            .pending_ended_owner_handoffs
            .remove(&(crawl_id.clone(), domain_key.to_owned()));
    }

    fn set_durability_policy(&self, run_id: RunId, policy: ForwardDurabilityPolicy) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            durability_policies,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(durability_policies, by_partition_run, &run_id);
        durability_policies.insert(run_id, policy);
    }

    fn durability_policy_for(
        &self,
        record: &PartitionedCrawlRecord,
        run_id: &RunId,
        settings: &Map<String, Value>,
    ) -> ForwardDurabilityPolicy {
        let previous = self
            .registry
            .read()
            .durability_policies
            .get(run_id)
            .copied()
            .unwrap_or_else(|| ForwardDurabilityPolicy::for_record(record));
        let policy = previous.with_settings(settings);
        if policy != previous {
            self.set_durability_policy(run_id.clone(), policy);
        }
        policy
    }

    fn report_limit(&self, id: &RunId) -> Option<u64> {
        self.registry.read().report_limit(id)
    }

    fn forwarder_status(&self, run_id: &RunId) -> Option<ForwardStatusResponse> {
        let mut status = self.sample_forwarder(run_id)?;
        let registry = self.registry.read();
        let limit = registry
            .by_partition_run
            .get(run_id)
            .and_then(|(id, _)| registry.report_limit(id));
        if let Some(bytes) = limit {
            if let Some(failure) = &mut status.incomplete {
                Self::trim_diagnostic(failure, status.settlement.as_mut(), bytes);
            }
            if let Some(failure) = &mut status.refused {
                Self::trim_diagnostic(failure, None, bytes);
            }
        }
        Some(status)
    }

    fn sample_forwarder(&self, run_id: &RunId) -> Option<ForwardStatusResponse> {
        // A replacement must not retire this handle between lookup and sampling.
        let forwarders = self.active_forwarders.lock();
        let live = forwarders.get(run_id).map(|handle| handle.status());
        if live.as_ref().is_some_and(|s| s.pending > 0) {
            return live;
        }
        let registry = self.registry.read();
        let Some((crawl, partition)) = registry
            .by_partition_run
            .get(run_id)
            .and_then(|(id, partition)| registry.known.get(id).map(|record| (record, *partition)))
        else {
            return live;
        };
        let known = live.is_some();
        let mut status = live.unwrap_or_default();
        let saved = crawl
            .forwarding_settlements
            .iter()
            .find(|s| s.source_run_id == *run_id && s.source_partition == partition);
        // A Lead can also serve as a source. Its conservative balance is
        // not a worker result and cannot confirm its own deferred drain.
        let deferred = saved.filter(|s| s.deferred.is_some());
        let saved = saved.filter(|s| s.deferred.is_none());
        // The live worker may retain more names than the shared crawl
        // budget allowed on disk. Prefer it at equal revision unless the
        // store also carries an unclassified loss or a drain watermark.
        if let Some(worker) = &status.settlement
            && saved.is_none_or(|s| {
                s.revision < worker.revision
                    || (s.revision == worker.revision && !s.recovered && s.unclassified.is_none())
            })
        {
            return Some(status);
        }
        status.settlement = saved.cloned();
        let mut refused = status.refused.take().or_else(|| {
            status
                .incomplete
                .take()
                .filter(|entry| entry.reason == store::ForwardingIncompleteReason::ForwarderClosed)
        });
        status.incomplete = deferred.and_then(|s| s.unclassified.as_deref().cloned());
        for failure in &crawl.incomplete_forwards {
            if failure.source_run_id == *run_id && failure.source_partition == partition {
                if failure.reason != store::ForwardingIncompleteReason::ForwarderClosed {
                    if deferred.is_some() {
                        continue;
                    }
                    status.incomplete = Some(failure.clone());
                    // This unversioned remainder is independent of the
                    // recovery. A delayed notice must not revive the drain.
                    if saved.is_some_and(|s| s.recovered) {
                        status.recovery = status.settlement.take();
                    }
                } else if refused
                    .as_ref()
                    .is_none_or(|current| current.undelivered_count < failure.undelivered_count)
                {
                    refused = Some(failure.clone());
                }
            }
        }
        if status.incomplete.is_none() {
            status.incomplete = refused;
        } else {
            status.refused = refused;
        }
        (known || status.incomplete.is_some() || status.settlement.is_some()).then_some(status)
    }

    fn cancel_forwarders_for_crawl(&self, record: &PartitionedCrawlRecord) {
        let guard = self.active_forwarders.lock();
        for slot in &record.map.slots {
            if let Some(handle) = guard.get(&slot.run_id) {
                // The following stop or abort supplies the actual stop reason
                // to any driver still waiting for its coordinator.
                handle.stop_forwarding();
            }
        }
    }

    async fn restrict_reports<R>(
        &self,
        id: &RunId,
        bytes: u64,
        change: impl Future<Output = Result<R, CallError>>,
    ) -> Result<R, CallError> {
        {
            let mut registry = self.registry.write();
            if registry.known.contains_key(id) {
                let limit = registry
                    .report_limits
                    .entry(id.clone())
                    .or_insert(ReportLimit {
                        bytes,
                        pending: 0,
                        failed: false,
                    });
                if limit.pending == 0 {
                    limit.failed = false;
                }
                limit.bytes = limit.bytes.min(bytes);
                limit.pending += 1;
            }
        }
        let result = change.await;
        let mut registry = self.registry.write();
        if let Some(limit) = registry.report_limits.get_mut(id) {
            limit.failed |= result.is_err();
            limit.pending -= 1;
            if !limit.failed && limit.pending == 0 {
                registry.report_limits.remove(id);
            }
        }
        result
    }

    async fn commit_report_budget(
        self: &Arc<Self>,
        crawl_id: &RunId,
        bytes: u64,
        source: Option<PartitionSlot>,
    ) -> Result<(), CallError> {
        self.restrict_reports(crawl_id, bytes, async {
            let (current, _) = self
                .commit_known_record(crawl_id, move |record, _| {
                    if let Some(slot) = source
                        && record.map.slot(slot.partition).is_none_or(|current| {
                            current.run_id != slot.run_id || current.member != slot.member
                        })
                    {
                        return false;
                    }
                    if record.report_domain_bytes != Some(bytes) {
                        record.report_domain_bytes = Some(bytes);
                        record.report_budget_revision =
                            record.report_budget_revision.saturating_add(1);
                        Self::trim_forwarding(record, bytes);
                    }
                    true
                })
                .await?;
            if !current {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "the resumed Partition changed owners",
                ));
            }
            Ok(())
        })
        .await
    }

    /// Returns true only if this write advanced the source settlement.
    async fn record_forwarding(
        self: &Arc<Self>,
        crawl_id: &RunId,
        entry: Option<ForwardingIncompleteRecord>,
        settlement: Option<ForwardingSettlement>,
    ) -> Result<bool, CallError> {
        if settlement
            .as_ref()
            .is_some_and(|worker| worker.deferred.is_some() || !worker.matches(entry.as_ref()))
        {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "invalid forwarding settlement",
            ));
        }
        let error_code = entry.as_ref().map(|e| e.code.clone());
        // A report may outlive registration. Only the writer can tell whether
        // the crawl still exists when the report reaches its turn.
        let (advanced, _) = self
            .commit_known_record(crawl_id, move |record, _| {
                if settlement.as_ref().is_some_and(|s| !s.belongs_to(record)) {
                    return None;
                }
                Some(Self::merge_forwarding(
                    record,
                    entry,
                    settlement,
                    ForwardingUpdate::Confirmed,
                ))
            })
            .await?;
        let Some(advanced) = advanced else {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "unknown forwarding source",
            ));
        };
        let Some(error_code) = error_code else {
            return Ok(advanced);
        };
        tracing::trace!(
            target: goodfetch_engine::runs::outcome::OUTCOME_TARGET,
            run_id = %crawl_id,
            error_code = error_code.as_str(),
            "the run recorded an error code"
        );
        Ok(advanced)
    }

    fn merge_forwarding(
        record: &mut PartitionedCrawlRecord,
        incoming: impl IntoIterator<Item = ForwardingIncompleteRecord>,
        settlements: impl IntoIterator<Item = ForwardingSettlement>,
        update: ForwardingUpdate,
    ) -> bool {
        let domain_bytes = ForwardDurabilityPolicy::for_record(record).report_domain_bytes;
        let mut remaining: Vec<_> = incoming.into_iter().collect();
        let mut advanced = false;
        for mut next in settlements {
            // Consume both halves before checking the revision. Rejecting a
            // stale pair must never transform its failure into a legacy one.
            let failure = take_worker_failure(&next, &mut remaining);
            if !next.belongs_to(record) || !next.matches(failure.as_ref()) {
                continue;
            }
            if let Some(legacy) = next.unclassified.take() {
                remaining.push(*legacy);
            }
            advanced |= Self::merge_worker(record, next, failure, update);
        }
        for entry in remaining {
            Self::merge_unversioned(record, entry);
        }
        Self::trim_forwarding(record, domain_bytes);
        advanced
    }

    fn merge_worker(
        record: &mut PartitionedCrawlRecord,
        mut next: ForwardingSettlement,
        failure: Option<ForwardingIncompleteRecord>,
        update: ForwardingUpdate,
    ) -> bool {
        let previous = record
            .forwarding_settlements
            .iter()
            .position(|saved| next.same_source(saved));
        let prior = record
            .incomplete_forwards
            .iter()
            .position(|entry| next.same_worker(entry));
        if let Some(index) = previous {
            let saved = &mut record.forwarding_settlements[index];
            let confirms = matches!(update, ForwardingUpdate::Confirmed)
                && next.confirms(saved, failure.as_ref());
            if !next.advances(saved) && !confirms {
                return false;
            }
            if matches!(update, ForwardingUpdate::Observed)
                && !saved.recovered
                && let Some(entry) = prior
            {
                let old = &mut record.incomplete_forwards[entry];
                let pending = failure.as_ref().map_or(0, |new| next.pending(new));
                if next.recovered || pending < saved.pending(old) {
                    saved.revision = next.revision;
                    saved.deferred = Some(next.outcome(failure.as_ref()));
                    if let Some(new) = failure {
                        Self::retain_losses(saved, old, next, new);
                    }
                    return false;
                }
                if saved.count_unknown && !next.count_unknown {
                    next.deferred = Some(next.outcome(failure.as_ref()));
                    next.count_unknown = true;
                }
            }
        }
        // A recovery advances the revision even when the remaining failure
        // has no typed predecessor. Such a loss survives independently.
        let previous = previous.map(|index| record.forwarding_settlements.remove(index));
        let prior = prior.map(|index| record.incomplete_forwards.remove(index));
        let legacy = match previous {
            Some(saved) if !saved.recovered => saved.unclassified,
            _ => prior.map(Box::new),
        };
        if let Some(entry) = failure {
            next.unclassified = legacy;
            record.incomplete_forwards.push(entry);
        } else if let Some(entry) = legacy {
            record.incomplete_forwards.push(*entry);
        }
        record.forwarding_settlements.push(next);
        true
    }

    fn retain_losses(
        saved: &mut ForwardingSettlement,
        old: &mut ForwardingIncompleteRecord,
        next: ForwardingSettlement,
        new: ForwardingIncompleteRecord,
    ) {
        saved.count_unknown |= next.count_unknown;
        if next.lost == saved.lost {
            return;
        }
        old.undelivered_count = saved.pending(old).saturating_add(next.lost_count());
        saved.lost = next.lost;
        saved.lost_domains_truncated |= next.lost_domains_truncated;
        old.domains_truncated |= saved.lost_domains_truncated;
        let mut append = next.lost_domains;
        let mut losses: BTreeSet<_> = new
            .domains
            .iter()
            .zip(&append)
            .filter_map(|(name, lost)| lost.then_some(name.as_str()))
            .collect();
        for (name, flag) in old.domains.iter().zip(&mut saved.lost_domains) {
            if losses.remove(name.as_str()) {
                *flag = true;
            }
        }
        // Reuse the flags to move each new name once in source order.
        for (name, keep) in new.domains.iter().zip(&mut append) {
            *keep = losses.remove(name.as_str());
        }
        for (name, keep) in new.domains.into_iter().zip(append) {
            if keep {
                old.domains.push(name);
                saved.lost_domains.push(true);
            }
        }
    }

    fn merge_unversioned(
        record: &mut PartitionedCrawlRecord,
        mut entry: ForwardingIncompleteRecord,
    ) {
        use store::ForwardingIncompleteReason::ForwarderClosed;

        if let Some(worker) = record
            .forwarding_settlements
            .iter_mut()
            .find(|worker| !worker.recovered && worker.same_worker(&entry))
        {
            worker.unclassified = Some(Box::new(entry));
            return;
        }
        let cumulative = entry.reason == ForwarderClosed;
        if let Some(existing) = record.incomplete_forwards.iter_mut().find(|e| {
            e.source_run_id == entry.source_run_id
                && e.source_partition == entry.source_partition
                && (e.reason == ForwarderClosed) == cumulative
        }) {
            // A legacy worker may report fewer outstanding links after a
            // retry. Refusals, in contrast, never entered the outbox.
            if cumulative && entry.undelivered_count < existing.undelivered_count {
                existing.domains_truncated |= entry.domains_truncated;
                return;
            }
            if cumulative || entry.undelivered_count == existing.undelivered_count {
                entry.domains_truncated |= existing.domains_truncated;
            }
            *existing = entry;
        } else {
            record.incomplete_forwards.push(entry);
        }
    }

    fn trim_forwarding(record: &mut PartitionedCrawlRecord, domain_bytes: u64) {
        // Charge every copy held across sources against one array budget.
        // Keeping a key in one snapshot cannot make its other copies free.
        let mut budget = DomainBudget::new(domain_bytes);
        for failure in &mut record.incomplete_forwards {
            let settlement = record
                .forwarding_settlements
                .iter_mut()
                .find(|s| !s.recovered && s.same_worker(failure));
            Self::trim_failure(failure, settlement, &mut budget);
            if domain_bytes == 0 {
                failure.message = format!("Forwarding ended with reason {}", failure.reason);
            }
        }
    }

    fn trim_diagnostic(
        failure: &mut ForwardingIncompleteRecord,
        settlement: Option<&mut ForwardingSettlement>,
        bytes: u64,
    ) {
        // A previous peer's free-form text can carry names outside the array.
        failure.message = format!("Forwarding ended with reason {}", failure.reason);
        Self::trim_failure(failure, settlement, &mut DomainBudget::new(bytes));
    }

    fn trim_failure(
        failure: &mut ForwardingIncompleteRecord,
        mut settlement: Option<&mut ForwardingSettlement>,
        budget: &mut DomainBudget,
    ) {
        if let Some(legacy) = settlement
            .as_mut()
            .and_then(|worker| worker.unclassified.as_mut())
        {
            legacy.message = format!("Forwarding ended with reason {}", legacy.reason);
            Self::trim_failure(legacy, None, budget);
        }
        let before = failure.domains.len();
        let mut index = 0;
        let mut retained = 0;
        failure.domains.retain(|key| {
            let keep = budget.take(key);
            if let Some(worker) = settlement.as_mut()
                && let Some(lost) = worker.lost_domains.get(index).copied()
            {
                if keep {
                    worker.lost_domains[retained] = lost;
                    retained += 1;
                } else {
                    worker.lost_domains_truncated |= lost;
                }
            }
            index += 1;
            keep
        });
        if let Some(worker) = settlement {
            worker.lost_domains.truncate(retained);
        }
        if before != failure.domains.len() {
            failure.domains_truncated = true;
            failure.domains.shrink_to_fit();
        }
    }

    fn outbound_handoff_phase(&self, key: &OutboundHandoffKey) -> Option<OutboundHandoffPhase> {
        self.registry.read().outbound_handoffs.get(key).cloned()
    }

    fn set_outbound_handoff_phase(&self, key: OutboundHandoffKey, phase: OutboundHandoffPhase) {
        let mut registry = self.registry.write();
        if !registry.outbound_handoffs.contains_key(&key) {
            registry.bound_outbound_handoffs();
        }
        registry.outbound_handoffs.insert(key, phase);
    }

    fn pending_publication(&self, crawl_id: &RunId) -> Option<store::PendingPublication> {
        self.registry
            .read()
            .pending_added_handoffs
            .get(crawl_id)?
            .publication
            .clone()
    }

    fn cache_rebalance(&self, crawl_id: &RunId, pending: PendingRebalance) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known,
            pending_added_handoffs,
            ..
        } = &mut *registry;
        if pending.is_empty() {
            pending_added_handoffs.remove(crawl_id);
        } else {
            CrawlRegistry::bound_crawl_map(pending_added_handoffs, known, crawl_id);
            pending_added_handoffs.insert(crawl_id.clone(), pending);
        }
    }

    fn pending_added_handoffs(&self, crawl_id: &RunId) -> PendingRebalance {
        self.registry
            .read()
            .pending_added_handoffs
            .get(crawl_id)
            .cloned()
            .unwrap_or_default()
    }

    fn clear_pending_added_handoffs(&self, crawl_id: &RunId) {
        self.registry
            .write()
            .pending_added_handoffs
            .remove(crawl_id);
    }

    fn has_pending_added_handoffs(&self, crawl_id: &RunId) -> bool {
        self.registry
            .read()
            .pending_added_handoffs
            .get(crawl_id)
            .is_some_and(|items| !items.is_empty())
    }

    fn ensure_reconciler_channel(
        &self,
        crawl_id: &RunId,
    ) -> Option<(u64, tokio::sync::watch::Receiver<ReconcileControl>)> {
        let mut table = self.reconcilers.lock();
        if let Some((_, tx)) = table.active.get(crawl_id) {
            tx.send_modify(|ctrl| {
                *ctrl = match *ctrl {
                    ReconcileControl::Active(seq) => ReconcileControl::Active(seq.wrapping_add(1)),
                    ReconcileControl::Cancelled => ReconcileControl::Active(1),
                };
            });
            return None;
        }
        table.next_id = table.next_id.wrapping_add(1);
        let id = table.next_id;
        let (tx, rx) = tokio::sync::watch::channel(ReconcileControl::Active(1));
        table.active.insert(crawl_id.clone(), (id, tx));
        Some((id, rx))
    }

    fn wake_reconciler(&self, crawl_id: &RunId) {
        let table = self.reconcilers.lock();
        if let Some((_, tx)) = table.active.get(crawl_id) {
            tx.send_if_modified(|ctrl| {
                if let ReconcileControl::Active(seq) = *ctrl {
                    *ctrl = ReconcileControl::Active(seq.wrapping_add(1));
                    true
                } else {
                    false
                }
            });
        }
    }

    fn cancel_reconciler(&self, crawl_id: &RunId) {
        self.clear_pending_added_handoffs(crawl_id);
        let removed = self.reconcilers.lock().active.remove(crawl_id);
        if let Some((_, tx)) = removed {
            let _ = tx.send(ReconcileControl::Cancelled);
        }
    }

    /// Atomically retires `reconciler_id` for `crawl_id` only when no
    /// concurrent wake bumped `ReconcileControl::Active(seq)` past
    /// `observed_seq` and (unless `exhausted`) no new `pending_added_handoffs`
    /// were recorded after the last sweep (#4512).
    fn try_finish_reconciler(
        &self,
        crawl_id: &RunId,
        reconciler_id: u64,
        observed_seq: u64,
        exhausted: bool,
    ) -> bool {
        let mut table = self.reconcilers.lock();
        let Some((id, tx)) = table.active.get(crawl_id) else {
            return true;
        };
        if *id != reconciler_id {
            return true;
        }
        let current = *tx.borrow();
        match current {
            ReconcileControl::Cancelled => {
                table.active.remove(crawl_id);
                true
            }
            ReconcileControl::Active(current_seq) => {
                if current_seq != observed_seq {
                    return false;
                }
                if !exhausted && self.has_pending_added_handoffs(crawl_id) {
                    return false;
                }
                table.active.remove(crawl_id);
                true
            }
        }
    }

    fn finish_cancelled_reconciler(&self, crawl_id: &RunId, reconciler_id: u64) {
        let mut table = self.reconcilers.lock();
        if table
            .active
            .get(crawl_id)
            .is_some_and(|(id, _)| *id == reconciler_id)
        {
            table.active.remove(crawl_id);
        }
    }

    fn is_acked(&self, key: &ActivatedHandoffKey) -> bool {
        self.registry.read().acked_domains.contains(key)
    }

    fn record_acked(&self, key: ActivatedHandoffKey) -> bool {
        let mut registry = self.registry.write();
        if !registry.acked_domains.contains(&key) {
            let CrawlRegistry {
                acked_domains,
                by_partition_run,
                ..
            } = &mut *registry;
            CrawlRegistry::bound_activated_set(acked_domains, by_partition_run);
        }
        registry.acked_domains.insert(key)
    }

    fn record_install(&self, key: &ActivatedHandoffKey, offline: bool) {
        let mut registry = self.registry.write();
        if !offline {
            registry.offline_installs.remove(key);
        } else if !registry.offline_installs.contains(key) {
            let CrawlRegistry {
                offline_installs,
                by_partition_run,
                ..
            } = &mut *registry;
            CrawlRegistry::bound_activated_set(offline_installs, by_partition_run);
            offline_installs.insert(key.clone());
        }
    }

    // Only a withdrawn-source probe may accept a later adoption from
    // the same Partition. Ordinary retries require the exact epoch.
    async fn activation_epoch(
        &self,
        crawl_id: &RunId,
        key: &ActivatedHandoffKey,
    ) -> Result<Option<u64>, CallError> {
        let end = ActivatedHandoffKey {
            map_epoch: u64::MAX,
            from_partition: u32::MAX,
            ..key.clone()
        };
        if let Some(done) = self
            .registry
            .read()
            .activated_domains
            .range(key.clone()..=end)
            .rfind(|done| done.from_partition == key.from_partition)
        {
            return Ok(Some(done.map_epoch));
        }
        let store = self.bound_store()?;
        key.clone()
            .confirmed_epoch(&store, crawl_id.clone())
            .await
            .map_err(|error| store_error(&error))
    }

    async fn confirm_activation(
        self: &Arc<Self>,
        crawl_id: RunId,
        key: ActivatedHandoffKey,
    ) -> Result<bool, CallError> {
        let store = self.bound_store()?;
        let state = Arc::clone(self);
        key.save(&store, crawl_id, move |key| state.record_activated(key))
            .await
            .map_err(|error| store_error(&error))
    }

    // A publish request identifies the source member but has no Partition
    // index. Keep the full key on the handoff and activation paths (#4505).
    fn activated_from(&self, run_id: &RunId, domain: &str, from: &str, epoch: u64) -> bool {
        let key = |from_partition| ActivatedHandoffKey {
            target_run_id: run_id.clone(),
            from_member: from.to_owned(),
            domain_key: domain.to_owned(),
            map_epoch: epoch,
            from_partition,
        };
        self.registry
            .read()
            .activated_domains
            .range(key(0)..=key(u32::MAX))
            .next()
            .is_some()
    }

    fn record_held_incoming_fences(
        &self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = (String, Option<String>)>,
        snapshot_installed: bool,
    ) -> Vec<(String, u64)> {
        let mut inserted = Vec::new();
        let mut registry = self.registry.write();
        let CrawlRegistry {
            held_incoming_fences,
            by_partition_run,
            fence_seq,
            ..
        } = &mut *registry;
        *fence_seq = fence_seq.wrapping_add(1);
        let revision = *fence_seq;
        for (domain_key, from_member) in domains {
            let key = (run_id.clone(), domain_key.clone());
            let is_new = !held_incoming_fences.contains_key(&key);
            if is_new && held_incoming_fences.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
                held_incoming_fences.retain(|(rid, _), _| by_partition_run.contains_key(rid));
                while held_incoming_fences.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
                    let Some(victim) = held_incoming_fences
                        .iter()
                        .min_by_key(|(_, fence)| fence.map_epoch)
                        .map(|(k, _)| k.clone())
                    else {
                        break;
                    };
                    held_incoming_fences.remove(&victim);
                }
            }
            let snapshot_installed_epoch = snapshot_installed.then_some(map_epoch);
            let incoming_from = from_member;
            held_incoming_fences
                .entry(key)
                .and_modify(|existing| {
                    existing.map_epoch = existing.map_epoch.max(map_epoch);
                    existing.earliest_epoch = existing.earliest_epoch.min(map_epoch);
                    if let Some(installed_epoch) = snapshot_installed_epoch {
                        existing.snapshot_installed_epoch = Some(
                            existing
                                .snapshot_installed_epoch
                                .map_or(installed_epoch, |prev| prev.max(installed_epoch)),
                        );
                    }
                    existing.sources.merge(incoming_from.clone());
                    existing.revision = revision;
                })
                .or_insert_with(|| HeldIncomingFence {
                    map_epoch,
                    earliest_epoch: map_epoch,
                    sources: FenceSourceProvenance::from_option(incoming_from),
                    snapshot_installed_epoch,
                    revision,
                });
            if is_new {
                inserted.push((domain_key, revision));
            }
        }
        inserted
    }

    fn has_newer_held_incoming(&self, run_id: &RunId, domain_key: &str, map_epoch: u64) -> bool {
        self.registry
            .read()
            .held_incoming_fences
            .get(&(run_id.clone(), domain_key.to_owned()))
            .is_some_and(|fence| fence.map_epoch > map_epoch)
    }

    /// Returns `Some(lift_epoch)` when `reconcile_withdrawn_target_moves`'s
    /// unacked (`None`) branch for `(source_run_id -> withdrawn_member,
    /// domain_key, map_epoch)` may safely lift a `PublishMap` `held_incoming`
    /// fence on `source_run_id`: refuses if a newer outbound handoff or
    /// `draining_out` exists, if `domain_key` moved away from `source_run_id`
    /// at a newer epoch, if a real snapshot was installed, or if the active
    /// `held_incoming` fence came from a newer epoch with a different or
    /// unknown source member (#4512).
    fn can_lift_withdrawn_target_hold(
        &self,
        crawl_id: &RunId,
        source_run_id: &RunId,
        domain_key: &str,
        withdrawn_member: &str,
        map_epoch: u64,
    ) -> Option<u64> {
        let registry = self.registry.read();
        if registry.outbound_handoffs.keys().any(|key| {
            key.source_run_id == *source_run_id
                && key.domain_key == domain_key
                && key.map_epoch > map_epoch
        }) {
            return None;
        }
        if registry
            .draining_out_epochs
            .get(&(source_run_id.clone(), domain_key.to_owned()))
            .is_some_and(|&draining_epoch| draining_epoch > map_epoch)
        {
            return None;
        }
        if registry.known.get(crawl_id).is_some_and(|record| {
            record.map.map_epoch > map_epoch
                && record.map.owner_of(domain_key).run_id != *source_run_id
        }) {
            return None;
        }
        let fence = registry
            .held_incoming_fences
            .get(&(source_run_id.clone(), domain_key.to_owned()))?;
        if fence.earliest_epoch <= map_epoch || fence.snapshot_installed_epoch.is_some() {
            return None;
        }
        fence
            .sources
            .is_sole_member(withdrawn_member)
            .then_some(fence.map_epoch)
    }

    fn clear_held_incoming_epoch(&self, run_id: &RunId, domain_key: &str, max_epoch: Option<u64>) {
        let mut registry = self.registry.write();
        let key = (run_id.clone(), domain_key.to_owned());
        let should_remove = registry
            .held_incoming_fences
            .get(&key)
            .is_some_and(|fence| max_epoch.is_none_or(|limit| fence.map_epoch <= limit));
        if should_remove {
            registry.held_incoming_fences.remove(&key);
        }
    }

    fn record_draining_out_epochs(
        &self,
        run_id: &RunId,
        map_epoch: u64,
        domains: impl IntoIterator<Item = String>,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            draining_out_epochs,
            by_partition_run,
            ..
        } = &mut *registry;
        for domain_key in domains {
            let key = (run_id.clone(), domain_key);
            if !draining_out_epochs.contains_key(&key)
                && draining_out_epochs.len() >= MAX_HANDOFF_HISTORY_ENTRIES
            {
                draining_out_epochs.retain(|(rid, _), _| by_partition_run.contains_key(rid));
                while draining_out_epochs.len() >= MAX_HANDOFF_HISTORY_ENTRIES {
                    let Some(victim) = draining_out_epochs
                        .iter()
                        .min_by_key(|(_, epoch)| **epoch)
                        .map(|(k, _)| k.clone())
                    else {
                        break;
                    };
                    draining_out_epochs.remove(&victim);
                }
            }
            draining_out_epochs
                .entry(key)
                .and_modify(|existing| *existing = (*existing).max(map_epoch))
                .or_insert(map_epoch);
        }
    }

    fn has_newer_draining_out(&self, run_id: &RunId, domain_key: &str, map_epoch: u64) -> bool {
        self.registry
            .read()
            .draining_out_epochs
            .get(&(run_id.clone(), domain_key.to_owned()))
            .is_some_and(|&draining_epoch| draining_epoch > map_epoch)
    }

    fn clear_draining_out_epoch(&self, run_id: &RunId, domain_key: &str, max_epoch: Option<u64>) {
        let mut registry = self.registry.write();
        let key = (run_id.clone(), domain_key.to_owned());
        let should_remove = registry
            .draining_out_epochs
            .get(&key)
            .is_some_and(|&draining_epoch| max_epoch.is_none_or(|limit| draining_epoch <= limit));
        if should_remove {
            registry.draining_out_epochs.remove(&key);
        }
    }

    /// Returns `true` when `source_run_id` has already installed a newer-epoch
    /// snapshot or activated `domain_key` at a strictly newer `map_epoch` than
    /// `map_epoch`, so delayed epoch-`map_epoch` source cleanup MUST NOT delete
    /// `source_run_id`'s live `work_items`, `visited`, `payloads`,
    /// `partition_domain_state`, or `refetch_stops` (#4512).
    ///
    /// A bare `record.map` owner change or `PublishMap` `held_incoming` fence
    /// without a newer-epoch snapshot install is NOT enough: while awaiting
    /// `runs adopt`, `source_run_id` still holds only stale pre-`map_epoch`
    /// rows that must be commit-drained while keeping `held_incoming` fenced.
    fn domain_reassigned_to_source_since(
        &self,
        source_run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        let registry = self.registry.read();
        if registry
            .held_incoming_fences
            .get(&(source_run_id.clone(), domain_key.to_owned()))
            .is_some_and(|fence| {
                fence
                    .snapshot_installed_epoch
                    .is_some_and(|epoch| epoch > map_epoch)
            })
        {
            return true;
        }
        registry.activated_domains.iter().any(|key| {
            key.target_run_id == *source_run_id
                && key.domain_key == domain_key
                && key.map_epoch > map_epoch
        })
    }

    /// Returns `Some(current_epoch)` when `crawl_id`'s current map advanced
    /// past `map_epoch` and assigns `domain_key` back to `source_run_id`, so
    /// delayed epoch-`map_epoch` cleanup knows it must ensure a `held_incoming`
    /// fence before committing the stale drain even if the removal `PublishMap`
    /// hold was dropped (#4512).
    fn domain_reassigned_to_source_in_map(
        &self,
        crawl_id: &RunId,
        source_run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> Option<u64> {
        let registry = self.registry.read();
        let record = registry.known.get(crawl_id)?;
        (record.map.map_epoch > map_epoch
            && record.map.owner_of(domain_key).run_id == *source_run_id)
            .then_some(record.map.map_epoch)
    }

    /// Returns `true` when `crawl_id`'s current map advanced past `map_epoch`
    /// and assigned `domain_key` to a Partition other than `run_id`, so a
    /// delayed `ActivateDomain` for `map_epoch` must not unfence `domain_key`
    /// or clear a newer outbound drain on `run_id` (#4512).
    fn domain_moved_away_at_newer_epoch(
        &self,
        crawl_id: &RunId,
        run_id: &RunId,
        domain_key: &str,
        map_epoch: u64,
    ) -> bool {
        self.registry
            .read()
            .known
            .get(crawl_id)
            .is_some_and(|record| {
                record.map.map_epoch > map_epoch
                    && record.map.owner_of(domain_key).run_id != *run_id
            })
    }

    fn record_activated(&self, key: ActivatedHandoffKey) -> bool {
        let mut registry = self.registry.write();
        registry.offline_installs.remove(&key);
        if !registry.activated_domains.contains(&key) {
            let CrawlRegistry {
                activated_domains,
                by_partition_run,
                ..
            } = &mut *registry;
            CrawlRegistry::bound_activated_set(activated_domains, by_partition_run);
        }
        registry.activated_domains.insert(key)
    }

    fn record_fenced_removals(
        &self,
        crawl_id: &RunId,
        moves: impl IntoIterator<Item = FencedDomainMove>,
    ) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known,
            fenced_removals,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_crawl_map(fenced_removals, known, crawl_id);
        let set = fenced_removals.entry(crawl_id.clone()).or_default();
        for mv in moves {
            if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            set.insert(mv);
        }
    }

    fn fenced_removals_for(&self, crawl_id: &RunId, from_member: &str) -> Vec<FencedDomainMove> {
        self.registry
            .read()
            .fenced_removals
            .get(crawl_id)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|entry| entry.from_member == from_member)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn live_map_handle(
        &self,
        crawl_id: &RunId,
        initial: PartitionMap,
    ) -> Arc<RwLock<Arc<PartitionMap>>> {
        let mut registry = self.registry.write();
        if !registry.live_maps.contains_key(crawl_id) {
            registry
                .live_maps
                .retain(|_, handle| Arc::strong_count(handle) > 1);
            while registry.live_maps.len() >= MAX_KNOWN_CRAWLS {
                let Some(oldest) = registry.live_maps.keys().next().cloned() else {
                    break;
                };
                registry.live_maps.remove(&oldest);
            }
        }
        Arc::clone(
            registry
                .live_maps
                .entry(crawl_id.clone())
                .or_insert_with(|| Arc::new(RwLock::new(Arc::new(initial)))),
        )
    }

    fn record_domains(&self, crawl_id: &RunId, domains: impl IntoIterator<Item = String>) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            known,
            known_domains,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_crawl_map(known_domains, known, crawl_id);
        let set = known_domains.entry(crawl_id.clone()).or_default();
        for domain in domains {
            if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            set.insert(domain);
        }
    }

    async fn known_domains_of(&self, crawl_id: &RunId) -> Vec<String> {
        let per_major = self.per_major();
        let local_member = self.peer().map(|peer| peer.member_name().to_owned());
        let (mut set, folders, uncached_local_runs) = {
            let registry = self.registry.read();
            let set: BTreeSet<String> = registry
                .known_domains
                .get(crawl_id)
                .cloned()
                .unwrap_or_default();
            let mut folders = Vec::new();
            let mut uncached_local_runs = Vec::new();
            if let Some(record) = registry.known.get(crawl_id) {
                for slot in &record.map.slots {
                    if let Some(folder) = registry.run_folders.get(&slot.run_id) {
                        folders.push(folder.clone());
                    } else if local_member.as_deref() == Some(slot.member.as_str()) {
                        uncached_local_runs.push(slot.run_id.clone());
                    }
                }
            }
            (set, folders, uncached_local_runs)
        };
        let (resolved_folders, disk_domains) = self
            .run_blocking(move || {
                let mut resolved_folders = Vec::new();
                let mut all_folders = folders;
                if let Some(ref pm) = per_major {
                    for run_id in uncached_local_runs {
                        if let Some(indexed) = lookup_run_folder_in_index(pm, &run_id) {
                            resolved_folders.push((run_id, indexed.clone()));
                            all_folders.push(indexed);
                        } else {
                            all_folders.push(pm.join(RUNS).join(run_id.as_str()));
                        }
                    }
                }
                let mut disk_domains = Vec::new();
                for folder in all_folders {
                    if let Ok(domains) = try_distinct_domains_in_run_file(
                        &folder.join(RUN_FILE),
                        per_major.as_deref(),
                    ) {
                        disk_domains.extend(domains);
                    }
                }
                (resolved_folders, disk_domains)
            })
            .await;
        for (run_id, folder) in resolved_folders {
            self.set_run_folder(run_id, folder);
        }
        set.extend(disk_domains);
        set.into_iter().collect()
    }

    fn peer(&self) -> Option<Arc<dyn GroupPeer>> {
        self.host.lock().peer_weak.as_ref().and_then(Weak::upgrade)
    }

    fn run_index(&self) -> Option<RunIndex> {
        self.host.lock().run_index.clone()
    }

    fn clock(&self) -> Option<Clock> {
        self.host.lock().clock
    }

    fn monotonic_now(&self) -> tokio::time::Instant {
        self.clock().unwrap_or_else(Clock::system).now()
    }

    fn handoff_handles(&self) -> Option<(Arc<dyn GroupPeer>, RunIndex, Clock)> {
        let host = self.host.lock();
        let peer = host.peer_weak.as_ref().and_then(Weak::upgrade)?;
        let run_index = host.run_index.clone()?;
        let clock = host.clock?;
        Some((peer, run_index, clock))
    }

    fn reconciler_handles(&self) -> Option<(Arc<dyn GroupPeer>, Clock, TaskStarter)> {
        let host = self.host.lock();
        let peer = host.peer_weak.as_ref().and_then(Weak::upgrade)?;
        let clock = host.clock?;
        let task_starter = host.task_starter.clone()?;
        Some((peer, clock, task_starter))
    }

    fn active_protected_crawls(&self) -> BTreeSet<RunId> {
        let mut protected: BTreeSet<RunId> =
            self.reconcilers.lock().active.keys().cloned().collect();
        let forwarders = self.active_forwarders.lock();
        for handle in forwarders.values() {
            if !handle.is_finished() {
                protected.insert(handle.crawl_id().clone());
            }
        }
        protected
    }

    fn prune_finished_forwarders(&self, part_ids: &[RunId]) {
        if part_ids.is_empty() {
            return;
        }
        let mut guard = self.active_forwarders.lock();
        for part_id in part_ids {
            if guard
                .get(part_id)
                .is_some_and(|handle| handle.is_finished())
            {
                guard.remove(part_id);
            }
        }
    }

    fn remove_crawl_metadata(
        &self,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> UnregisterOutcome {
        let now = self.monotonic_now();
        {
            let mut forwarders = self.active_forwarders.lock();
            let mut registry = self.registry.write();
            if let Some(failed_guard) = guard {
                let Some(record) = registry.known.get(crawl_id) else {
                    return UnregisterOutcome::Missing;
                };
                if !record.matches_failed_start(failed_guard)
                    || !registry.allows_live_failed_start_removal(
                        crawl_id,
                        failed_guard.expected_start_token(),
                        now,
                        &forwarders,
                    )
                {
                    return UnregisterOutcome::Protected;
                }
            }
            let Some(part_ids) = registry.remove_crawl(crawl_id, guard) else {
                return UnregisterOutcome::Missing;
            };
            for part_id in &part_ids {
                if let Some(handle) = forwarders.remove(part_id) {
                    handle.cancel();
                }
            }
        }
        self.cancel_reconciler(crawl_id);
        UnregisterOutcome::Deleted
    }

    fn cleanup_failed_partition_start(
        &self,
        part_run_id: &RunId,
        failed_handle: &Arc<ForwarderHandle>,
        failed_ticket: Option<&StartTicket>,
        inserted_held_domains: &[(String, u64)],
    ) {
        let owns_active = {
            let mut forwarders = self.active_forwarders.lock();
            let matches = forwarders.get(part_run_id).is_some_and(|current| {
                Arc::ptr_eq(current, failed_handle)
                    || failed_ticket.is_some_and(|ticket| current.has_start_ticket(ticket))
            });
            if matches {
                if let Some(current) = forwarders.remove(part_run_id) {
                    current.cancel();
                }
                true
            } else {
                false
            }
        };
        if !inserted_held_domains.is_empty() {
            self.registry
                .write()
                .remove_unmodified_held_incoming_fences(part_run_id, inserted_held_domains);
        }
        if !owns_active {
            failed_handle.cancel();
        }
    }

    fn prune_ended_start_forwarder(
        &self,
        part_run_id: &RunId,
        attached_handle: &Arc<ForwarderHandle>,
        ticket: Option<&StartTicket>,
    ) {
        let mut forwarders = self.active_forwarders.lock();
        if forwarders.get(part_run_id).is_some_and(|current| {
            Arc::ptr_eq(current, attached_handle)
                || ticket.is_some_and(|t| current.has_start_ticket(t))
        }) && let Some(current) = forwarders.remove(part_run_id)
        {
            current.cancel();
        } else {
            attached_handle.cancel();
        }
    }

    fn sync_registry_indexes(registry: &mut CrawlRegistry, record: &PartitionedCrawlRecord) {
        if !record.known_domains.is_empty() {
            let set = registry
                .known_domains
                .entry(record.crawl_id.clone())
                .or_default();
            for domain in &record.known_domains {
                if set.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                    break;
                }
                set.insert(domain.clone());
            }
        }
        let dk = (!record.domain_keys.is_empty())
            .then(|| Arc::new(DomainKeys::new(record.domain_keys.clone())));
        for slot in &record.map.slots {
            registry.by_partition_run.insert(
                slot.run_id.clone(),
                (record.crawl_id.clone(), slot.partition),
            );
            if let Some(ref dk) = dk {
                let CrawlRegistry {
                    domain_keys,
                    by_partition_run,
                    ..
                } = &mut *registry;
                CrawlRegistry::bound_partition_run_map(domain_keys, by_partition_run, &slot.run_id);
                domain_keys
                    .entry(slot.run_id.clone())
                    .or_insert_with(|| Arc::clone(dk));
            }
        }
    }

    fn merge_departed(
        target: &mut Vec<crate::store::ArchivedPartition>,
        incoming: Vec<crate::store::ArchivedPartition>,
    ) {
        for entry in incoming {
            if let Some(existing) = target.iter_mut().find(|e| e.run_id == entry.run_id) {
                *existing = entry;
            } else {
                target.push(entry);
            }
        }
    }

    fn advance_live_map(live_map: Option<Arc<RwLock<Arc<PartitionMap>>>>, new_map: PartitionMap) {
        if let Some(handle) = live_map {
            let mut slot = handle.write();
            if new_map.map_epoch > slot.map_epoch {
                *slot = Arc::new(new_map);
            }
        }
    }

    fn merge_crawl_record(existing: &mut PartitionedCrawlRecord, record: PartitionedCrawlRecord) {
        if record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
            && existing.map.map_epoch == 1
        {
            existing.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
        }
        if record.map.map_epoch > existing.map.map_epoch {
            existing.map = record.map;
        }
        if existing.start_params.is_none() {
            existing.start_params = record.start_params;
        }
        if existing.report_domain_bytes.is_none()
            || record.report_budget_revision > existing.report_budget_revision
        {
            existing.report_domain_bytes = record.report_domain_bytes;
            existing.report_budget_revision = record.report_budget_revision;
        }
        if existing.domain_keys.is_empty() && !record.domain_keys.is_empty() {
            existing.domain_keys = record.domain_keys;
        }
        for domain in record.known_domains {
            if existing.known_domains.len() >= MAX_KNOWN_DOMAINS_PER_CRAWL {
                break;
            }
            existing.known_domains.insert(domain);
        }
        Self::merge_departed(&mut existing.departed, record.departed);
        Self::merge_forwarding(
            existing,
            record.incomplete_forwards,
            record.forwarding_settlements,
            ForwardingUpdate::Confirmed,
        );
    }

    fn cache_record(&self, record: PartitionedCrawlRecord) -> PartitionedCrawlRecord {
        let mut now = self.monotonic_now();
        let mut protected: Option<BTreeSet<RunId>> = None;
        let (merged, live_map, evicted_parts) = loop {
            let mut registry = self.registry.write();
            let needs_eviction = !registry.known.contains_key(&record.crawl_id)
                && registry.known.len() >= MAX_KNOWN_CRAWLS;
            if needs_eviction && protected.is_none() {
                drop(registry);
                protected = Some(self.active_protected_crawls());
                now = self.monotonic_now();
                continue;
            }
            let evicted_parts = match protected.as_ref() {
                Some(protected) => {
                    registry.evict_oldest_known_if_full(&record.crawl_id, protected, now)
                }
                None => Vec::new(),
            };
            let live_map = registry.live_maps.get(&record.crawl_id).cloned();
            let updated = if let Some(existing) = registry.known.get_mut(&record.crawl_id) {
                Self::merge_crawl_record(existing, record);
                existing.clone()
            } else {
                let mut record = record;
                if !record.incomplete_forwards.is_empty() {
                    let budget = ForwardDurabilityPolicy::for_record(&record).report_domain_bytes;
                    Self::trim_forwarding(&mut record, budget);
                }
                registry
                    .known
                    .insert(record.crawl_id.clone(), record.clone());
                record
            };
            Self::sync_registry_indexes(&mut registry, &updated);
            break (updated, live_map, evicted_parts);
        };
        self.prune_finished_forwarders(&evicted_parts);
        Self::advance_live_map(live_map, merged.map.clone());
        merged
    }

    async fn commit_registration(
        self: &Arc<Self>,
        record: PartitionedCrawlRecord,
        local_member: Option<String>,
        force_committed: bool,
    ) -> Result<(bool, PartitionedCrawlRecord), CallError> {
        let store = self.bound_store()?;
        let crawl_id = record.crawl_id.clone();
        let publisher = Arc::clone(self);
        store::change_record(
            &store,
            crawl_id,
            move |current, _pending, attempts, _receipts| {
                let Some(existing) = current else {
                    let mut record = record;
                    if !record.incomplete_forwards.is_empty() {
                        let budget =
                            ForwardDurabilityPolicy::for_record(&record).report_domain_bytes;
                        Self::trim_forwarding(&mut record, budget);
                    }
                    *attempts = if force_committed
                        || record.map.map_epoch != 1
                        || record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN)
                    {
                        RegistrationAttempts::Committed
                    } else {
                        RegistrationAttempts::Single
                    };
                    return Ok::<_, CallError>((false, record));
                };
                let same_single = !force_committed
                    && *attempts == RegistrationAttempts::Single
                    && existing.map.map_epoch == 1
                    && record.map.map_epoch == 1
                    && existing.created_at == record.created_at
                    && existing.start_token == record.start_token
                    && existing.start_token.as_deref() != Some(SUPERSEDED_START_TOKEN);
                let existed = !same_single;
                let incoming_attempt = StartAttempt::of(&record);
                let incoming_is_superseded =
                    record.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN);
                let existing_is_superseded =
                    existing.start_token.as_deref() == Some(SUPERSEDED_START_TOKEN);
                let mut merged = existing.clone();
                Self::merge_crawl_record(&mut merged, record);
                if same_single {
                    // Idempotent self-retry of sole active attempt keeps Single.
                } else if force_committed || merged.map.map_epoch > 1 || incoming_is_superseded {
                    *attempts = RegistrationAttempts::Committed;
                    if merged.map.map_epoch == 1 {
                        merged.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
                    }
                } else {
                    match attempts {
                        RegistrationAttempts::Single => {
                            if existing_is_superseded {
                                *attempts = RegistrationAttempts::Committed;
                            } else {
                                *attempts = RegistrationAttempts::Multiple(vec![
                                    StartAttempt::of(existing),
                                    incoming_attempt,
                                ]);
                            }
                        }
                        RegistrationAttempts::Multiple(list) => {
                            if !list.contains(&incoming_attempt) {
                                list.push(incoming_attempt);
                                if list.len() > MAX_START_ATTEMPTS {
                                    *attempts = RegistrationAttempts::Committed;
                                }
                            }
                        }
                        RegistrationAttempts::Committed => {}
                    }
                    merged.start_token = Some(SUPERSEDED_START_TOKEN.to_owned());
                }
                Ok((existed, merged))
            },
            move |existed, merged, _pending| {
                let cached = publisher.cache_record(merged);
                if !existed && cached.map.map_epoch == 1 && cached.departed.is_empty() {
                    publisher.record_pending_partition_starts(&cached, local_member.as_deref());
                }
                (existed, cached)
            },
        )
        .await
        .map_err(|error| store_error(&error))?
    }

    /// Evaluate changes against the latest committed epoch. Install all
    /// incoming holds before exposing that epoch, even on cancellation.
    async fn commit_record<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        kind: RecordChange,
        change: impl FnOnce(
            Option<PartitionedCrawlRecord>,
            &mut PendingRebalance,
        ) -> Result<(R, PartitionedCrawlRecord), CallError>
        + Send
        + 'static,
        fence: impl FnOnce(
            &PartitionedCrawlRecord,
            Option<&store::PendingPublication>,
        ) -> Option<Incoming>
        + Send
        + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let publisher = Arc::clone(self);
        let publish = move |(result, incoming): (R, Option<Incoming>),
                            record: PartitionedCrawlRecord,
                            pending: PendingRebalance| {
            let ack =
                incoming.and_then(|incoming| incoming.install(&publisher, record.map.map_epoch));
            publisher.cache_rebalance(&record.crawl_id, pending);
            (result, publisher.cache_record(record), ack)
        };
        let store = self.bound_store()?;
        let state = Arc::clone(self);
        let id = crawl_id.clone();
        let (result, record, ack) = store::change_record(
            &store,
            id.clone(),
            move |stored, pending, attempts, receipts| {
                let latest = match kind {
                    RecordChange::Metadata => stored.cloned(),
                    RecordChange::Assignment => state
                        .get_known(&id)
                        .filter(|live| {
                            stored.is_none_or(|disk| live.map.map_epoch > disk.map.map_epoch)
                        })
                        .or_else(|| stored.cloned()),
                };
                let (result, record) = change(latest, pending)?;
                if matches!(kind, RecordChange::Metadata) {
                    *attempts = RegistrationAttempts::Committed;
                }
                let mut incoming = fence(&record, pending.publication.as_ref());
                if let Some(hold) = &mut incoming {
                    receipts
                        .retain_unconfirmed(&id, &hold.target, hold.epoch, &mut hold.domains)
                        .map_err(|error| store_error(&error))?;
                }
                Ok::<_, CallError>(((result, incoming), record))
            },
            publish,
        )
        .await
        .map_err(|error| store_error(&error))??;
        if let Some(ack) = ack {
            ack.await?;
        }
        Ok((result, record))
    }

    /// Another coordinator can acknowledge a notice through the same file
    /// without updating this registry. Only the durable row settles it.
    async fn committed_record(&self, id: &RunId) -> Result<PartitionedCrawlRecord, CallError> {
        store::load_record(&self.bound_store()?, id)
            .await
            .map_err(|error| store_error(&error))?
            .ok_or_else(|| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("unknown Partitioned crawl `{id}`"),
                )
            })
    }

    async fn commit_known_record<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        change: impl FnOnce(&mut PartitionedCrawlRecord, &mut PendingRebalance) -> R + Send + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let id = crawl_id.clone();
        self.commit_record(
            crawl_id,
            RecordChange::Metadata,
            move |current, pending| {
                let mut record = current.ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("unknown Partitioned crawl `{id}`"),
                    )
                })?;
                let result = change(&mut record, pending);
                Ok((result, record))
            },
            |_, _| None,
        )
        .await
    }

    /// The Lead may itself own a surviving Partition. In that case the
    /// local callback must fence it before the first peer sees the map.
    async fn change_assignment<R: Send + 'static>(
        self: &Arc<Self>,
        crawl_id: &RunId,
        change: impl FnOnce(
            &mut PartitionedCrawlRecord,
            &mut BTreeMap<String, store::PublicationSource>,
            &mut BTreeSet<String>,
        ) -> R
        + Send
        + 'static,
    ) -> Result<(R, PartitionedCrawlRecord), CallError> {
        let local = self.peer().and_then(|peer| {
            self.get_known(crawl_id)?
                .map
                .slots
                .into_iter()
                .find(|slot| slot.member == peer.member_name())
        });
        let reserved = match &local {
            Some(slot) => self.runtime.reserve_incoming_hold(&slot.run_id).await?,
            None => None,
        };
        let id = crawl_id.clone();
        self.commit_record(
            crawl_id,
            RecordChange::Assignment,
            move |current, pending| {
                let mut record = current.ok_or_else(|| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("unknown Partitioned crawl `{id}`"),
                    )
                })?;
                let epoch = record.map.map_epoch;
                let outstanding = pending.publication.is_some();
                let mut sources = pending
                    .publication
                    .take()
                    .map(|item| item.sources)
                    .unwrap_or_default();
                let result = change(&mut record, &mut sources, &mut pending.deferred);
                if outstanding || record.map.map_epoch != epoch {
                    // An unacknowledged addition cannot have started a drain.
                    // If its target left and the exact source now owns the
                    // domain again, neither the Lead nor a peer must fence it.
                    sources.retain(|domain, source| {
                        let owner = record.map.owner_of(domain);
                        source.member != owner.member
                            || source.drain.as_ref().is_none_or(|(partition, run)| {
                                *partition != owner.partition || run != &owner.run_id
                            })
                    });
                    let drains = sources
                        .values()
                        .filter(|source| source.drain.is_some())
                        .count();
                    if pending.domains.len() + drains > MAX_KNOWN_DOMAINS_PER_CRAWL {
                        return Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            format!(
                                "too many unconfirmed domain transfers for Partitioned crawl `{id}`"
                            ),
                        ));
                    }
                    pending.publication = Some(store::PendingPublication {
                        epoch: record.map.map_epoch,
                        sources,
                    });
                }
                Ok((result, record))
            },
            move |record, pending| {
                let target = local?.run_id;
                let domains = pending?
                    .sources
                    .iter()
                    .filter(|(domain, _)| record.map.owner_of(domain).run_id == target)
                    .map(|(domain, source)| (domain.clone(), Some(source.member.clone())))
                    .collect();
                Some(Incoming {
                    target,
                    reserved,
                    domains,
                    epoch: record.map.map_epoch,
                })
            },
        )
        .await
    }

    /// Reject conflicting same-epoch publications and acknowledge stale
    /// requests with the current epoch (#4501).
    async fn apply_published_map(
        self: &Arc<Self>,
        crawl_id: &RunId,
        map: PartitionMap,
        incoming: Option<Incoming>,
    ) -> Result<u64, CallError> {
        let created_at = epoch_millis(self.clock().unwrap_or_else(Clock::system).wall());
        let id = crawl_id.clone();
        let ((), updated) = self.commit_record(crawl_id, RecordChange::Assignment, move |current, _| {
            let record = if let Some(mut existing) = current {
                if map.map_epoch == existing.map.map_epoch && map != existing.map {
                    return Err(CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!(
                            "conflicting `partition.publish_map` at duplicate epoch {} for crawl `{id}`",
                            map.map_epoch
                        ),
                    ));
                }
                if map.map_epoch > existing.map.map_epoch {
                    existing.map = map;
                }
                existing
            } else {
                PartitionedCrawlRecord::from_map(id, map, created_at)
            };
            Ok(((), record))
        }, move |_, _| incoming).await?;
        Ok(updated.map.map_epoch)
    }

    fn remember_host_handles(
        &self,
        blocking: impl FnOnce() -> BlockingThreads,
        peer: Option<&Arc<dyn GroupPeer>>,
        run_index: impl FnOnce() -> RunIndex,
        clock: impl FnOnce() -> Clock,
        task_starter: impl FnOnce() -> TaskStarter,
    ) {
        let mut host = self.host.lock();
        if host.blocking.is_none() {
            host.blocking = Some(blocking());
        }
        if let Some(peer) = peer
            && host.peer_weak.as_ref().and_then(Weak::upgrade).is_none()
        {
            host.peer_weak = Some(Arc::downgrade(peer));
        }
        if host.run_index.is_none() {
            host.run_index = Some(run_index());
        }
        if host.clock.is_none() {
            host.clock = Some(clock());
        }
        if host.task_starter.is_none() {
            host.task_starter = Some(task_starter());
        }
    }

    fn remember_engine(&self, engine: &goodfetch_engine::EngineContext) {
        let peer = engine.group_peer();
        self.remember_host_handles(
            || engine.task_starter().blocking_threads(),
            peer.as_ref(),
            || engine.run_index().clone(),
            || engine.clock(),
            || engine.task_starter().clone(),
        );
    }

    async fn remember_membership_context(
        self: &Arc<Self>,
        ctx: &GroupMembershipContext,
    ) -> Result<(), CallError> {
        self.remember_host_handles(
            || ctx.task_starter.blocking_threads(),
            Some(&ctx.peer),
            || ctx.run_index.clone(),
            || ctx.clock,
            || ctx.task_starter.clone(),
        );
        self.hydrate().await
    }

    fn bind_store(&self, store: UserStore) {
        self.host.lock().store = Some(store);
    }

    fn bound_store(&self) -> Result<UserStore, CallError> {
        self.host.lock().store.clone().ok_or_else(|| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("{HOST_HANDLES_UNINITIALIZED}: Partitioned crawl store is not bound"),
            )
        })
    }

    async fn hydrate(self: &Arc<Self>) -> Result<(), CallError> {
        if self.hydrated.initialized() {
            return Ok(());
        }
        let store = self.bound_store()?;
        let mut restored = false;
        self.hydrated
            .get_or_try_init(|| async {
                let records = store::load_for_guard(&store, MAX_KNOWN_CRAWLS)
                    .await
                    .map_err(|error| store_error(&error))?;
                for stored in records {
                    self.cache_rebalance(&stored.record.crawl_id, stored.pending);
                    self.cache_record(stored.record);
                }
                restored = true;
                Ok::<_, CallError>(())
            })
            .await?;
        // A peer may be the first to recover. Wake after the cell publishes
        // so a simultaneous peer binding cannot miss the restored work.
        if restored {
            handoff::resume_publications(self);
        }
        Ok(())
    }

    /// Never fall through to an ordinary Run handler without ownership,
    /// even if a guard was registered without its prerequisite.
    fn guard_startup(&self, context: &CallContext) -> Option<goodfetch_engine::GuardAnswer> {
        self.remember_engine(context.engine());
        if self.hydrated.initialized() {
            return None;
        }
        Some(Box::pin(std::future::ready(Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "Partition ownership has not been restored",
        )))))
    }

    fn get_known(&self, crawl_id: &RunId) -> Option<PartitionedCrawlRecord> {
        self.registry.read().known.get(crawl_id).cloned()
    }

    fn partition_of(&self, partition_run_id: &RunId) -> Option<(PartitionedCrawlRecord, u32)> {
        let registry = self.registry.read();
        let (crawl_id, idx) = registry.by_partition_run.get(partition_run_id)?;
        registry
            .known
            .get(crawl_id)
            .cloned()
            .map(|record| (record, *idx))
    }

    async fn unregister(
        self: &Arc<Self>,
        crawl_id: &RunId,
        guard: Option<&FailedStartGuard>,
    ) -> Result<UnregisterOutcome, CallError> {
        let store = self.bound_store()?;
        let state_for_acquire = Arc::clone(self);
        let id_for_acquire = crawl_id.clone();
        let expected_for_acquire = guard.cloned();
        let state_for_commit = Arc::clone(self);
        let id_for_commit = crawl_id.clone();
        let expected_for_commit = guard.cloned();
        store::remove_record(
            &store,
            crawl_id,
            guard,
            move |_stored| {
                let now = state_for_acquire.monotonic_now();
                let forwarders = state_for_acquire.active_forwarders.lock();
                let mut registry = state_for_acquire.registry.write();
                if let Some(expected) = expected_for_acquire.as_ref()
                    && !registry.allows_live_failed_start_removal(
                        &id_for_acquire,
                        expected.expected_start_token(),
                        now,
                        &forwarders,
                    )
                {
                    return None;
                }
                registry.unregistering = Some(id_for_acquire.clone());
                Some(UnregisterLease {
                    registry: Arc::clone(&state_for_acquire.registry),
                    crawl_id: id_for_acquire,
                    armed: true,
                })
            },
            move |result, lease| match result {
                store::Removal::Changed => UnregisterOutcome::Protected,
                store::Removal::RetiredAttempt => UnregisterOutcome::RetiredAttempt,
                store::Removal::Deleted => {
                    {
                        let mut forwarders = state_for_commit.active_forwarders.lock();
                        let mut registry = state_for_commit.registry.write();
                        if let Some(mut lease) = lease {
                            lease.clear_locked(&mut registry);
                        }
                        if let Some(part_ids) = registry.remove_crawl(&id_for_commit, None) {
                            for part_id in &part_ids {
                                if let Some(handle) = forwarders.remove(part_id) {
                                    handle.cancel();
                                }
                            }
                        }
                    }
                    state_for_commit.cancel_reconciler(&id_for_commit);
                    UnregisterOutcome::Deleted
                }
                store::Removal::Missing => {
                    if let Some(mut lease) = lease {
                        let mut registry = state_for_commit.registry.write();
                        lease.clear_locked(&mut registry);
                    }
                    state_for_commit
                        .remove_crawl_metadata(&id_for_commit, expected_for_commit.as_ref())
                }
            },
        )
        .await
        .map_err(|error| store_error(&error))
    }

    fn evict_forwarders_if_full(
        forwarders: &mut BTreeMap<RunId, Arc<ForwarderHandle>>,
        run_id: &RunId,
    ) {
        if forwarders.contains_key(run_id) || forwarders.len() < MAX_PARTITION_RUN_ENTRIES {
            return;
        }
        forwarders.retain(|_, existing| {
            !existing.is_finished() || existing.status().incomplete.is_some()
        });
        while forwarders.len() >= MAX_PARTITION_RUN_ENTRIES {
            let victim = forwarders
                .iter()
                .find(|(_, existing)| existing.is_finished())
                .map(|(k, _)| k.clone())
                .or_else(|| forwarders.keys().next().cloned());
            let Some(victim) = victim else {
                break;
            };
            forwarders.remove(&victim);
        }
    }

    fn attach_forwarder(
        self: &Arc<Self>,
        target: ForwarderTarget,
        peer: Arc<dyn GroupPeer>,
        context: &CallContext,
        purpose: &ForwarderFor,
    ) -> Option<(Arc<dyn PartitionRouter>, Arc<ForwarderHandle>)> {
        let run_id = target.local_run_id.clone();
        let prepared = prepare_forwarder(
            target,
            Arc::clone(self),
            peer,
            context.engine().task_starter().clone(),
            context.engine().clock(),
        );
        let router: Arc<dyn PartitionRouter> = Arc::clone(prepared.router()) as _;
        let handle = Arc::clone(prepared.handle());
        let register = matches!(
            purpose,
            ForwarderFor::StartResume(_) | ForwarderFor::StandaloneResume
        );
        let previous = {
            let mut forwarders = self.active_forwarders.lock();
            Self::evict_forwarders_if_full(&mut forwarders, &run_id);
            let clock = context.engine().clock();
            let now = clock.now();
            let mut registry = self.registry.write();
            match purpose {
                ForwarderFor::Start {
                    ticket,
                    max_replaceable_seq,
                } => {
                    let entry = registry.prepared.get_mut(&run_id)?;
                    if entry.admission != *ticket
                        || !matches!(
                            entry.phase,
                            StartPhase::Opening(OpeningState::Cancellable { cancelled: false })
                        )
                    {
                        return None;
                    }
                    if forwarders.get(&run_id).is_some_and(|previous| {
                        previous.blocks_start(ticket.as_ref(), now)
                            || previous.attached_seq() > *max_replaceable_seq
                    }) {
                        return None;
                    }
                    if let Some(ticket) = ticket.clone() {
                        prepared.handle().hold_start(ticket, clock);
                    } else {
                        entry.phase = StartPhase::Opening(OpeningState::UnheldLaunched);
                    }
                }
                ForwarderFor::StartResume(ticket) => {
                    if let Some(previous) = forwarders.get(&run_id) {
                        if let Some(ticket) = ticket
                            && let Some(MemberStart {
                                admission: Some(opening_ticket),
                                phase: StartPhase::Opening(OpeningState::Cancellable { cancelled }),
                                ..
                            }) = registry.prepared.get(&run_id)
                            && opening_ticket == ticket
                        {
                            prepared
                                .handle()
                                .inherit_opening_start(previous, ticket, *cancelled, now);
                        } else {
                            previous.clear_start_admission();
                        }
                    }
                }
                ForwarderFor::StandaloneResume => {
                    if let Some(previous) = forwarders.get(&run_id) {
                        previous.clear_start_admission();
                    }
                }
            }
            registry.forwarder_seq = registry.forwarder_seq.wrapping_add(1);
            handle.set_attached_seq(registry.forwarder_seq);
            drop(registry);
            forwarders.insert(run_id.clone(), Arc::clone(&handle))
        };
        let previous_exit = previous.map(|prev| prev.cancel_for_replacement());
        prepared.spawn(previous_exit);
        if register {
            self.runtime.register_router(run_id, Arc::clone(&router));
        }
        Some((router, handle))
    }

    async fn admit_forwarded(&self, run_id: &RunId, seeds: Vec<Seed>) -> Result<usize, CallError> {
        self.runtime.admit_forwarded(run_id, seeds).await
    }

    async fn hold_incoming_domains_if_live(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        match self.runtime.hold_incoming_domains(run_id, domains).await {
            Err(error) if error.code() == RUN_NOT_FOUND.name => Ok(()),
            outcome => outcome,
        }
    }

    async fn install_domain_handoff_if_live(
        &self,
        run_id: &RunId,
        snapshot: DomainHandoffSnapshot,
    ) -> Result<HandoffInstall, CallError> {
        match self.runtime.install_domain_handoff(run_id, snapshot).await {
            Ok(installed) => Ok(HandoffInstall::Installed(installed)),
            Err(error) if error.code() == RUN_NOT_FOUND.name => Ok(HandoffInstall::TargetNotLive),
            Err(error) => Err(error),
        }
    }

    async fn unfence_domain_if_live(
        &self,
        run_id: &RunId,
        domain_key: String,
        max_epoch: Option<u64>,
    ) -> Result<(), CallError> {
        match self
            .runtime
            .unfence_domains(run_id, vec![domain_key.clone()])
            .await
        {
            Ok(()) => {
                self.clear_held_incoming_epoch(run_id, &domain_key, max_epoch);
                Ok(())
            }
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                self.clear_held_incoming_epoch(run_id, &domain_key, max_epoch);
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn activate_installed_domain(
        &self,
        key: &ActivatedHandoffKey,
    ) -> Result<bool, CallError> {
        let run_id = &key.target_run_id;
        match self
            .runtime
            .activate_domain(run_id, key.domain_key.clone())
            .await
        {
            Ok(()) => {}
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                // A pause between install and activation leaves a durable
                // hold. Only an ended Run's verified offline install is safe.
                if !self.registry.read().offline_installs.contains(key) {
                    return Ok(false);
                }
            }
            Err(error) => return Err(error),
        }
        self.clear_held_incoming_epoch(run_id, &key.domain_key, Some(key.map_epoch));
        self.clear_draining_out_epoch(run_id, &key.domain_key, Some(key.map_epoch));
        Ok(true)
    }

    async fn clear_draining_out_if_live(
        &self,
        run_id: &RunId,
        domain_key: String,
        map_epoch: u64,
        preserve_held_incoming: bool,
    ) -> Result<(), CallError> {
        match self
            .runtime
            .clear_draining_out_domain(run_id, domain_key.clone(), preserve_held_incoming)
            .await
        {
            Ok(()) => {
                self.clear_draining_out_epoch(run_id, &domain_key, Some(map_epoch));
                Ok(())
            }
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                self.clear_draining_out_epoch(run_id, &domain_key, Some(map_epoch));
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn mark_draining_out_durable_if_live(
        &self,
        run_id: &RunId,
        domain_key: String,
        map_epoch: u64,
    ) -> Result<(), CallError> {
        match self
            .runtime
            .mark_draining_out_durable(run_id, domain_key.clone())
            .await
        {
            Ok(()) => {
                self.record_draining_out_epochs(run_id, map_epoch, [domain_key]);
                Ok(())
            }
            Err(error) if error.code() == RUN_NOT_FOUND.name => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn rollback_drained_domains_if_live(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
        map_epoch: u64,
    ) {
        if domains.is_empty() {
            return;
        }
        for domain in &domains {
            self.clear_draining_out_epoch(run_id, domain, Some(map_epoch));
        }
        if let Err(error) = self.runtime.rollback_drained_domains(run_id, domains).await
            && error.code() != RUN_NOT_FOUND.name
        {
            tracing::warn!(
                run_id = %run_id,
                %error,
                "failed rolling back draining_out fence on surviving live source"
            );
        }
    }

    async fn commit_drained_domain_if_live(
        &self,
        run_id: &RunId,
        domain_key: String,
        map_epoch: u64,
        preserve_held_incoming: bool,
    ) -> Result<(), CallError> {
        let result = if preserve_held_incoming {
            self.runtime
                .commit_drained_domain_preserving_held(run_id, domain_key.clone())
                .await
        } else {
            self.runtime
                .commit_drained_domain(run_id, domain_key.clone())
                .await
        };
        match result {
            Ok(()) => {
                self.clear_draining_out_epoch(run_id, &domain_key, Some(map_epoch));
                if !preserve_held_incoming {
                    self.clear_held_incoming_epoch(run_id, &domain_key, None);
                }
                Ok(())
            }
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                self.clear_draining_out_epoch(run_id, &domain_key, Some(map_epoch));
                if !preserve_held_incoming {
                    self.clear_held_incoming_epoch(run_id, &domain_key, None);
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    async fn fence_live_domains(&self, source_run_id: &RunId, domains: Vec<String>) {
        if self.runtime.is_live(source_run_id).await {
            let _ = self.runtime.fence_domains(source_run_id, domains).await;
        }
    }

    async fn wait_until_not_live(
        &self,
        run_id: &RunId,
        clock: &goodfetch_engine::clock::Clock,
        deadline: tokio::time::Instant,
    ) {
        while self.runtime.is_live(run_id).await {
            if clock.now() >= deadline {
                break;
            }
            clock.sleep(Duration::from_millis(15)).await;
        }
    }

    async fn drain_live_domains(
        &self,
        source_run_id: &RunId,
        domains: Vec<String>,
        clock: &Clock,
    ) -> Result<Option<(u64, Vec<DomainHandoffSnapshot>)>, CallError> {
        if !self.runtime.is_live(source_run_id).await {
            return Ok(None);
        }
        let run_epoch = self
            .runtime
            .live_run_epoch(source_run_id)
            .await
            .unwrap_or(1);
        match self
            .runtime
            .fence_and_drain_domains(source_run_id, domains)
            .await
        {
            Ok(snapshots) => Ok(Some((run_epoch, snapshots))),
            Err(error) if error.code() == RUN_NOT_FOUND.name => {
                for _ in 0..40_u32 {
                    if !self.runtime.is_live(source_run_id).await {
                        break;
                    }
                    clock.sleep(Duration::from_millis(5)).await;
                }
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    async fn flush_run_state(&self, run_id: &RunId) {
        let _ = self.runtime.flush_run_state(run_id).await;
    }

    async fn try_seal_and_list_domains(&self, run_id: &RunId) -> Result<Vec<String>, CallError> {
        if self.runtime.is_live(run_id).await {
            match self.runtime.seal_and_list_domains(run_id).await {
                Ok(domains) => return Ok(domains),
                Err(error) if error.code() == RUN_NOT_FOUND.name => {}
                Err(error) => return Err(error),
            }
        }
        let Some(folder) = self.resolve_run_folder(run_id).await else {
            if self.per_major().is_none() {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "{HOST_HANDLES_UNINITIALIZED} when listing domains for Partition `{run_id}`"
                    ),
                ));
            }
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("cannot resolve run folder for `{run_id}`"),
            ));
        };
        let run_file = folder.join(RUN_FILE);
        let per_major = self.per_major();
        let path_for_error = run_file.clone();
        self.run_blocking(move || try_distinct_domains_in_run_file(&run_file, per_major.as_deref()))
            .await
            .map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!(
                        "failed listing domains in `{}`: {error}",
                        path_for_error.display()
                    ),
                )
            })
    }

    async fn live_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        self.runtime.live_folder(run_id).await
    }

    async fn start_partition(
        &self,
        params: CrawlStartParams,
        initial_seeds: Vec<Seed>,
        options: PartitionStartOptions,
        context: CallContext,
    ) -> Result<RunStarted, CallError> {
        self.runtime
            .start_partition(params, initial_seeds, options, context)
            .await
    }

    fn sweep_expired_prepared(
        prepared: &mut BTreeMap<RunId, MemberStart>,
        now: tokio::time::Instant,
    ) {
        prepared.retain(|_, entry| match entry.phase {
            StartPhase::Prepared(_, deadline)
            | StartPhase::Waiting(deadline)
            | StartPhase::Released(deadline) => deadline > now,
            StartPhase::Opening(_) => true,
        });
    }

    fn sweep_expired_pending_partition_starts(
        pending: &mut BTreeMap<RunId, PendingPartitionStart>,
        now: tokio::time::Instant,
    ) {
        pending.retain(|_, entry| entry.expires_at > now);
    }

    fn record_pending_partition_starts(
        &self,
        record: &PartitionedCrawlRecord,
        local_member: Option<&str>,
    ) {
        let has_matching_slot = match local_member {
            Some(member) => record.map.slots.iter().any(|slot| slot.member == member),
            None => !record.map.slots.is_empty(),
        };
        if !has_matching_slot {
            return;
        }
        let now = self.monotonic_now();
        let expires_at = now + PENDING_PARTITION_START_TTL;
        let mut registry = self.registry.write();
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        for slot in &record.map.slots {
            if let Some(member) = local_member
                && slot.member != member
            {
                continue;
            }
            if !registry.pending_partition_starts.contains_key(&slot.run_id)
                && registry.pending_partition_starts.len() >= MAX_PARTITION_RUN_ENTRIES
            {
                let Some(victim) = registry
                    .pending_partition_starts
                    .iter()
                    .min_by(|(id_a, a), (id_b, b)| {
                        a.expires_at.cmp(&b.expires_at).then_with(|| id_a.cmp(id_b))
                    })
                    .map(|(run_id, _)| run_id.clone())
                else {
                    break;
                };
                registry.pending_partition_starts.remove(&victim);
            }
            registry.pending_partition_starts.insert(
                slot.run_id.clone(),
                PendingPartitionStart {
                    crawl_id: record.crawl_id.clone(),
                    member: slot.member.clone(),
                    expires_at,
                },
            );
        }
    }

    fn has_pending_partition_start(&self, run_id: &RunId, local_member: &str) -> bool {
        if self.registry.read().pending_partition_starts.is_empty() {
            return false;
        }
        let now = self.monotonic_now();
        let mut registry = self.registry.write();
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        registry
            .pending_partition_starts
            .get(run_id)
            .is_some_and(|entry| entry.member == local_member)
    }

    fn is_partition_opening_or_unregistering(&self, run_id: &RunId) -> bool {
        let registry = self.registry.read();
        if registry
            .prepared
            .get(run_id)
            .is_some_and(|entry| matches!(entry.phase, StartPhase::Opening(_)))
        {
            return true;
        }
        let Some(unregistering) = registry.unregistering.as_ref() else {
            return false;
        };
        if unregistering == run_id {
            return true;
        }
        registry
            .by_partition_run
            .get(run_id)
            .is_some_and(|(crawl_id, _)| crawl_id == unregistering)
    }

    // A folder read can race a complete open. Only replace the admitted
    // ticket observed before that read, never one published in the meantime.
    fn admitted_ticket(&self, id: &RunId) -> Option<StartTicket> {
        let registry = self.registry.read();
        let entry = registry.prepared.get(id)?;
        match entry.phase {
            StartPhase::Waiting(_) | StartPhase::Released(_) => entry.admission.clone(),
            StartPhase::Prepared(..) | StartPhase::Opening(_) => None,
        }
    }

    fn insert_prepared(
        &self,
        prepared: PreparedPartition,
        admission: Option<StartTicket>,
        previous: Option<&StartTicket>,
    ) -> Result<(), CallError> {
        let now = self.monotonic_now();
        let expires_at = now + PREPARED_TTL;
        let mut registry = self.registry.write();
        if registry.unregistering.as_ref() == Some(&prepared.crawl_id) {
            return Err(start_conflict(
                prepared.run_id,
                "Partitioned crawl is unregistering",
            ));
        }
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        if let Some(existing) = registry.prepared.get(&prepared.run_id) {
            // Retransmission never changes the seeds or extends the first deadline.
            if admission.is_some() && existing.admission == admission {
                return Ok(());
            }
            let replaceable = match existing.phase {
                StartPhase::Opening(_) => false,
                StartPhase::Prepared(..) => admission.is_none() && existing.admission.is_none(),
                StartPhase::Waiting(_) | StartPhase::Released(_) => {
                    previous.is_some() && existing.admission.as_ref() == previous
                }
            };
            if !replaceable {
                return Err(start_conflict(
                    prepared.run_id,
                    "Partition is already prepared",
                ));
            }
        } else if registry.prepared.len() >= MAX_PREPARED_ENTRIES {
            // Completed decisions must never occupy an active preparation's place.
            registry
                .prepared
                .retain(|_, entry| !matches!(entry.phase, StartPhase::Released(_)));
        }
        if !registry.prepared.contains_key(&prepared.run_id)
            && registry.prepared.len() >= MAX_PREPARED_ENTRIES
        {
            return Err(CallError::new(
                &RUN_BUSY,
                format!(
                    "Partition preparation queue is full ({MAX_PREPARED_ENTRIES} pending); retry once in-flight Partition starts complete"
                ),
                &RunDetails {
                    run_id: prepared.run_id,
                    path: None,
                },
            ));
        }
        registry.prepared.insert(
            prepared.run_id.clone(),
            MemberStart {
                crawl_id: prepared.crawl_id.clone(),
                admission,
                phase: StartPhase::Prepared(prepared, expires_at),
            },
        );
        Ok(())
    }

    fn release_start(&self, run_id: &RunId, ticket: &StartTicket) -> bool {
        let now = self.monotonic_now();
        let forwarders = self.active_forwarders.lock();
        let mut registry = self.registry.write();
        let Some(entry) = registry.prepared.get_mut(run_id) else {
            return false;
        };
        if entry.admission.as_ref() != Some(ticket) {
            return false;
        }
        match entry.phase {
            StartPhase::Released(deadline) => now < deadline,
            StartPhase::Waiting(_)
                if forwarders
                    .get(run_id)
                    .is_some_and(|handle| handle.release_start(ticket, now)) =>
            {
                entry.phase = StartPhase::Released(now + PREPARED_TTL);
                true
            }
            _ => false,
        }
    }

    fn take_prepared(
        &self,
        run_id: &RunId,
        token: Option<&str>,
    ) -> Option<(PreparedPartition, Option<StartTicket>, OpeningPartition)> {
        if self.registry.read().prepared.is_empty() {
            return None;
        }
        let now = self.monotonic_now();
        let mut registry = self.registry.write();
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        let CrawlRegistry {
            prepared,
            pending_partition_starts,
            unregistering,
            ..
        } = &mut *registry;
        let entry = prepared.get_mut(run_id)?;
        if unregistering.as_ref() == Some(&entry.crawl_id)
            || entry.admission.as_ref().map(|ticket| ticket.token.as_str()) != token
            || !matches!(entry.phase, StartPhase::Prepared(..))
        {
            return None;
        }
        let StartPhase::Prepared(prepared_part, _) = std::mem::replace(
            &mut entry.phase,
            StartPhase::Opening(OpeningState::Cancellable { cancelled: false }),
        ) else {
            unreachable!("invariant: the preparation is held under the registry write lock")
        };
        let admission = entry.admission.clone();
        pending_partition_starts.remove(run_id);
        Some((
            prepared_part,
            admission.clone(),
            OpeningPartition {
                registry: Arc::clone(&self.registry),
                active_forwarders: Arc::clone(&self.active_forwarders),
                run_id: run_id.clone(),
                ticket: admission,
                attached: None,
                inserted_held_domains: Vec::new(),
                settled: false,
            },
        ))
    }

    fn remove_prepared(&self, run_id: &RunId, ticket: Option<&StartTicket>) -> bool {
        {
            let registry = self.registry.read();
            if registry.prepared.is_empty() && registry.pending_partition_starts.is_empty() {
                return false;
            }
        }
        let now = self.monotonic_now();
        let forwarders = self.active_forwarders.lock();
        let mut registry = self.registry.write();
        Self::sweep_expired_prepared(&mut registry.prepared, now);
        Self::sweep_expired_pending_partition_starts(&mut registry.pending_partition_starts, now);
        match registry.prepared.get_mut(run_id) {
            Some(entry) if entry.admission.as_ref() != ticket => false,
            Some(entry) => match &mut entry.phase {
                StartPhase::Prepared(..) => {
                    registry.prepared.remove(run_id);
                    registry.pending_partition_starts.remove(run_id);
                    true
                }
                StartPhase::Opening(OpeningState::Cancellable { cancelled }) => {
                    if *cancelled {
                        return false;
                    }
                    *cancelled = true;
                    if let Some(ticket) = ticket
                        && let Some(handle) = forwarders.get(run_id)
                    {
                        let _ = handle.cancel_start(ticket);
                    }
                    registry.pending_partition_starts.remove(run_id);
                    true
                }
                StartPhase::Opening(OpeningState::UnheldLaunched) | StartPhase::Released(_) => {
                    false
                }
                StartPhase::Waiting(_) => {
                    if !ticket.is_some_and(|ticket| {
                        forwarders
                            .get(run_id)
                            .is_some_and(|handle| handle.cancel_start(ticket))
                    }) {
                        return false;
                    }
                    registry.prepared.remove(run_id);
                    registry.pending_partition_starts.remove(run_id);
                    true
                }
            },
            None if ticket.is_some() => false,
            None => registry.pending_partition_starts.remove(run_id).is_some(),
        }
    }

    fn domain_keys_for(
        &self,
        record: &PartitionedCrawlRecord,
        run_id: &RunId,
        settings: &Map<String, Value>,
    ) -> Arc<DomainKeys> {
        if let Some(map) = settings
            .get("crawl")
            .and_then(|c| c.get("domain_keys"))
            .and_then(Value::as_object)
        {
            let mut overrides = record.domain_keys.clone();
            for (host, key) in map {
                if let Some(key_str) = key.as_str() {
                    overrides.insert(host.clone(), key_str.to_owned());
                }
            }
            let resolved = Arc::new(DomainKeys::new(overrides));
            self.set_domain_keys(run_id.clone(), Arc::clone(&resolved));
            return resolved;
        }
        if let Some(cached) = self.registry.read().domain_keys.get(run_id).cloned() {
            return cached;
        }
        if !record.domain_keys.is_empty() {
            let resolved = Arc::new(DomainKeys::new(record.domain_keys.clone()));
            self.set_domain_keys(run_id.clone(), Arc::clone(&resolved));
            return resolved;
        }
        Arc::new(DomainKeys::default())
    }

    fn set_domain_keys(&self, run_id: RunId, domain_keys: Arc<DomainKeys>) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            domain_keys: map,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(map, by_partition_run, &run_id);
        map.insert(run_id, domain_keys);
    }

    fn set_run_folder(&self, run_id: RunId, folder: PathBuf) {
        let mut registry = self.registry.write();
        let CrawlRegistry {
            run_folders,
            by_partition_run,
            ..
        } = &mut *registry;
        CrawlRegistry::bound_partition_run_map(run_folders, by_partition_run, &run_id);
        run_folders.insert(run_id, folder);
    }

    fn run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        self.registry.read().run_folders.get(run_id).cloned()
    }

    fn per_major(&self) -> Option<PathBuf> {
        self.host
            .lock()
            .store
            .as_ref()
            .and_then(|store| store.path().parent())
            .map(Path::to_path_buf)
    }

    /// Resolves a Partition Run's folder authoritatively: live runtime folder,
    /// then cached authoritative folder, then `<per_major>/run-index.sqlite`
    /// (`SELECT location FROM runs WHERE run_id = ?1`), falling back (uncached)
    /// to `<per_major>/runs/<run_id>` (#4504).
    async fn resolve_run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        if let Some(folder) = self.live_folder(run_id).await {
            self.set_run_folder(run_id.clone(), folder.clone());
            return Some(folder);
        }
        if let Some(folder) = self.run_folder(run_id) {
            return Some(folder);
        }
        let per_major = self.per_major()?;
        let lookup_pm = per_major.clone();
        let lookup_id = run_id.clone();
        if let Some(indexed) = self
            .run_blocking(move || lookup_run_folder_in_index(&lookup_pm, &lookup_id))
            .await
        {
            self.set_run_folder(run_id.clone(), indexed.clone());
            return Some(indexed);
        }
        Some(per_major.join(RUNS).join(run_id.as_str()))
    }

    async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let blocking = self.host.lock().blocking.clone();
        match blocking {
            Some(threads) => threads.run(work).await,
            None => work(),
        }
    }

    fn all_known_crawls(&self) -> Vec<PartitionedCrawlRecord> {
        self.registry.read().known.values().cloned().collect()
    }

    fn local_partitions_for_member(&self, member: &str) -> Vec<(RunId, RunId, u32)> {
        let registry = self.registry.read();
        registry
            .by_partition_run
            .iter()
            .filter_map(|(part_run_id, (crawl_id, part_idx))| {
                let record = registry.known.get(crawl_id)?;
                let slot = record.map.slot(*part_idx)?;
                (slot.member == member).then(|| (crawl_id.clone(), part_run_id.clone(), *part_idx))
            })
            .collect()
    }

    fn get_start_params(&self, crawl_id: &RunId) -> Option<CrawlStartParams> {
        self.registry
            .read()
            .known
            .get(crawl_id)
            .and_then(|record| record.start_params.clone())
    }
}

fn store_error(error: &impl std::fmt::Display) -> CallError {
    CallError::protocol(ProtocolFailure::InternalError, error.to_string())
}

fn register_resume_context_observer(state: &Arc<State>) {
    let resume_state = Arc::downgrade(state);
    state
        .runtime
        .on_call_context(Arc::new(move |run_id, context| {
            let Some(resume_state) = resume_state.upgrade() else {
                return;
            };
            resume_state.remember_engine(context.engine());
            if let Some((record, partition_idx)) = resume_state.partition_of(run_id)
                && let Some(peer) = context.engine().group_peer()
            {
                let scoped = (context.operation().name == CRAWL_START.name)
                    .then(|| {
                        OPENING_START_SCOPE
                            .try_with(|scope| {
                                (scope.run_id == *run_id).then(|| {
                                    (
                                        scope.ticket.clone(),
                                        Arc::clone(&scope.domain_keys),
                                        scope.durability,
                                        scope.run_folder.clone(),
                                    )
                                })
                            })
                            .ok()
                            .flatten()
                    })
                    .flatten();
                let (purpose, domain_keys, durability, run_folder) = match scoped {
                    Some((ticket, dk, dur, folder)) => {
                        (ForwarderFor::StartResume(ticket), dk, dur, folder)
                    }
                    None => (
                        ForwarderFor::StandaloneResume,
                        resume_state.domain_keys_for(&record, run_id, &Map::new()),
                        // A concurrent refused request can update the guard's cache.
                        // Only the accepted resume can change the stored budget.
                        ForwardDurabilityPolicy {
                            report_domain_bytes: ForwardDurabilityPolicy::for_record(&record)
                                .report_domain_bytes,
                            ..resume_state.durability_policy_for(&record, run_id, &Map::new())
                        },
                        resume_state.run_folder(run_id).or_else(|| {
                            resume_state
                                .per_major()
                                .map(|pm| pm.join(RUNS).join(run_id.as_str()))
                        }),
                    ),
                };
                let map_handle = resume_state.live_map_handle(&record.crawl_id, record.map);
                let _router = resume_state.attach_forwarder(
                    ForwarderTarget {
                        crawl_id: record.crawl_id,
                        local_partition: partition_idx,
                        local_run_id: run_id.clone(),
                        map: map_handle,
                        domain_keys,
                        run_folder,
                        durability,
                        delivery_deadline: DEFAULT_FORWARD_DELIVERY_DEADLINE,
                    },
                    peer,
                    context,
                    &purpose,
                );
            }
        }));
}

/// What Foxhound's Partitioned crawl crate adds to the engine (ADRs 0054,
/// 0087 and 0088).
pub fn contribution(runtime: CrawlRuntime) -> Contribution {
    contribution_for_state(&Arc::new(State::new(runtime)))
}

fn contribution_for_state(state: &Arc<State>) -> Contribution {
    register_resume_context_observer(state);
    let contribution = Contribution::new("goodfetch-partitioned-crawl")
        .with_user_store(&STORE)
        .with_run_state_tables(RUN_STATE_TABLES)
        .with_limit_scope_reader(Arc::new(read_partition_limit_scopes))
        .with_peer_extension(PEER_REGISTER, Arc::new(RegisterHandler(Arc::clone(state))))
        .with_peer_extension(
            PEER_UNREGISTER,
            Arc::new(UnregisterHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_PREPARE_MEMBER,
            Arc::new(PrepareMemberHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_RELEASE_MEMBER,
            Arc::new(ReleaseMemberHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_UNPREPARE_MEMBER,
            Arc::new(UnprepareMemberHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_FORWARD_LINKS,
            Arc::new(ForwardLinksHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_READ_RECORDS,
            Arc::new(ReadRecordsHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_PUBLISH_MAP,
            Arc::new(PublishMapHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_DRAIN_DOMAINS,
            Arc::new(DrainDomainsHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_HANDOFF_DOMAIN,
            Arc::new(HandoffDomainHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_ACTIVATE_DOMAIN,
            Arc::new(ActivateDomainHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_REMOVE_MEMBER_MAP,
            Arc::new(RemoveMemberMapHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_LIST_DOMAINS,
            Arc::new(ListDomainsHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_ARCHIVE_PARTITION,
            Arc::new(ArchivePartitionHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_REROUTE_ADOPTED_DOMAIN,
            Arc::new(RerouteAdoptedDomainHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_RESOLVE_FORWARD_OWNER,
            Arc::new(ResolveForwardOwnerHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_REPORT_INCOMPLETE_FORWARD,
            Arc::new(ReportIncompleteForwardHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            crate::handoff::PEER_FORWARD_RECOVERED,
            Arc::new(handoff::ForwardRecoveredHandler(Arc::clone(state))),
        )
        .with_peer_extension(
            PEER_FORWARD_STATUS,
            Arc::new(ForwardStatusHandler(Arc::clone(state))),
        )
        .with_group_membership_hook(Arc::new(PartitionMembershipHook(Arc::clone(state))))
        .with_run_adopt_hook(Arc::new(PartitionAdoptHook));
    with_partition_guards(contribution, state)
}

fn with_partition_guards(contribution: Contribution, state: &Arc<State>) -> Contribution {
    let ownership = Arc::clone(state);
    let prepare = move || {
        (!ownership.hydrated.initialized()).then(|| {
            let ownership = Arc::clone(&ownership);
            async move { ownership.hydrate().await }
        })
    };
    contribution
        .with_operation_guard(
            &[CRAWL_START.name],
            build_crawl_start_guard(Arc::clone(state)),
            prepare.clone(),
        )
        .with_operation_guard(
            PARTITIONED_RUN_OPS,
            build_run_ops_guard(Arc::clone(state)),
            prepare,
        )
}

fn build_crawl_start_guard(crawl_start_state: Arc<State>) -> Guard {
    Arc::new(move |_op, _params, typed, context| {
        if let Some(answer) = crawl_start_state.guard_startup(context) {
            return Some(answer);
        }
        let mut params = typed.get::<CrawlStartParams>()?.clone();
        let marker = params.settings.remove(PARTITION_MEMBER_START_MARKER);
        let expect_prepared_marker = marker.is_some();

        // Case A: Prepared Partition member start triggered by coordinator.
        if let Some(id_str) = params.run_id.as_deref()
            && let Ok(parsed_id) = RunId::parse(id_str)
        {
            if let Some((prepared, ticket, opening)) =
                crawl_start_state.take_prepared(&parsed_id, marker.as_ref().and_then(Value::as_str))
            {
                let state = Arc::clone(&crawl_start_state);
                let context = context.clone();
                return Some(Box::pin(async move {
                    let started = Box::pin(start_prepared_partition(
                        state,
                        prepared,
                        ticket,
                        opening,
                        params,
                        context.clone(),
                    ))
                    .await?;
                    Answered::encode(&context, &started)
                }));
            }
            if crawl_start_state.is_partition_opening_or_unregistering(&parsed_id) {
                return Some(Box::pin(std::future::ready(Err(start_conflict(
                    parsed_id,
                    "Partition start is in progress",
                )))));
            }
            if expect_prepared_marker
                || context.engine().group_peer().is_some_and(|peer| {
                    crawl_start_state.has_pending_partition_start(&parsed_id, peer.member_name())
                })
            {
                return Some(Box::pin(async move {
                    Err(CallError::new(
                        &RUN_BUSY,
                        format!(
                            "Partition `{parsed_id}` preparation is missing or expired; retry the Partitioned crawl start"
                        ),
                        &RunDetails {
                            run_id: parsed_id,
                            path: None,
                        },
                    ))
                }));
            }
        } else if expect_prepared_marker {
            return Some(Box::pin(async move {
                Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "Partition member start marker requires a valid Partition `run_id`",
                ))
            }));
        }

        // Case B: User requested `partitions > 1` or `"auto"`.
        if params.partitions.is_some_and(Partitions::is_multi) {
            let state = Arc::clone(&crawl_start_state);
            let context = context.clone();
            return Some(Box::pin(async move {
                let started = start_partitioned_crawl(state, params, context.clone()).await?;
                Answered::encode(&context, &started)
            }));
        }

        None
    })
}

fn build_run_ops_guard(run_ops_state: Arc<State>) -> Guard {
    Arc::new(move |op, _params, typed, context| {
        if let Some(answer) = run_ops_state.guard_startup(context) {
            return Some(answer);
        }

        // On `run.resume` for an individual Partition Run, reject while a
        // prepared `crawl.start` is opening the same Run ID; otherwise cache
        // any explicit `domain_keys` / `durability` overrides from
        // `RunResumeParams` and let `register_resume_context_observer` spawn
        // the Partition's forwarder once when the resume driver runs (#4478).
        if op.name == "run.resume"
            && let Some(params) = typed.get::<RunResumeParams>()
        {
            if run_ops_state.is_partition_opening_or_unregistering(&params.run_id) {
                let run_id = params.run_id.clone();
                return Some(Box::pin(std::future::ready(Err(start_conflict(
                    run_id,
                    "Partition start is in progress",
                )))));
            }
            if let Some((record, _partition_idx)) = run_ops_state.partition_of(&params.run_id) {
                let _ = run_ops_state.domain_keys_for(&record, &params.run_id, &params.settings);
                let _ =
                    run_ops_state.durability_policy_for(&record, &params.run_id, &params.settings);
                return None;
            }
        }

        // Check if this call targets a Partitioned crawl ID.
        let crawl_id = extract_run_id_from_typed(op, typed)?;
        let record = run_ops_state.get_known(&crawl_id)?;
        dispatch_partitioned_run_op(
            op,
            typed,
            Arc::clone(&run_ops_state),
            record,
            context.clone(),
        )
    })
}

fn dispatch_partitioned_run_op(
    op: &'static Operation,
    typed: goodfetch_engine::ReadParams<'_>,
    state: Arc<State>,
    record: PartitionedCrawlRecord,
    context: CallContext,
) -> Option<goodfetch_engine::GuardAnswer> {
    match op.name {
        name if name == RUN_REPORT.name => Some(Box::pin(async move {
            let report = handle_report(&state, &record, &context).await?;
            Answered::encode(&context, &report)
        })),
        name if name == RUN_USAGE.name => Some(Box::pin(async move {
            let usage = handle_usage(&record, &context).await?;
            Answered::encode(&context, &usage)
        })),
        name if name == RUN_PROGRESS_READ.name => Some(Box::pin(async move {
            let progress = handle_progress(&state, &record, &context).await?;
            Answered::encode(&context, &progress)
        })),
        name if name == RUN_STOP.name => {
            let params = typed.get::<RunStopParams>()?.clone();
            Some(Box::pin(async move {
                state.cancel_reconciler(&record.crawl_id);
                state.cancel_forwarders_for_crawl(&record);
                let report = handle_stop(&record, params, &context).await?;
                Answered::encode(&context, &report)
            }))
        }
        name if name == RUN_PAUSE.name => Some(Box::pin(async move {
            state.cancel_reconciler(&record.crawl_id);
            let report = handle_fanout_report(&record, RUN_PAUSE.name, &context).await?;
            Answered::encode(&context, &report)
        })),
        name if name == RUN_ABORT.name => {
            let params = typed.get::<RunAbortParams>()?.clone();
            Some(Box::pin(async move {
                state.cancel_reconciler(&record.crawl_id);
                state.cancel_forwarders_for_crawl(&record);
                let report = handle_abort(&record, params, &context).await?;
                Answered::encode(&context, &report)
            }))
        }
        name if name == RUN_CHECKPOINT.name => {
            let params = typed.get::<RunCheckpointParams>()?.clone();
            Some(Box::pin(async move {
                let checkpoint = handle_checkpoint(&record, params, &context).await?;
                Answered::encode(&context, &checkpoint)
            }))
        }
        "run.resume" => {
            let params = typed.get::<RunResumeParams>()?.clone();
            Some(Box::pin(async move {
                let started = handle_resume(&state, &record, params, &context).await?;
                Answered::encode(&context, &started)
            }))
        }
        name if name == RUN_RECORDS.name => {
            let params = typed.get::<RunRecordsParams>()?.clone();
            Some(Box::pin(async move {
                let read = handle_records(&record, params, &context).await?;
                Answered::encode(&context, &read)
            }))
        }
        name if name == DATASET_PAGE.name => {
            let params = typed.get::<DatasetPageParams>()?.clone();
            Some(Box::pin(async move {
                let page = handle_dataset_page(&record, params, &context).await?;
                Answered::encode(&context, &page)
            }))
        }
        name if name == DATASET_LIST.name => Some(Box::pin(async move {
            let list = handle_dataset_list(&record, &context).await?;
            Answered::encode(&context, &list)
        })),
        _ => None,
    }
}

fn extract_run_id_from_typed(
    op: &'static Operation,
    typed: goodfetch_engine::ReadParams<'_>,
) -> Option<RunId> {
    match op.name {
        name if name == RUN_REPORT.name || name == RUN_USAGE.name || name == RUN_PAUSE.name => {
            typed.get::<RunParams>().map(|p| p.run_id.clone())
        }
        name if name == RUN_PROGRESS_READ.name => {
            typed.get::<RunProgressParams>().map(|p| p.run_id.clone())
        }
        name if name == RUN_STOP.name => typed.get::<RunStopParams>().map(|p| p.run_id.clone()),
        name if name == RUN_ABORT.name => typed.get::<RunAbortParams>().map(|p| p.run_id.clone()),
        name if name == RUN_CHECKPOINT.name => {
            typed.get::<RunCheckpointParams>().map(|p| p.run_id.clone())
        }
        "run.resume" => typed.get::<RunResumeParams>().map(|p| p.run_id.clone()),
        name if name == RUN_RECORDS.name => {
            typed.get::<RunRecordsParams>().map(|p| p.run_id.clone())
        }
        name if name == DATASET_PAGE.name => {
            typed.get::<DatasetPageParams>().map(|p| p.run_id.clone())
        }
        name if name == DATASET_LIST.name => {
            typed.get::<DatasetListParams>().map(|p| p.run_id.clone())
        }
        _ => None,
    }
}

struct RegisterHandler(Arc<State>);

impl PeerExtensionHandler for RegisterHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let record: PartitionedCrawlRecord =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.register` payload: {error}"),
                    )
                })?;
            if record
                .forwarding_settlements
                .iter()
                .any(|worker| worker.deferred.is_some())
            {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "a registration cannot supply a deferred forwarding outcome",
                ));
            }
            state.hydrate().await?;
            let local_member = state.peer().map(|peer| peer.member_name().to_owned());
            let (existed, _merged) = state
                .commit_registration(record, local_member, false)
                .await?;
            Ok(json!({ "ok": true, "existed": existed }))
        })
    }
}

struct UnregisterHandler(Arc<State>);

impl PeerExtensionHandler for UnregisterHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: UnregisterCrawlRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.unregister` payload: {error}"),
                )
            })?;
            let guard =
                FailedStartGuard::from_wire(req.expected_created_at, req.expected_start_token);
            state.hydrate().await?;
            let removed = state
                .unregister(&req.crawl_id, guard.as_ref())
                .await?
                .deleted();
            Ok(json!({ "ok": true, "removed": removed }))
        })
    }
}

struct PrepareMemberHandler(Arc<State>);

impl PeerExtensionHandler for PrepareMemberHandler {
    fn handle(&self, sender: String, epoch: LeadEpoch, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let request: PrepareMemberRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid `partition.prepare_member` payload: {error}"),
                    )
                })?;
            let mut answer = json!({ "ok": true, PREPARED_MARKER_CAPABILITY: true });
            let ticket = request.admission.map(|token| {
                answer["admission"] = json!(true);
                StartTicket {
                    sender,
                    epoch,
                    token,
                }
            });
            let id = &request.prepared.run_id;
            let previous = state.admitted_ticket(id);
            if let Some(path) = state.live_folder(id).await {
                if ticket.is_some()
                    && state
                        .registry
                        .read()
                        .prepared
                        .get(id)
                        .is_some_and(|entry| entry.admission == ticket)
                {
                    return Ok(answer);
                }
                return Err(partition_in_use(id, &path));
            }
            state.insert_prepared(request.prepared, ticket, previous.as_ref())?;
            Ok(answer)
        })
    }
}

fn start_conflict(run_id: RunId, reason: &'static str) -> CallError {
    CallError::new(&RUN_BUSY, reason, &RunDetails { run_id, path: None })
}

fn partition_in_use(run_id: &RunId, path: &Path) -> CallError {
    CallError::new(
        &RUN_IN_USE,
        format!("Partition `{run_id}` is already running"),
        &RunDetails {
            run_id: run_id.clone(),
            path: Some(path.display().to_string()),
        },
    )
}

struct ReleaseMemberHandler(Arc<State>);

impl PeerExtensionHandler for ReleaseMemberHandler {
    fn handle(&self, sender: String, epoch: LeadEpoch, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let request: ReleaseMemberRequest =
                serde_json::from_value(payload).map_err(|error| {
                    CallError::protocol(
                        ProtocolFailure::InvalidParams,
                        format!("invalid partition release: {error}"),
                    )
                })?;
            let ticket = StartTicket {
                sender,
                epoch,
                token: request.admission,
            };
            if state.release_start(&request.run_id, &ticket) {
                return Ok(json!({"ok": true}));
            }
            Err(start_conflict(
                request.run_id,
                "Partition start is no longer waiting for this coordinator",
            ))
        })
    }
}

struct UnprepareMemberHandler(Arc<State>);

impl PeerExtensionHandler for UnprepareMemberHandler {
    fn handle(&self, sender: String, epoch: LeadEpoch, payload: Value) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: UnprepareMemberRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.unprepare_member` payload: {error}"),
                )
            })?;
            let ticket = req.admission.map(|token| StartTicket {
                sender,
                epoch,
                token,
            });
            let removed = state.remove_prepared(&req.run_id, ticket.as_ref());
            Ok(json!({ "ok": true, "removed": removed }))
        })
    }
}

struct ForwardLinksHandler(Arc<State>);

async fn reroute_forwarded_links(
    state: &State,
    req: &ForwardLinksRequest,
    current_record: Option<&PartitionedCrawlRecord>,
    reroute: BTreeMap<u32, Vec<ForwardedLink>>,
) -> Result<usize, CallError> {
    if reroute.is_empty() {
        return Ok(0);
    }
    let Some(record) = current_record else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "cannot reroute forwarded links without a known Partitioned crawl record",
        ));
    };
    let Some(peer) = state.peer() else {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            format!(
                "{HOST_HANDLES_UNINITIALIZED} when rerouting forwarded links for `{}`",
                req.target_run_id
            ),
        ));
    };
    let from_member = peer.member_name().to_owned();
    let mut rerouted = 0_usize;
    for (next_partition, links) in reroute {
        let Some(target_slot) = record.map.slot(next_partition) else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!(
                    "cannot reroute {} forwarded link(s): target Partition {next_partition} missing from map epoch {}",
                    links.len(),
                    record.map.map_epoch
                ),
            ));
        };
        for link in &links {
            trace_reroute_forward(
                &link.domain_key,
                &from_member,
                &target_slot.member,
                req.partition_map_epoch,
                record.map.map_epoch,
            );
        }
        let count = links.len();
        let reroute_req = ForwardLinksRequest {
            partitioned_crawl_id: req.partitioned_crawl_id.clone(),
            target_partition: target_slot.partition,
            target_run_id: target_slot.run_id.clone(),
            sender_partition: req.target_partition,
            sender_run_epoch: req.sender_run_epoch,
            partition_map_epoch: record.map.map_epoch,
            credits_requested: u32::try_from(count).unwrap_or(16),
            links,
        };
        let payload =
            serde_json::to_value(&reroute_req).expect("invariant: ForwardLinksRequest encodes");
        peer.call_member_extension(
            target_slot.member.clone(),
            target_slot.peer_address.clone(),
            PEER_FORWARD_LINKS.to_owned(),
            payload,
        )
        .await?;
        rerouted += count;
    }
    Ok(rerouted)
}

impl PeerExtensionHandler for ForwardLinksHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ForwardLinksRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.forward_links` payload: {error}"),
                )
            })?;
            if req.sender_run_epoch == 0 {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "forwarded link batch must carry a positive `sender_run_epoch`",
                ));
            }
            state.hydrate().await?;
            let current_record = state.get_known(&req.partitioned_crawl_id);
            let current_map_epoch = current_record
                .as_ref()
                .map_or(req.partition_map_epoch, |r| r.map.map_epoch);

            let (local_links, reroute) = if let Some(record) = &current_record {
                classify_incoming(&record.map, req.target_partition, req.links.clone())
            } else {
                (req.links.clone(), BTreeMap::new())
            };

            let seeds: Vec<Seed> = local_links
                .into_iter()
                .map(ForwardedLink::into_seed)
                .collect();
            let accepted = if seeds.is_empty() {
                0
            } else {
                state.admit_forwarded(&req.target_run_id, seeds).await?
            };
            let rerouted =
                reroute_forwarded_links(&state, &req, current_record.as_ref(), reroute).await?;
            let resp = ForwardLinksResponse {
                accepted,
                rerouted,
                credits_granted: req.credits_requested.max(16),
                current_map_epoch,
            };
            Ok(serde_json::to_value(resp).expect("invariant: ForwardLinksResponse encodes"))
        })
    }
}

struct ReadRecordsHandler(Arc<State>);

impl PeerExtensionHandler for ReadRecordsHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let req: ReadRecordsRequest = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.read_records` payload: {error}"),
                )
            })?;
            let Some(folder) = state.resolve_run_folder(&req.run_id).await else {
                if state.per_major().is_none() {
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!(
                            "{HOST_HANDLES_UNINITIALIZED} when reading records for Partition `{}`",
                            req.run_id
                        ),
                    ));
                }
                return Ok(serde_json::to_value(ReadRecordsResponse {
                    records: Vec::new(),
                })
                .expect("invariant: ReadRecordsResponse encodes"));
            };
            let db_path = folder.join(RUN_FILE);
            let per_major = state.per_major();
            let read_work = move || {
                read_partition_dataset_records_offline(
                    &db_path,
                    per_major.as_deref(),
                    &req.dataset,
                    req.after,
                    req.through,
                    req.wall,
                )
            };
            let result = state.run_blocking(read_work).await;
            let records = result.map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("reading Partition records failed: {error}"),
                )
            })?;
            Ok(serde_json::to_value(ReadRecordsResponse { records })
                .expect("invariant: ReadRecordsResponse encodes"))
        })
    }
}

fn build_partition_start_options(
    prepared: &PreparedPartition,
    router: Arc<dyn PartitionRouter>,
) -> PartitionStartOptions {
    let crawl_id = prepared.crawl_id.clone();
    let partition = prepared.partition;
    let map = prepared.map.clone();
    PartitionStartOptions {
        extra_limit_scopes: vec![LimitScope {
            kind: PARTITIONED_CRAWL.to_owned(),
            id: prepared.crawl_id.as_str().to_owned(),
        }],
        router,
        membership_writer: Some(Box::new(move |connection| {
            write_partition_membership(connection, &crawl_id, partition, &map)
        })),
        allow_empty_seeds: true,
        initial_held_domains: prepared.initial_held_domains.clone(),
    }
}

async fn attach_opening_forwarder(
    state: &Arc<State>,
    prepared: &PreparedPartition,
    admission: Option<StartTicket>,
    domain_keys: &Arc<DomainKeys>,
    durability: ForwardDurabilityPolicy,
    run_folder: Option<PathBuf>,
    context: &CallContext,
) -> Result<(Arc<dyn PartitionRouter>, Arc<ForwarderHandle>), CallError> {
    let peer = context.engine().group_peer().ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            "Partition member start invoked on an engine outside a Daemon group",
        )
    })?;
    // Snapshot `forwarder_seq` BEFORE checking both `live_folder` and
    // `context.runs().live` so any concurrent standalone `run.resume` that
    // attaches between this check and `attach_forwarder` refuses displacement.
    let seq_before_live = state.forwarder_seq();
    if let Some(path) = state.live_folder(&prepared.run_id).await {
        return Err(partition_in_use(&prepared.run_id, &path));
    }
    if let Ok(live) = context.runs().live(prepared.run_id.clone()).await {
        return Err(partition_in_use(&prepared.run_id, live.identity.folder()));
    }
    let map_handle = state.live_map_handle(&prepared.crawl_id, prepared.map.clone());
    let purpose = ForwarderFor::Start {
        ticket: admission,
        max_replaceable_seq: seq_before_live,
    };
    state
        .attach_forwarder(
            ForwarderTarget {
                crawl_id: prepared.crawl_id.clone(),
                local_partition: prepared.partition,
                local_run_id: prepared.run_id.clone(),
                map: map_handle,
                domain_keys: Arc::clone(domain_keys),
                run_folder,
                durability,
                delivery_deadline: DEFAULT_FORWARD_DELIVERY_DEADLINE,
            },
            peer,
            context,
            &purpose,
        )
        .ok_or_else(|| start_conflict(prepared.run_id.clone(), "Partition start already admitted"))
}

/// Starts one prepared Partition Run on the local Group member.
async fn start_prepared_partition(
    state: Arc<State>,
    prepared: PreparedPartition,
    admission: Option<StartTicket>,
    mut opening: OpeningPartition,
    params: CrawlStartParams,
    context: CallContext,
) -> Result<RunStarted, CallError> {
    // The reservation excludes a second opener until the Engine owns this
    // Run. Check again in case a writer appeared after preparation.
    if let Some(path) = state.live_folder(&prepared.run_id).await {
        return Err(partition_in_use(&prepared.run_id, &path));
    }
    state.remember_engine(context.engine());
    let resolved_settings = open_run_settings(
        Product::Foxhound,
        &params.settings,
        params.project.clone(),
        &context,
    )
    .await?;
    let domain_keys = Arc::new(DomainKeys::of(resolved_settings.resolved()));
    let durability = ForwardDurabilityPolicy::from_resolved(resolved_settings.resolved());
    let run_folder = context.runs().folder(prepared.run_id.clone()).await.ok();
    let (router, attached_handle) = attach_opening_forwarder(
        &state,
        &prepared,
        admission.clone(),
        &domain_keys,
        durability,
        run_folder.clone(),
        &context,
    )
    .await?;
    opening.record_attached(&attached_handle);
    let part_run_id = prepared.run_id.clone();
    let inserted_held_domains = if prepared.initial_held_domains.is_empty() {
        Vec::new()
    } else {
        state.record_held_incoming_fences(
            &part_run_id,
            prepared.map.map_epoch,
            prepared
                .initial_held_domains
                .iter()
                .cloned()
                .map(|domain| (domain, None)),
            false,
        )
    };
    opening.record_inserted_held_domains(inserted_held_domains);
    let options = build_partition_start_options(&prepared, router);
    let scope = OpeningStartScope {
        run_id: part_run_id.clone(),
        ticket: admission.clone(),
        domain_keys: Arc::clone(&domain_keys),
        durability,
        run_folder: run_folder.clone(),
    };
    let started = match OPENING_START_SCOPE
        .scope(
            scope,
            state.start_partition(params, prepared.initial_seeds, options, context.clone()),
        )
        .await
    {
        Ok(started) => started,
        Err(error) => {
            state.cleanup_failed_partition_start(
                &part_run_id,
                &attached_handle,
                admission.as_ref(),
                opening.inserted_held_domains(),
            );
            return Err(error);
        }
    };
    if started.started_as == StartedAs::Ended {
        state.prune_ended_start_forwarder(&part_run_id, &attached_handle, admission.as_ref());
        opening.finish_ended();
    } else if !opening.admitted(context.engine().clock().now()) {
        return Err(start_conflict(
            part_run_id,
            "Partition preparation was cancelled while opening",
        ));
    }
    state.set_domain_keys(part_run_id.clone(), domain_keys);
    state.set_durability_policy(part_run_id.clone(), durability);
    let actual_folder = if started.started_as == StartedAs::Ended {
        run_folder
    } else {
        state.live_folder(&part_run_id).await.or(run_folder)
    };
    if let Some(folder) = actual_folder {
        state.set_run_folder(part_run_id, folder);
    }
    Ok(started)
}

/// Orchestrates a multi-Partition `crawl.start` across distinct Group members
/// (ADRs 0054, 0056 and 0095).
async fn start_partitioned_crawl(
    state: Arc<State>,
    params: CrawlStartParams,
    context: CallContext,
) -> Result<CrawlStarted, CallError> {
    state.remember_engine(context.engine());
    let requested_run_id = run_id(params.run_id.as_deref())?;
    if let Some(Some(millis)) = params.timeout {
        let _ = Deadline::argument(&TIMEOUT_RUN, millis)?;
    }
    let peer = context.engine().group_peer();

    let resolved = open_run_settings(
        Product::Foxhound,
        &params.settings,
        params.project.clone(),
        &context,
    )
    .await?;
    let session_source: Option<SessionSource> = resolved
        .resolved()
        .effective(&SESSION_SOURCE)
        .and_then(|entry| serde_json::from_value::<SessionSource>(entry.value.clone()).ok());
    let has_proxy = resolved
        .resolved()
        .effective(&PROXY_SERVER)
        .is_some_and(|entry| !entry.value.is_null())
        || resolved
            .resolved()
            .effective(&PROXY_PROVIDER)
            .is_some_and(|entry| !entry.value.is_null());

    let check = PartitionedStartCheck {
        partitions: params.partitions,
        session_source: session_source.clone(),
        client_browser: false,
        machine_bound_import: false,
        has_proxy,
        browser_host_served: false,
    };

    // Fast refusal for `partitions_need_group` before touching placement.
    let Some(peer) = peer else {
        let _ = validate_and_select(&check, false, Vec::new(), requested_run_id.as_ref())?;
        unreachable!("invariant: multi-partition outside a group is refused");
    };

    // Fast ADR 0056 refusal (`session_bound_to_machine` / `browser_borrowed`).
    check_session_source_for_partitions(&check, requested_run_id.as_ref())?;

    let placement_req = PlacementRequest {
        receiving_member: peer.member_name().to_owned(),
        session_source,
        ..PlacementRequest::default()
    };
    let eligible = peer.eligible_members(placement_req).await?;
    let ValidatedPartitions::Partitioned(chosen_members) =
        validate_and_select(&check, true, eligible, requested_run_id.as_ref())?
    else {
        unreachable!("invariant: multi-partition check only called when is_multi()");
    };

    let now = context.engine().clock().wall();
    let auto_generated_id = requested_run_id.is_none();
    let crawl_id = requested_run_id.unwrap_or_else(|| state.next_crawl_id(&context));

    // Register crawl-level Limits in the Usage ledger under the
    // `partitioned_crawl` Limit scope (ADR 0041, 0054, 0095).
    if !params.limits.is_empty() {
        give_scoped_limits(
            LimitScope {
                kind: PARTITIONED_CRAWL.to_owned(),
                id: crawl_id.as_str().to_owned(),
            },
            params.limits.clone(),
            &context,
        )
        .await?;
    }

    let mut slots = Vec::with_capacity(chosen_members.len());
    for (idx, member) in chosen_members.into_iter().enumerate() {
        let part_idx = u32::try_from(idx).expect("invariant: partition index fits u32");
        let part_run_id = RunId::parse(&format!("{}-p{part_idx}", crawl_id.as_str()))
            .unwrap_or_else(|_| state.next_crawl_id(&context));
        slots.push(PartitionSlot {
            partition: part_idx,
            member: member.member,
            run_id: part_run_id,
            peer_address: member.peer_address,
        });
    }

    let map = PartitionMap::new(1, slots);
    let started_partitions = register_and_launch_partitioned_crawl(
        &state,
        &peer,
        &crawl_id,
        &map,
        &params,
        resolved.resolved(),
        epoch_millis(now),
        auto_generated_id,
        &context,
    )
    .await?;

    Ok(CrawlStarted {
        started: RunStarted {
            run_id: crawl_id,
            started_as: StartedAs::New,
            lifecycle: Lifecycle::Running,
            needs: Product::Foxhound,
        },
        seeds: Vec::new(),
        partitions: started_partitions,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "cohesively groups register + launch + failed-start rollback inputs from start_partitioned_crawl"
)]
async fn register_and_launch_partitioned_crawl(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    map: &PartitionMap,
    params: &CrawlStartParams,
    resolved: &goodfetch_engine::settings::Resolved,
    created_at: i64,
    auto_generated_id: bool,
    context: &CallContext,
) -> Result<Vec<StartedPartition>, CallError> {
    let domain_keys = DomainKeys::of(resolved);
    let initial_domains = collect_initial_seed_domains(params, map, &domain_keys);
    let mut registration = RegistrationStatus {
        existed_before: state.get_known(crawl_id).is_some(),
        older_lead_uncertain: false,
        needs_rollback: false,
    };
    let token = state.next_start_token(context);
    let record = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map.clone(),
        created_at,
        start_token: Some(token.clone()),
        domain_keys: domain_keys.overrides().clone(),
        report_domain_bytes: Some(
            ForwardDurabilityPolicy::from_resolved(resolved).report_domain_bytes,
        ),
        start_params: Some(params.clone()),
        known_domains: initial_domains.clone(),
        departed: Vec::new(),
        incomplete_forwards: Vec::new(),
        forwarding_settlements: Vec::new(),
        report_budget_revision: 0,
    };
    if let Err(error) =
        register_partitioned_record(state, peer, &record, !auto_generated_id, &mut registration)
            .await
    {
        if registration.needs_rollback && !registration.older_lead_uncertain {
            unregister_failed_start(state, peer, &record).await;
        }
        return Err(error);
    }
    state.record_domains(crawl_id, initial_domains);
    let seeds_by_partition = distribute_initial_seeds(params, map, &domain_keys);
    match launch_partitions(
        peer,
        crawl_id,
        map,
        params,
        seeds_by_partition,
        &token,
        auto_generated_id && !registration.existed_before,
    )
    .await
    {
        Ok(started) => Ok(started),
        Err(LaunchFailure::Rejected(error)) => {
            if !registration.older_lead_uncertain {
                unregister_failed_start(state, peer, &record).await;
            }
            Err(error)
        }
        Err(LaunchFailure::Unconfirmed(error)) => {
            // Stopping the writers cannot undo a request. Keep the route to
            // their reports, including when the caller supplied no Run ID.
            // Catalog errors carry structured `run_id = crawl_id` (preserving
            // any differing member slot ID under `partition_run_id`); internal
            // `ProtocolFailure` errors carry `crawl_id` in `message` because
            // `CallError::from_wire` drops `details` on JSON-RPC protocol errors.
            let mut answer = error.to_error_object();
            if let Some(member_run_id) = answer
                .data
                .details
                .insert("run_id".to_owned(), json!(crawl_id))
                && member_run_id.as_str() != Some(crawl_id.as_str())
            {
                answer
                    .data
                    .details
                    .entry("partition_run_id")
                    .or_insert(member_run_id);
            }
            answer.message = format!("Partitioned crawl `{crawl_id}`: {}", answer.message);
            Err(CallError::from_wire(answer).non_retryable())
        }
    }
}

fn collect_initial_seed_domains(
    params: &CrawlStartParams,
    map: &PartitionMap,
    domain_keys: &DomainKeys,
) -> BTreeSet<String> {
    let mut initial_domains = BTreeSet::new();
    for seed in params.seeds.iter() {
        let url = match seed {
            Seed::Request(req) => &req.url,
            Seed::Sitemap(sm) => &sm.sitemap,
            Seed::Syndication(syn) => &syn.syndication,
        };
        let host = host_of(url);
        if !host.is_empty() {
            let dk = domain_keys.key(host);
            if initial_domains.insert(dk.clone()) {
                let owner = map.owner_of(&dk);
                trace_assign_initial(&dk, &owner.member);
            }
        }
    }
    initial_domains
}

/// Polls a batch of futures concurrently in slot order without bare
/// `tokio::spawn`, returning their outputs in the original order.
async fn join_all_slots<F>(futures: Vec<F>) -> Vec<F::Output>
where
    F: Future + Unpin,
{
    let mut pending: Vec<Option<F>> = futures.into_iter().map(Some).collect();
    let mut results: Vec<Option<F::Output>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (slot_fut, slot_res) in pending.iter_mut().zip(results.iter_mut()) {
            if let Some(fut) = slot_fut.as_mut() {
                match Pin::new(fut).poll(cx) {
                    std::task::Poll::Ready(res) => {
                        *slot_res = Some(res);
                        *slot_fut = None;
                    }
                    std::task::Poll::Pending => all_done = false,
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results
        .into_iter()
        .map(|res| res.expect("invariant: every joined future completed"))
        .collect()
}

/// Polls a batch of fallible futures concurrently in slot order without bare
/// `tokio::spawn`, short-circuiting on the first error and dropping any
/// remaining pending futures.
async fn try_join_all_slots<T, E, F>(futures: Vec<F>) -> Result<Vec<T>, E>
where
    F: Future<Output = Result<T, E>> + Unpin,
{
    let mut pending: Vec<Option<F>> = futures.into_iter().map(Some).collect();
    let mut results: Vec<Option<T>> = (0..pending.len()).map(|_| None).collect();
    let outcome = std::future::poll_fn(|cx| {
        let mut all_done = true;
        for (slot_fut, slot_res) in pending.iter_mut().zip(results.iter_mut()) {
            if let Some(fut) = slot_fut.as_mut() {
                match Pin::new(fut).poll(cx) {
                    std::task::Poll::Ready(Ok(val)) => {
                        *slot_res = Some(val);
                        *slot_fut = None;
                    }
                    std::task::Poll::Ready(Err(err)) => {
                        return std::task::Poll::Ready(Err(err));
                    }
                    std::task::Poll::Pending => all_done = false,
                }
            }
        }
        if all_done {
            std::task::Poll::Ready(Ok(()))
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    drop(pending);
    outcome?;
    Ok(results
        .into_iter()
        .map(|res| res.expect("invariant: every joined future succeeded"))
        .collect())
}

/// Remove a typed pair without dropping independent unclassified losses
/// or the cumulative refusals of a closed router.
fn discard_worker_balances(
    failures: &mut Vec<ForwardingIncompleteRecord>,
    settlements: &mut Vec<ForwardingSettlement>,
    discard: impl Fn(&ForwardingSettlement) -> bool,
) {
    for worker in settlements.extract_if(.., |worker| discard(worker)) {
        if !worker.recovered {
            failures.retain(|entry| !worker.same_worker(entry));
        }
        if let Some(legacy) = worker.unclassified {
            failures.push(*legacy);
        }
    }
}

/// A registration carries actual source reports. Only the Lead's local
/// store owns a balance synthesized while waiting for confirmation.
fn registration_payload(mut record: PartitionedCrawlRecord) -> (PartitionMap, Value) {
    discard_worker_balances(
        &mut record.incomplete_forwards,
        &mut record.forwarding_settlements,
        |worker| worker.deferred.is_some(),
    );
    let payload = serde_json::to_value(&record).expect("invariant: PartitionedCrawlRecord encodes");
    (record.map, payload)
}

struct RegistrationStatus {
    /// Whether `crawl_id` already existed locally or on the Lead before this
    /// attempt registered (strictly kept for `allow_uncertain_older_abort`).
    existed_before: bool,
    /// Whether an older Lead omitted `"existed"` on a caller-supplied `run_id`
    /// (ADR 0055 fail-closed: skip `PEER_UNREGISTER`).
    older_lead_uncertain: bool,
    /// Whether a partial registration may remain on local/Lead/remote peers
    /// and still needs `unregister_failed_start` if registration fails.
    needs_rollback: bool,
}

fn apply_lead_register_reply(
    lead_reply: &Value,
    requested_run_id_present: bool,
    status: &mut RegistrationStatus,
) -> bool {
    let lead_existed = lead_reply.get("existed").and_then(Value::as_bool);
    let older_lead_uncertain = lead_existed.is_none() && requested_run_id_present;
    if lead_existed.unwrap_or(requested_run_id_present) {
        status.existed_before = true;
    }
    if older_lead_uncertain {
        status.older_lead_uncertain = true;
    }
    older_lead_uncertain
}

async fn register_partitioned_record(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    requested_run_id_present: bool,
    status: &mut RegistrationStatus,
) -> Result<(), CallError> {
    let is_lead = peer.is_lead().await?;
    let local_member = peer.member_name().to_owned();
    // Always broadcast this attempt's own `record` (`created_at` and
    // `start_token`), never the locally merged record whose `start_token` may
    // have been rewritten to `SUPERSEDED_START_TOKEN`: sending `"superseded"`
    // over `PEER_REGISTER` would irreversibly promote Lead and remote slots to
    // `RegistrationAttempts::Committed`.
    let (map, record_json) = registration_payload(record.clone());
    if is_lead {
        let (existed_local, _merged) = state
            .commit_registration(record.clone(), Some(local_member.clone()), false)
            .await?;
        status.needs_rollback = true;
        if existed_local {
            status.existed_before = true;
        }
        let lead_reply = match peer
            .call_lead_extension(PEER_REGISTER.to_owned(), record_json.clone())
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                // `call_lead_extension` may have routed to a new Lead after
                // leadership transferred and lost the reply, so always send a
                // guarded Lead unregister after rolling back locally even when
                // local unregister returns `Protected` or `is_lead()` is stale.
                let _ = unregister_local_failed_start(state, record).await;
                unregister_lead_failed_start(peer, record, unregister_crawl_payload(record)).await;
                status.needs_rollback = false;
                return Err(error);
            }
        };
        apply_lead_register_reply(&lead_reply, requested_run_id_present, status);
    } else {
        // Non-Lead (including non-slot Group members): call Lead FIRST so its
        // writer authoritatively reports whether `crawl_id` already existed,
        // failing closed to `requested_run_id_present` on older Leads (ADR 0055).
        let lead_reply = match peer
            .call_lead_extension(PEER_REGISTER.to_owned(), record_json.clone())
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                unregister_lead_failed_start(peer, record, unregister_crawl_payload(record)).await;
                return Err(error);
            }
        };
        let older_lead_uncertain =
            apply_lead_register_reply(&lead_reply, requested_run_id_present, status);
        let (existed_local, _merged) = match state
            .commit_registration(
                record.clone(),
                Some(local_member.clone()),
                older_lead_uncertain,
            )
            .await
        {
            Ok(committed) => committed,
            Err(error) => {
                if !older_lead_uncertain {
                    unregister_lead_failed_start(peer, record, unregister_crawl_payload(record))
                        .await;
                }
                return Err(error);
            }
        };
        status.needs_rollback = true;
        if existed_local {
            status.existed_before = true;
        }
    }
    let pending: Vec<_> = map
        .slots
        .iter()
        .filter(|slot| slot.member != local_member)
        .map(|slot| {
            peer.call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_REGISTER.to_owned(),
                record_json.clone(),
            )
        })
        .collect();
    // Wait for every registration before guarded rollback can start on any member.
    for registration in join_all_slots(pending).await {
        registration?;
    }
    Ok(())
}

fn unregister_crawl_payload(record: &PartitionedCrawlRecord) -> Value {
    serde_json::to_value(UnregisterCrawlRequest {
        crawl_id: record.crawl_id.clone(),
        expected_created_at: Some(record.created_at),
        expected_start_token: record.start_token.clone(),
    })
    .expect("invariant: UnregisterCrawlRequest encodes")
}

async fn unregister_lead_failed_start(
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    payload: Value,
) {
    if let Err(error) = peer
        .call_lead_extension(PEER_UNREGISTER.to_owned(), payload)
        .await
    {
        if error.code() == ProtocolFailure::MethodNotFound.name() {
            tracing::debug!(
                crawl_id = %record.crawl_id,
                "Lead peer does not implement `partition.unregister` (older minor version, ADR 0055)"
            );
        } else {
            tracing::debug!(
                crawl_id = %record.crawl_id,
                %error,
                "best-effort `partition.unregister` on Lead failed"
            );
        }
    }
}

async fn unregister_local_failed_start(
    state: &Arc<State>,
    record: &PartitionedCrawlRecord,
) -> Option<UnregisterOutcome> {
    let guard = FailedStartGuard::for_record(record);
    match state.unregister(&record.crawl_id, Some(&guard)).await {
        Ok(outcome) => Some(outcome),
        Err(error) => {
            tracing::warn!(%error, "failed to remove the local Partitioned crawl registration");
            None
        }
    }
}

async fn unregister_local_and_lead(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    payload: &Value,
) {
    let local_outcome = unregister_local_failed_start(state, record).await;
    let is_lead = match peer.is_lead().await {
        Ok(is_lead) => is_lead,
        Err(error) => {
            tracing::debug!(
                crawl_id = %record.crawl_id,
                %error,
                "could not confirm local Lead status during failed-start rollback; attempting guarded Lead unregister"
            );
            false
        }
    };
    let skip_lead = local_outcome == Some(UnregisterOutcome::Protected) && is_lead;
    if !skip_lead {
        unregister_lead_failed_start(peer, record, payload.clone()).await;
    }
}

async fn unregister_failed_start(
    state: &Arc<State>,
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
) {
    let payload = unregister_crawl_payload(record);
    unregister_local_and_lead(state, peer, record, &payload).await;
    let local_member = peer.member_name();
    let pending: Vec<_> = record
        .map
        .slots
        .iter()
        .filter(|slot| slot.member != local_member)
        .map(|slot| {
            peer.call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_UNREGISTER.to_owned(),
                payload.clone(),
            )
        })
        .collect();
    let _ = join_all_slots(pending).await;
}

fn distribute_initial_seeds(
    params: &CrawlStartParams,
    map: &PartitionMap,
    domain_keys: &DomainKeys,
) -> BTreeMap<u32, Vec<Seed>> {
    let mut seeds_by_partition: BTreeMap<u32, Vec<Seed>> = BTreeMap::new();
    for slot in &map.slots {
        seeds_by_partition.insert(slot.partition, Vec::new());
    }
    for seed in params.seeds.iter() {
        let url = match seed {
            Seed::Request(req) => &req.url,
            Seed::Sitemap(sm) => &sm.sitemap,
            Seed::Syndication(syn) => &syn.syndication,
        };
        let host = host_of(url);
        let target = if host.is_empty() {
            0
        } else {
            map.owner_of(&domain_keys.key(host)).partition
        };
        seeds_by_partition
            .entry(target)
            .or_default()
            .push(seed.clone());
    }
    seeds_by_partition
}

pub(super) fn prepare_response_supports_marker(response: &Value) -> bool {
    response
        .get(PREPARED_MARKER_CAPABILITY)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub(super) fn build_member_start_params(
    params: &CrawlStartParams,
    run_id: &RunId,
    include_marker: bool,
) -> CrawlStartParams {
    let mut member_params = params.clone();
    member_params.run_id = Some(run_id.as_str().to_owned());
    member_params.partitions = None;
    member_params.group_member = None;
    member_params.limits.clear();
    if params.extraction.is_some() || params.declaration.is_some() {
        member_params.detached = true;
    }
    if include_marker {
        member_params
            .settings
            .insert(PARTITION_MEMBER_START_MARKER.to_owned(), Value::Bool(true));
    }
    member_params
}

pub(super) async fn best_effort_unprepare_slot(peer: &Arc<dyn GroupPeer>, slot: &PartitionSlot) {
    unprepare_slot(peer, slot, None).await;
}

async fn unprepare_slot(peer: &Arc<dyn GroupPeer>, slot: &PartitionSlot, admission: Option<&str>) {
    let payload = serde_json::to_value(UnprepareMemberRequest {
        run_id: slot.run_id.clone(),
        admission: admission.map(str::to_owned),
    })
    .expect("invariant: UnprepareMemberRequest encodes");
    if let Err(error) = peer
        .call_member_extension(
            slot.member.clone(),
            slot.peer_address.clone(),
            PEER_UNPREPARE_MEMBER.to_owned(),
            payload,
        )
        .await
    {
        if error.code() == ProtocolFailure::MethodNotFound.name() {
            tracing::debug!(
                member = %slot.member,
                run_id = %slot.run_id,
                "peer does not implement `partition.unprepare_member` (older minor version, ADR 0055); relying on TTL"
            );
        } else {
            tracing::debug!(
                member = %slot.member,
                run_id = %slot.run_id,
                %error,
                "best-effort `partition.unprepare_member` cleanup failed"
            );
        }
    }
}

async fn best_effort_unprepare_slots(
    peer: &Arc<dyn GroupPeer>,
    slots: &[&PartitionSlot],
    admission: Option<&str>,
) {
    if slots.is_empty() {
        return;
    }
    let pending: Vec<_> = slots
        .iter()
        .map(|slot| Box::pin(unprepare_slot(peer, slot, admission)))
        .collect();
    let _ = join_all_slots(pending).await;
}

async fn prepare_partitions(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    map: &PartitionMap,
    mut seeds_by_partition: BTreeMap<u32, Vec<Seed>>,
    admission: Option<&str>,
) -> Result<Vec<Value>, CallError> {
    let prepare_pending: Vec<_> = map
        .slots
        .iter()
        .map(|slot| {
            let initial_seeds = seeds_by_partition
                .remove(&slot.partition)
                .unwrap_or_default();
            let prepared = PreparedPartition {
                crawl_id: crawl_id.clone(),
                partition: slot.partition,
                run_id: slot.run_id.clone(),
                map: map.clone(),
                initial_seeds,
                initial_held_domains: Vec::new(),
            };
            let payload = serde_json::to_value(PrepareMemberRequest {
                prepared,
                admission: admission.map(str::to_owned),
            })
            .expect("invariant: PrepareMemberRequest encodes");
            peer.call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_PREPARE_MEMBER.to_owned(),
                payload,
            )
        })
        .collect();
    match try_join_all_slots(prepare_pending).await {
        Ok(results) => Ok(results),
        Err(error) => {
            let all_slots: Vec<&PartitionSlot> = map.slots.iter().collect();
            best_effort_unprepare_slots(peer, &all_slots, admission).await;
            Err(error)
        }
    }
}

#[derive(Debug)]
enum LaunchFailure {
    Rejected(CallError),
    Unconfirmed(CallError),
}

fn classify_older_member_start_error(
    error: &CallError,
    allow_uncertain_older_abort: bool,
) -> (bool, bool) {
    let code = goodfetch_protocol::entries::error_code(error.code());
    let may_have_worked =
        code.is_none_or(|c| !matches!(c.group, ErrorGroup::Refused | ErrorGroup::Program));
    let abort_uncertain =
        allow_uncertain_older_abort && code.is_some_and(|c| c.group == ErrorGroup::Unavailable);
    (may_have_worked, abort_uncertain)
}

fn start_member_rpc(
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
    params: &CrawlStartParams,
    prepare_reply: &Value,
    held_token: Option<&str>,
) -> Pin<Box<dyn Future<Output = Result<Value, CallError>> + Send>> {
    let mut start = build_member_start_params(
        params,
        &slot.run_id,
        prepare_response_supports_marker(prepare_reply),
    );
    if let Some(token) = held_token {
        start
            .settings
            .insert(PARTITION_MEMBER_START_MARKER.to_owned(), json!(token));
    }
    peer.call_member_rpc(
        slot.member.clone(),
        slot.peer_address.clone(),
        CRAWL_START.name.to_owned(),
        serde_json::to_value(start).expect("invariant: CrawlStartParams encodes"),
    )
}

async fn launch_partitions(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    map: &PartitionMap,
    params: &CrawlStartParams,
    seeds_by_partition: BTreeMap<u32, Vec<Seed>>,
    token: &str,
    allow_uncertain_older_abort: bool,
) -> Result<Vec<StartedPartition>, LaunchFailure> {
    // Older coordinators omit the offer. Older members ignore it and return
    // their existing marker capability (ADR 0055). No wait for a single slot.
    let admission = (map.slots.len() > 1).then_some(token);
    let prepare_results = prepare_partitions(peer, crawl_id, map, seeds_by_partition, admission)
        .await
        .map_err(LaunchFailure::Rejected)?;
    let mut unticketed = BTreeSet::new();
    let mut uncertain_unticketed = BTreeSet::new();
    let mut waiting = Vec::with_capacity(map.slots.len());
    let mut first_error = None;
    let mut may_have_worked = false;
    // Admit the members which can wait first. Older peers can still race
    // each other, but cannot spend a Limit before a current peer opens.
    for held in [true, false] {
        let members = map
            .slots
            .iter()
            .zip(&prepare_results)
            .filter(|(_, reply)| (admission.is_some() && reply["admission"] == true) == held);
        let held_token = held.then_some(token);
        let pending = members
            .clone()
            .map(|(slot, reply)| start_member_rpc(peer, slot, params, reply, held_token))
            .collect();
        for ((slot, _), result) in members.zip(join_all_slots(pending).await) {
            match result.and_then(|reply| member_started(slot, reply, held)) {
                Ok(started_as) => {
                    // An interrupted or finished Partition can already have
                    // Usage. An older member can work as soon as it starts.
                    may_have_worked |= !held || started_as != StartedAs::New;
                    if started_as != StartedAs::Ended {
                        if held {
                            waiting.push(slot);
                        } else {
                            unticketed.insert(slot.partition);
                        }
                    }
                }
                Err(error) => {
                    if !held {
                        let (uncertain_work, abort_uncertain) =
                            classify_older_member_start_error(&error, allow_uncertain_older_abort);
                        may_have_worked |= uncertain_work;
                        if abort_uncertain {
                            uncertain_unticketed.insert(slot.partition);
                        }
                    }
                    first_error.get_or_insert(error);
                }
            }
        }
        if first_error.is_some() {
            break;
        }
    }
    if first_error.is_none() && !waiting.is_empty() {
        may_have_worked = true;
        let releases = waiting
            .into_iter()
            .map(|slot| Box::pin(release_partition(peer, slot, token)))
            .collect();
        first_error = join_all_slots(releases)
            .await
            .into_iter()
            .find_map(Result::err);
    }
    if let Some(error) = first_error {
        rollback_partition_starts(
            peer,
            &map.slots,
            &unticketed,
            &uncertain_unticketed,
            admission,
        )
        .await;
        return Err(if may_have_worked {
            LaunchFailure::Unconfirmed(error)
        } else {
            LaunchFailure::Rejected(error)
        });
    }
    Ok(map
        .slots
        .iter()
        .map(|slot| StartedPartition {
            partition: slot.partition,
            run_id: slot.run_id.clone(),
            member: slot.member.clone(),
        })
        .collect())
}

fn member_started(slot: &PartitionSlot, reply: Value, held: bool) -> Result<StartedAs, CallError> {
    if !held {
        return Ok(serde_json::from_value(reply["started_as"].clone()).unwrap_or(StartedAs::New));
    }
    let started: RunStarted = serde_json::from_value(reply).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("invalid Partition start reply: {error}"),
        )
    })?;
    if started.run_id != slot.run_id {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "Partition start returned a different Run ID",
        ));
    }
    Ok(started.started_as)
}

async fn release_partition(
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
    token: &str,
) -> Result<(), CallError> {
    let request = ReleaseMemberRequest {
        run_id: slot.run_id.clone(),
        admission: token.to_owned(),
    };
    let reply = peer
        .call_member_extension(
            slot.member.clone(),
            slot.peer_address.clone(),
            PEER_RELEASE_MEMBER.to_owned(),
            serde_json::to_value(request).expect("invariant: ReleaseMemberRequest encodes"),
        )
        .await?;
    if reply["ok"] != true {
        return Err(CallError::protocol(
            ProtocolFailure::InternalError,
            "Partition start release was not confirmed",
        ));
    }
    Ok(())
}

async fn rollback_partition_starts(
    peer: &Arc<dyn GroupPeer>,
    slots: &[PartitionSlot],
    unticketed: &BTreeSet<u32>,
    uncertain_unticketed: &BTreeSet<u32>,
    admission: Option<&str>,
) {
    // Only earlier peers need an abort by Run ID. A ticketed member can
    // discard its preparation or stop its waiting driver without touching a
    // released Run or a later start that already owns the same ID.
    let aborts: Vec<_> = slots
        .iter()
        .filter(|slot| {
            unticketed.contains(&slot.partition) || uncertain_unticketed.contains(&slot.partition)
        })
        .map(|slot| {
            peer.call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_ABORT.name.to_owned(),
                serde_json::to_value(&RunAbortParams {
                    run_id: slot.run_id.clone(),
                    forwarded: false,
                })
                .expect("invariant: RunAbortParams encodes"),
            )
        })
        .collect();
    let remaining: Vec<_> = slots
        .iter()
        .filter(|slot| !unticketed.contains(&slot.partition))
        .collect();
    let _ = join_all_slots(aborts).await;
    best_effort_unprepare_slots(peer, &remaining, admission).await;
}

async fn query_slot_forward_status(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
) -> Option<ForwardStatusResponse> {
    use store::ForwardingIncompleteReason::ForwarderClosed;

    let mut status = if slot.member == peer.member_name() {
        state.forwarder_status(&slot.run_id)?
    } else {
        let payload = serde_json::to_value(ForwardStatusRequest {
            run_id: slot.run_id.clone(),
        })
        .expect("invariant: ForwardStatusRequest encodes");
        let raw = peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_FORWARD_STATUS.to_owned(),
                payload,
            )
            .await
            .ok()?;
        serde_json::from_value(raw).ok()?
    };
    // A single refusal can occupy the original slot for earlier peers.
    // The second slot is exclusively for a separate refusal total.
    let worker_failure = status
        .incomplete
        .as_ref()
        .filter(|entry| entry.reason != ForwarderClosed);
    if status.refused.as_ref().is_some_and(|entry| {
        entry.reason != ForwarderClosed || (status.incomplete.is_some() && worker_failure.is_none())
    }) || status
        .incomplete
        .iter()
        .chain(&status.refused)
        .any(|entry| entry.source_run_id != slot.run_id || entry.source_partition != slot.partition)
        || status.settlement.as_ref().is_some_and(|worker| {
            worker.deferred.is_some()
                || worker.source_run_id != slot.run_id
                || worker.source_partition != slot.partition
                || !worker.matches(worker_failure)
        })
    {
        return None;
    }
    if let Some(recovery) = status.recovery.take() {
        if status.pending != 0
            || status.settlement.is_some()
            || !recovery.same_worker(worker_failure?)
            || recovery.deferred.is_some()
            || recovery.lost_domains_truncated
            || !recovery.matches(None)
        {
            return None;
        }
        // A recovery consumes no failure. Merge the remaining legacy loss
        // and any cumulative refusal through the usual independent slots.
        status.settlement = Some(recovery);
    }
    Some(status)
}

#[derive(PartialEq, Eq)]
enum ForwardingProgress {
    Settled,
    Pending,
    Unavailable,
}

fn take_worker_failure(
    worker: &ForwardingSettlement,
    failures: &mut Vec<ForwardingIncompleteRecord>,
) -> Option<ForwardingIncompleteRecord> {
    if worker.recovered {
        return None;
    }
    let index = failures
        .iter()
        .position(|entry| worker.same_worker(entry))?;
    Some(failures.remove(index))
}

/// Never put a later revision on an uncommitted peak. A recovery can
/// still be committed between these results before the next write.
struct WorkerObservation {
    settlement: ForwardingSettlement,
    failure: Option<ForwardingIncompleteRecord>,
}

impl WorkerObservation {
    fn pending(&self) -> u64 {
        self.failure
            .as_ref()
            .map_or(0, |entry| self.settlement.pending(entry))
    }

    fn covers(&self, older: &Self) -> bool {
        // A failed inspection can count zero rows. Only a confirmed
        // recovery may retire that failure, just as on the writer.
        (older.settlement.recovered || !self.settlement.recovered)
            && self.pending() >= older.pending()
            && (self.settlement.count_unknown || !older.settlement.count_unknown)
    }

    fn trim(&mut self, budget: &mut DomainBudget) {
        if let Some(entry) = &mut self.failure {
            State::trim_failure(entry, Some(&mut self.settlement), budget);
        }
    }
}

struct UnpublishedWorker {
    peak: Option<WorkerObservation>,
    latest: WorkerObservation,
}

impl UnpublishedWorker {
    fn trim(&mut self, budget: &mut DomainBudget) {
        let Some(peak) = &mut self.peak else {
            return self.latest.trim(budget);
        };
        // Keep new permanent loss names if the pending peak is retired.
        // Otherwise the older pending report owns the names.
        let (first, second) = if self.latest.settlement.lost.is_empty() {
            (peak, &mut self.latest)
        } else {
            (&mut self.latest, peak)
        };
        first.trim(budget);
        second.trim(budget);
    }

    fn observe(&mut self, next: WorkerObservation) -> Option<()> {
        if !next.settlement.advances(&self.latest.settlement) {
            return Some(());
        }
        if self.peak.as_ref().is_some_and(|peak| next.covers(peak)) {
            self.peak = None;
        }
        let previous = std::mem::replace(&mut self.latest, next);
        if !self.latest.covers(&previous) {
            // A second decrease can make the intermediate balance relevant
            // after a delayed recovery. Return the actual storage error.
            if self.peak.is_some() {
                return None;
            }
            self.peak = Some(previous);
        }
        Some(())
    }
}

/// Validated source snapshots for a round or retry, bounded by the map
/// and one domain budget. The writer consumes each raw pair in order.
#[derive(Clone, Default)]
struct ForwardingEvidence {
    failures: Vec<ForwardingIncompleteRecord>,
    settlements: Vec<ForwardingSettlement>,
}

impl ForwardingEvidence {
    fn observe(&mut self, mut status: ForwardStatusResponse, budget: &mut DomainBudget) {
        if let Some(mut failure) = status.incomplete {
            State::trim_failure(&mut failure, status.settlement.as_mut(), budget);
            self.failures.push(failure);
        }
        if let Some(mut refused) = status.refused {
            State::trim_failure(&mut refused, None, budget);
            self.failures.push(refused);
        }
        self.settlements.extend(status.settlement);
    }

    fn merge(mut self, current: &mut PartitionedCrawlRecord, update: ForwardingUpdate) {
        // A waiting member can cause many identical polls. Compare the
        // complete pairs on the writer, including deferred outcomes and
        // legacy evidence, before rebuilding and trimming the same row.
        if self.settlements == current.forwarding_settlements
            && self.failures == current.incomplete_forwards
        {
            return;
        }
        self.failures
            .retain(|entry| current.has_source(&entry.source_run_id, entry.source_partition));
        State::merge_forwarding(current, self.failures, self.settlements, update);
    }

    fn for_retry(self, earlier: Option<Self>, mut current: PartitionedCrawlRecord) -> Option<Self> {
        let mut workers = Vec::<UnpublishedWorker>::new();
        let bytes = ForwardDurabilityPolicy::for_record(&current).report_domain_bytes;
        let committed = std::mem::take(&mut current.forwarding_settlements);
        current.incomplete_forwards.clear();
        for mut round in earlier.into_iter().chain([self]) {
            for mut settlement in round.settlements {
                let failure = take_worker_failure(&settlement, &mut round.failures);
                if let Some(legacy) = settlement.unclassified.take() {
                    round.failures.push(*legacy);
                }
                if !settlement.belongs_to(&current)
                    || committed
                        .iter()
                        .any(|saved| settlement.same_source(saved) && !settlement.advances(saved))
                {
                    continue;
                }
                let next = WorkerObservation {
                    settlement,
                    failure,
                };
                if let Some(worker) = workers
                    .iter_mut()
                    .find(|worker| worker.latest.settlement.same_source(&next.settlement))
                {
                    worker.observe(next)?;
                } else {
                    workers.push(UnpublishedWorker {
                        peak: None,
                        latest: next,
                    });
                }
            }
            for entry in round.failures {
                if current.has_source(&entry.source_run_id, entry.source_partition) {
                    State::merge_unversioned(&mut current, entry);
                }
            }
        }
        let mut retry = Self::default();
        let mut budget = DomainBudget::new(bytes);
        for mut worker in workers {
            worker.trim(&mut budget);
            for observation in worker.peak.into_iter().chain([worker.latest]) {
                retry.settlements.push(observation.settlement);
                retry.failures.extend(observation.failure);
            }
        }
        // A typed failure must precede any independent loss for its source.
        for mut entry in current.incomplete_forwards {
            State::trim_failure(&mut entry, None, &mut budget);
            retry.failures.push(entry);
        }
        Some(retry)
    }

    fn apply(
        self,
        earlier: Option<Self>,
        current: &mut PartitionedCrawlRecord,
        update: ForwardingUpdate,
    ) {
        if let Some(previous) = earlier {
            previous.merge(current, ForwardingUpdate::Observed);
        }
        self.merge(current, update);
    }

    async fn commit(
        self,
        state: &Arc<State>,
        id: &RunId,
        progress: &ForwardingProgress,
        unpublished: &mut Option<Self>,
    ) -> Result<Option<PartitionedCrawlRecord>, CallError> {
        let earlier = unpublished.take();
        let pending = *progress == ForwardingProgress::Pending;
        if earlier.is_none() && self.failures.is_empty() && self.settlements.is_empty() {
            return if pending {
                Ok(None)
            } else {
                state.committed_record(id).await.map(Some)
            };
        }

        // The same writer orders completed polls and direct acknowledgements.
        // Only a current result from the final round may reduce a balance.
        let update = if pending {
            ForwardingUpdate::Observed
        } else {
            ForwardingUpdate::Confirmed
        };
        let observed = self.clone();
        let previous = earlier.clone();
        let result = state
            .commit_known_record(id, move |latest, _| {
                observed.apply(previous, latest, update);
            })
            .await;
        match result {
            Ok(((), committed)) => Ok((!pending).then_some(committed)),
            Err(error) if error.code() == ProtocolFailure::InvalidParams.name() => Err(error),
            Err(error) => {
                tracing::warn!(%error, "could not commit forwarding status on the Lead");
                let mut latest = state.committed_record(id).await?;
                if pending {
                    *unpublished = Some(self.for_retry(earlier, latest).ok_or(error)?);
                    return Ok(None);
                }
                self.apply(earlier, &mut latest, ForwardingUpdate::Observed);
                Ok(Some(latest))
            }
        }
    }
}

async fn poll_forwarders(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    current: &PartitionedCrawlRecord,
    mut observations: Option<&mut ForwardingEvidence>,
) -> ForwardingProgress {
    let mut progress = ForwardingProgress::Settled;
    let bytes = state
        .report_limit(&current.crawl_id)
        .unwrap_or_else(|| ForwardDurabilityPolicy::for_record(current).report_domain_bytes);
    let mut budget = DomainBudget::new(bytes);
    for slot in &current.map.slots {
        let response = query_slot_forward_status(state, peer, slot).await;
        if response.is_none() && progress != ForwardingProgress::Pending {
            progress = ForwardingProgress::Unavailable;
        }
        let mut status = response.unwrap_or_default();
        if status.pending > 0 {
            progress = ForwardingProgress::Pending;
            // A live overflow is still settling. A closed router's refusal
            // total is final for those links even while its successor works.
            if status.settlement.is_none() {
                status.incomplete = status.incomplete.filter(|entry| {
                    entry.reason == store::ForwardingIncompleteReason::ForwarderClosed
                });
            }
        }
        if let Some(observed) = &mut observations {
            observed.observe(status, &mut budget);
        }
    }
    progress
}

struct ForwardingCause {
    reason: store::ForwardingIncompleteReason,
    count: u64,
    uncertain: bool,
}

fn forwarding_causes(
    entry: &ForwardingIncompleteRecord,
    worker: Option<&ForwardingSettlement>,
) -> impl Iterator<Item = ForwardingCause> {
    let mut totals = worker.map_or_else(BTreeMap::new, |s| s.lost.clone());
    let pending = worker.map_or(entry.undelivered_count, |s| s.pending(entry));
    let uncertain = worker.is_some_and(|s| s.count_unknown || s.recovered);
    if pending > 0 || totals.is_empty() || uncertain {
        let total = totals.entry(entry.reason).or_default();
        *total = total.saturating_add(pending);
    }
    // The snapshots can overlap. Only count the excess as an additional
    // lower bound, without attributing it to a known worker loss.
    let legacy = worker
        .and_then(|worker| worker.unclassified.as_ref())
        .map(|previous| ForwardingCause {
            reason: previous.reason,
            count: previous
                .undelivered_count
                .saturating_sub(entry.undelivered_count),
            uncertain: true,
        });
    totals
        .into_iter()
        .map(move |(reason, count)| ForwardingCause {
            reason,
            count,
            uncertain: uncertain && reason == entry.reason,
        })
        .chain(legacy)
}

fn apply_incomplete_forwards_to_report(report: &mut RunReport, current: &PartitionedCrawlRecord) {
    use goodfetch_protocol::foxhound::crawl::PARTITION_FORWARD_INCOMPLETE;

    if current.incomplete_forwards.is_empty() {
        return;
    }
    report.completeness = Completeness::Incomplete;
    let domain_bytes = ForwardDurabilityPolicy::for_record(current).report_domain_bytes;
    let mut domains = forwarder::ReportDomains::new(domain_bytes);
    let mut count = 0u64;
    let mut unknown = false;
    let mut causes = Vec::new();
    for entry in &current.incomplete_forwards {
        domains.extend(&entry.domains);
        domains.truncated |= entry.domains_truncated;
        let worker = current
            .forwarding_settlements
            .iter()
            .find(|worker| worker.same_worker(entry));
        if let Some(legacy) = worker.and_then(|worker| worker.unclassified.as_ref()) {
            domains.extend(&legacy.domains);
            domains.truncated |= legacy.domains_truncated;
        }
        for ForwardingCause {
            reason,
            count: total,
            uncertain,
        } in forwarding_causes(entry, worker)
        {
            count = count.saturating_add(total);
            unknown |= uncertain;
            // Earlier peers may include domain keys in free-form messages.
            // Retain names exclusively in the budgeted array.
            report.completeness_reasons.push(AxisReason {
                code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
                message: format!("Forwarding ended with reason {reason}"),
                count: (!uncertain).then_some(total),
                call_id: None,
            });
            let mut cause = json!({
                "source_partition": entry.source_partition,
                "source_run_id": entry.source_run_id,
                "reason": reason,
                "undelivered_count": total,
            });
            if uncertain {
                cause["undelivered_count_unknown"] = Value::Bool(true);
            }
            causes.push(cause);
        }
    }
    let mut details = if causes.len() == 1
        && let Some(Value::Object(cause)) = causes.pop()
    {
        cause
    } else {
        Map::from_iter([("causes".to_owned(), Value::Array(causes))])
    };
    details.insert("undelivered_count".to_owned(), Value::from(count));
    if unknown {
        details.insert("undelivered_count_unknown".to_owned(), Value::Bool(true));
    }
    details.insert("domains".to_owned(), json!(domains.keys));
    if domains.truncated {
        details.insert("domains_truncated".to_owned(), Value::Bool(true));
    }
    let code = PARTITION_FORWARD_INCOMPLETE.name.to_owned();
    if let Some(primary) = &mut report.error {
        primary.details.insert(code, Value::Object(details));
    } else {
        let message = if unknown {
            "The number of undelivered forwarded links could not be determined".to_owned()
        } else {
            format!("Forwarding ended with {count} undelivered links")
        };
        report.error = Some(EndingError {
            code,
            message,
            details,
        });
    }
}

async fn wait_for_partitions(
    state: &Arc<State>,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
    peer: &Arc<dyn GroupPeer>,
) -> Result<(PartitionedCrawlRecord, bool), CallError> {
    // Wait until every Partition has ended and all outbound link forwarders
    // have settled before calling `run.report` on each member, so long-running
    // Partitions never hit the 10s peer-link RPC timeout while waiting for
    // completion and pending forwards never race ahead of the report (#4478).
    let clock = context.engine().clock();
    let mut unpublished = None;
    loop {
        let current = state
            .get_known(&record.crawl_id)
            .unwrap_or_else(|| record.clone());
        let mut any_running = false;
        for slot in &current.map.slots {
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
                any_running = true;
                break;
            }
        }
        if !any_running {
            let mut observed = ForwardingEvidence::default();
            let poll = poll_forwarders(state, peer, &current, Some(&mut observed)).await;
            if let Some(committed) = observed
                .commit(state, &current.crawl_id, &poll, &mut unpublished)
                .await?
            {
                return Ok((committed, poll == ForwardingProgress::Unavailable));
            }
        }
        tokio::select! {
            () = context.cancelled() => {
                return Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "call cancelled while waiting for Partitioned crawl to end",
                ));
            }
            () = clock.sleep(Duration::from_millis(50)) => {}
        }
    }
}

async fn handle_report(
    state: &Arc<State>,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let (current, unavailable) = wait_for_partitions(state, record, context, &peer).await?;
    let mut reports = Vec::with_capacity(current.map.slots.len() + current.departed.len());
    for archived in &current.departed {
        if let Some(report) = &archived.report {
            reports.push(report.clone());
        } else {
            let mut placeholder = running_placeholder(
                &archived.run_id,
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(current.created_at).unwrap_or(0)),
                archived.usage.clone(),
            );
            placeholder.lifecycle = Lifecycle::Finished;
            reports.push(placeholder);
        }
    }
    for slot in &current.map.slots {
        let res = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_REPORT.name.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await;
        if let Ok(val) = res {
            let report: RunReport = serde_json::from_value(val).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("decoding Partition report failed: {error}"),
                )
            })?;
            reports.push(report);
        } else {
            let usage = fetch_partition_usage(&peer, slot).await.unwrap_or_default();
            reports.push(running_placeholder(
                &slot.run_id,
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(record.created_at).unwrap_or(0)),
                usage,
            ));
        }
    }
    let mut aggregated = aggregate_reports(&record.crawl_id, &reports);
    if unavailable && aggregated.completeness == Completeness::Complete {
        aggregated.completeness = Completeness::Unverified;
        aggregated.completeness_reasons.push(AxisReason {
            code: "partition_forward_status_unavailable".to_owned(),
            message: "Could not verify forwarding status for every Partition".to_owned(),
            count: None,
            call_id: None,
        });
    }
    let mut current = current;
    if let Some(limit) = state.report_limit(&record.crawl_id) {
        current.report_domain_bytes = Some(limit);
    }
    apply_incomplete_forwards_to_report(&mut aggregated, &current);
    Ok(aggregated)
}

async fn handle_usage(
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunUsage, CallError> {
    let peer = require_peer(context)?;
    let mut usages = Vec::with_capacity(record.map.slots.len() + record.departed.len());
    for archived in &record.departed {
        usages.push(archived.usage.clone());
    }
    for slot in &record.map.slots {
        usages.push(fetch_partition_usage(&peer, slot).await?);
    }
    Ok(sum_usage(usages.iter()))
}

async fn fetch_partition_usage(
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
) -> Result<RunUsage, CallError> {
    let val = peer
        .call_member_rpc(
            slot.member.clone(),
            slot.peer_address.clone(),
            RUN_USAGE.name.to_owned(),
            json!({ "run_id": slot.run_id }),
        )
        .await?;
    serde_json::from_value(val).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("decoding Partition usage failed: {error}"),
        )
    })
}

async fn handle_progress(
    state: &State,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunProgress, CallError> {
    let peer = require_peer(context)?;
    let current = state
        .get_known(&record.crawl_id)
        .unwrap_or_else(|| record.clone());
    let mut progresses = Vec::with_capacity(current.map.slots.len());
    for slot in &current.map.slots {
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_PROGRESS_READ.name.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await?;
        let progress: RunProgress = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition progress failed: {error}"),
            )
        })?;
        progresses.push(progress);
    }
    let mut lifecycle = aggregate_lifecycle(progresses.iter().map(|p| p.lifecycle));
    let mut last = progresses.iter().all(|p| p.last);
    if lifecycle == Lifecycle::Finished {
        // An unavailable status leaves coverage unverified in run.report.
        // Only confirmed pending work extends the progress stream.
        if poll_forwarders(state, &peer, &current, None).await == ForwardingProgress::Pending {
            lifecycle = Lifecycle::Running;
            last = false;
        }
    }
    let position = progresses.iter().map(|p| p.position).sum();
    let mut first = progresses
        .into_iter()
        .next()
        .expect("invariant: at least one Partition");
    first.run_id = record.crawl_id.clone();
    first.lifecycle = lifecycle;
    first.last = last;
    first.position = position;
    Ok(first)
}

async fn handle_stop(
    record: &PartitionedCrawlRecord,
    params: RunStopParams,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let mut reports = Vec::with_capacity(record.map.slots.len());
    for slot in &record.map.slots {
        let mut p = params.clone();
        p.run_id = slot.run_id.clone();
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_STOP.name.to_owned(),
                serde_json::to_value(&p).expect("invariant: RunStopParams encodes"),
            )
            .await?;
        let report: RunReport = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition stop report failed: {error}"),
            )
        })?;
        reports.push(report);
    }
    Ok(aggregate_reports(&record.crawl_id, &reports))
}

async fn handle_fanout_report(
    record: &PartitionedCrawlRecord,
    method: &str,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let mut reports = Vec::with_capacity(record.map.slots.len());
    for slot in &record.map.slots {
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                method.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await?;
        let report: RunReport = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition `{method}` report failed: {error}"),
            )
        })?;
        reports.push(report);
    }
    Ok(aggregate_reports(&record.crawl_id, &reports))
}

async fn handle_abort(
    record: &PartitionedCrawlRecord,
    params: RunAbortParams,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let mut reports = Vec::with_capacity(record.map.slots.len());
    for slot in &record.map.slots {
        let mut p = params.clone();
        p.run_id = slot.run_id.clone();
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_ABORT.name.to_owned(),
                serde_json::to_value(&p).expect("invariant: RunAbortParams encodes"),
            )
            .await?;
        let report: RunReport = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition abort report failed: {error}"),
            )
        })?;
        reports.push(report);
    }
    Ok(aggregate_reports(&record.crawl_id, &reports))
}

async fn handle_checkpoint(
    record: &PartitionedCrawlRecord,
    params: RunCheckpointParams,
    context: &CallContext,
) -> Result<Checkpoint, CallError> {
    let peer = require_peer(context)?;
    let mut checkpoints = Vec::with_capacity(record.map.slots.len());
    for slot in &record.map.slots {
        let mut p = params.clone();
        p.run_id = slot.run_id.clone();
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                RUN_CHECKPOINT.name.to_owned(),
                serde_json::to_value(&p).expect("invariant: RunCheckpointParams encodes"),
            )
            .await?;
        let cp: Checkpoint = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition checkpoint failed: {error}"),
            )
        })?;
        checkpoints.push(cp);
    }
    let total_size: u64 = checkpoints.iter().map(|c| c.size).sum();
    let mut first = checkpoints
        .into_iter()
        .next()
        .expect("invariant: at least one Partition");
    first.run_id = record.crawl_id.clone();
    first.size = total_size;
    Ok(first)
}

async fn handle_resume(
    state: &Arc<State>,
    record: &PartitionedCrawlRecord,
    params: RunResumeParams,
    context: &CallContext,
) -> Result<RunStarted, CallError> {
    let peer = require_peer(context)?;
    let resolved = open_run_settings(
        Product::Foxhound,
        &params.settings,
        params.project.clone(),
        context,
    )
    .await?;
    let budget = ForwardDurabilityPolicy::from_resolved(resolved.resolved()).report_domain_bytes;
    Box::pin(state.restrict_reports(&record.crawl_id, budget, async {
        let mut lifecycles = Vec::with_capacity(record.map.slots.len());
        let mut any_resumed = false;
        for slot in &record.map.slots {
            let mut p = params.clone();
            p.run_id = slot.run_id.clone();
            let val = peer
                .call_member_rpc(
                    slot.member.clone(),
                    slot.peer_address.clone(),
                    "run.resume".to_owned(),
                    serde_json::to_value(&p).expect("invariant: RunResumeParams encodes"),
                )
                .await?;
            let started: RunStarted = serde_json::from_value(val).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InternalError,
                    format!("decoding Partition resume failed: {error}"),
                )
            })?;
            if started.started_as == StartedAs::Resumed {
                any_resumed = true;
            }
            lifecycles.push(started.lifecycle);
        }
        if any_resumed {
            state
                .commit_report_budget(&record.crawl_id, budget, None)
                .await?;
        }
        Ok(RunStarted {
            run_id: record.crawl_id.clone(),
            started_as: if any_resumed {
                StartedAs::Resumed
            } else {
                StartedAs::Ended
            },
            lifecycle: aggregate_lifecycle(lifecycles),
            needs: Product::Foxhound,
        })
    }))
    .await
}

async fn fetch_union_records(
    record: &PartitionedCrawlRecord,
    dataset: &str,
    wall: Option<bool>,
    peer: &Arc<dyn GroupPeer>,
) -> Result<Vec<DatasetRecord>, CallError> {
    let mut union = Vec::new();
    let mut number = 0_u64;
    for archived in &record.departed {
        if let Some(archived_records) = archived.records.get(dataset) {
            for rec in archived_records {
                if let Some(want_wall) = wall
                    && rec.provenance.wall.is_some() != want_wall
                {
                    continue;
                }
                let mut rec = rec.clone();
                number += 1;
                rec.number = number;
                union.push(rec);
            }
        }
    }
    for slot in &record.map.slots {
        let req = ReadRecordsRequest {
            run_id: slot.run_id.clone(),
            dataset: dataset.to_owned(),
            after: 0,
            through: None,
            wall,
        };
        let payload = serde_json::to_value(&req).expect("invariant: ReadRecordsRequest encodes");
        let raw = match peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_READ_RECORDS.to_owned(),
                payload.clone(),
            )
            .await
        {
            Ok(raw) => raw,
            Err(error) if is_host_handles_uninitialized(&error) => {
                warm_member_host_handles(peer, &slot.member, &slot.peer_address, &slot.run_id)
                    .await;
                peer.call_member_extension(
                    slot.member.clone(),
                    slot.peer_address.clone(),
                    PEER_READ_RECORDS.to_owned(),
                    payload,
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        let resp: ReadRecordsResponse = serde_json::from_value(raw).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition records failed: {error}"),
            )
        })?;
        for mut rec in resp.records {
            number += 1;
            rec.number = number;
            union.push(rec);
        }
    }
    Ok(union)
}

async fn handle_dataset_page(
    record: &PartitionedCrawlRecord,
    params: DatasetPageParams,
    context: &CallContext,
) -> Result<DatasetPage, CallError> {
    let peer = require_peer(context)?;
    let wall = params.filter.as_ref().and_then(|f| {
        f.wall.map(|w| {
            matches!(
                w,
                goodfetch_protocol::foxhound::dataset_view::WallFilter::With
            )
        })
    });
    let all = fetch_union_records(record, &params.dataset, wall, &peer).await?;
    let total = u64::try_from(all.len()).unwrap_or(u64::MAX);
    let through = params.through.unwrap_or(total);
    let after = params.after.unwrap_or(0);
    let limit = usize::try_from(params.limit.unwrap_or(DATASET_PAGE_DEFAULT)).unwrap_or(100);
    let mut page_records = Vec::new();
    let mut has_more = false;
    for rec in all {
        if rec.number <= after || rec.number > through {
            continue;
        }
        if page_records.len() >= limit {
            has_more = true;
            break;
        }
        page_records.push(rec);
    }
    let next = if has_more {
        page_records.last().map(|r| r.number)
    } else {
        None
    };
    Ok(DatasetPage {
        records: page_records,
        through,
        next,
    })
}

async fn handle_dataset_list(
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<DatasetList, CallError> {
    let peer = require_peer(context)?;
    let mut combined: Option<DatasetList> = None;
    let merge_summaries = |combined: &mut Option<DatasetList>,
                           incoming_list: Vec<
        goodfetch_protocol::foxhound::dataset_view::DatasetSummary,
    >| {
        match combined {
            None => {
                *combined = Some(DatasetList {
                    datasets: incoming_list,
                });
            }
            Some(total) => {
                for incoming in incoming_list {
                    if let Some(existing) =
                        total.datasets.iter_mut().find(|d| d.name == incoming.name)
                    {
                        existing.committed = existing.committed.saturating_add(incoming.committed);
                        existing.dropped = existing.dropped.saturating_add(incoming.dropped);
                        existing.rejected = existing.rejected.saturating_add(incoming.rejected);
                    } else {
                        total.datasets.push(incoming);
                    }
                }
            }
        }
    };
    for archived in &record.departed {
        if !archived.datasets.is_empty() {
            merge_summaries(&mut combined, archived.datasets.clone());
        }
    }
    for slot in &record.map.slots {
        let val = peer
            .call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                DATASET_LIST.name.to_owned(),
                json!({ "run_id": slot.run_id }),
            )
            .await?;
        let part: DatasetList = serde_json::from_value(val).map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("decoding Partition dataset list failed: {error}"),
            )
        })?;
        merge_summaries(&mut combined, part.datasets);
    }
    Ok(combined.unwrap_or(DatasetList {
        datasets: Vec::new(),
    }))
}

async fn handle_records(
    record: &PartitionedCrawlRecord,
    params: RunRecordsParams,
    context: &CallContext,
) -> Result<RecordsRead, CallError> {
    let peer = require_peer(context)?;
    let stream = context.stream();
    let after = params.after.unwrap_or_default();
    let all = fetch_union_records(record, &params.dataset, params.wall, &peer).await?;
    let mut read = RecordsRead {
        count: 0,
        last: after,
    };

    for rec in all {
        if rec.number <= after {
            continue;
        }
        if let Some(through) = params.through
            && rec.number > through
        {
            return Ok(read);
        }
        let number = rec.number;
        let _ = stream.spend(1).await;
        let sent = stream
            .notify(
                RECORD,
                &RecordRead {
                    id: stream.id().clone(),
                    record: rec,
                },
            )
            .await;
        if !sent {
            return Ok(read);
        }
        read.count += 1;
        read.last = number;
    }
    Ok(read)
}

fn require_peer(context: &CallContext) -> Result<Arc<dyn GroupPeer>, CallError> {
    context.engine().group_peer().ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            "Partitioned crawl operation requires an active Daemon group peer link",
        )
    })
}

fn epoch_millis(now: SystemTime) -> i64 {
    i64::try_from(
        now.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests use #[tokio::test] for async peer-handler harnesses"
)]
mod tests {
    use std::future::{Future, pending, ready};
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
        state.bind_store(UserStore::open(
            env.home().join("0.1").join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&owner),
        ));
        state.remember_host_handles(
            || owner.blocking_threads(),
            Some(&peer),
            || run_index,
            Clock::system,
            || goodfetch_engine::tasks::TaskStarter::clone(&owner),
        );

        let handler = RerouteAdoptedDomainHandler(Arc::clone(&state));
        let payload = serde_json::to_value(RerouteAdoptedDomainRequest {
            crawl_id: crawl_id.clone(),
            domain_key: "adopted.test".to_owned(),
            excluded_partitions: vec![0],
            from_member: from_member.map(str::to_owned),
        })
        .unwrap();
        let raw = handler
            .handle("adopting-member".to_owned(), LeadEpoch::new(1), payload)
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

    /// Regression for #4504 (Disprove #6b): `ReadRecordsHandler` on a freshly
    /// booted Worker whose `HostHandles` have not yet been hydrated must fail
    /// closed with an error (`HOST_HANDLES_UNINITIALIZED`) rather than silently
    /// returning `records: []` and dropping committed records.
    #[tokio::test]
    async fn read_records_handler_fails_closed_before_host_handles_hydrated() {
        use super::*;
        let state = Arc::new(State::new(CrawlRuntime::default()));
        let handler = ReadRecordsHandler(Arc::clone(&state));
        let err = handler
            .handle(
                "lead".to_owned(),
                LeadEpoch::new(1),
                serde_json::to_value(ReadRecordsRequest {
                    run_id: RunId::parse("crawl-uninit-p1").unwrap(),
                    dataset: "pages".to_owned(),
                    after: 0,
                    through: None,
                    wall: None,
                })
                .unwrap(),
            )
            .await
            .expect_err("uninitialized worker must fail closed instead of returning empty records");
        let text = format!("{err:?}");
        assert!(
            text.contains(HOST_HANDLES_UNINITIALIZED),
            "expected HOST_HANDLES_UNINITIALIZED marker in error, got: {text}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn prepared_cap_fails_closed_retryable_and_ttl_sweeps_expired() {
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
                serde_json::to_value(make_prepared(0)).unwrap(),
            )
            .await
            .expect("idempotent retry of an in-flight run_id must succeed at cap");

        // A new `run_id` past the hard cap MUST fail closed with a retryable
        // error and MUST NOT silently evict any existing live entry.
        let overflow_err = handler
            .handle(
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
        state.bind_store(user_store.clone());
        state.remember_host_handles(
            || owner.blocking_threads(),
            None,
            || run_index,
            Clock::system,
            || goodfetch_engine::tasks::TaskStarter::clone(&owner),
        );

        let register = RegisterHandler(Arc::clone(&state));
        register
            .handle(
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
        {
            let reg = state.registry.read();
            assert!(reg.acked_domains.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
            assert!(reg.activated_domains.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
            assert!(reg.outbound_handoffs.len() <= MAX_HANDOFF_HISTORY_ENTRIES);
        }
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

    fn build_coordinator_test_engine(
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
        use goodfetch_engine::{
            Channel, Composition, Contribution, Dependencies, Engine, Identity,
        };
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
                state_driver
                    .active_forwarders
                    .lock()
                    .get(&missing_part)
                    .is_none(),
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
                    .durability_policy_for(&missing_record, &missing_part, &Map::new())
                    .persist_pending,
                "build_run_ops_guard must cache explicit durability policy for context_observer"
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
                .active_forwarders
                .lock()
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
                        "crawl": { "domain_keys": { "extra.test": "extra-group" } }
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
                .active_forwarders
                .lock()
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
        let (engine, dependencies) = build_coordinator_test_engine(
            &env,
            &runtime,
            &state,
            peer,
            Clock::paused(fixed_wall),
            72,
        );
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
        use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
        use goodfetch_engine::{RunIndex, tasks::TaskStarter};
        use goodfetch_protocol::connection::ProductVersion;
        use goodfetch_test_support::TestEnv;

        use super::handoff::{PublishMapHandler, SourceCleanup};
        use super::handoff_tests::idle_forwarder;
        use super::*;
        use crate::handoff::{DomainMove, PublishMapRequest};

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
        state.bind_store(UserStore::open(
            env.home().join("0.1").join(STORE.file()),
            &STORE,
            None,
            Arc::clone(&owner),
        ));
        state.remember_host_handles(
            || owner.blocking_threads(),
            None,
            || run_index,
            || paused_clock,
            || TaskStarter::clone(&owner),
        );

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
            .active_forwarders
            .lock()
            .insert(fwd_rec.map.slots[0].run_id.clone(), Arc::clone(&live_fwd));

        // 2c: active reconciler
        let recon_rec = make_record("prot-reconciler", 3);
        state.cache_record(recon_rec.clone());
        let _recon_rx = state.ensure_reconciler_channel(&recon_rec.crawl_id);

        // 2d: held live_map (strong_count > 1)
        let live_map_rec = make_record("prot-livemap", 4);
        state.cache_record(live_map_rec.clone());
        let _held_live_map =
            state.live_map_handle(&live_map_rec.crawl_id, live_map_rec.map.clone());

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
        state.active_forwarders.lock().insert(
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
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                .active_forwarders
                .lock()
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
                .active_forwarders
                .lock()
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
            .active_forwarders
            .lock()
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
            peer,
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
                "lead".to_owned(),
                LeadEpoch::new(1),
                serde_json::to_value(&cold_record).unwrap(),
            )
            .await
            .unwrap();
        prep_handler
            .handle(
                "lead".to_owned(),
                LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
            let remote_resp =
                send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
            let after_take =
                send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
            let after_unprep =
                send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
                    "lead".to_owned(),
                    LeadEpoch::new(1),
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
            let after_unreg =
                send_rpc(&mut writer, &mut lines, &req_id, "crawl.start", payload).await;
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
    async fn run_resume_replaces_forwarder_with_pending_outbox_without_poisoning_incomplete_forwards()
     {
        use goodfetch_engine::clock::Clock;
        use goodfetch_engine::transport::{self, Network};
        use goodfetch_memory_site::{MemorySite, Page};
        use goodfetch_sink::Sinks;
        use goodfetch_test_support::TestEnv;

        use super::handoff_tests::{ScriptedPeer, connect_and_hello, send_rpc};
        use super::*;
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
        let reported_incomplete =
            Arc::new(Mutex::new(Vec::<ReportIncompleteForwardRequest>::new()));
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
                        .extend(req.links.iter().map(|l| l.url.clone()));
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
                .active_forwarders
                .lock()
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
                &state_driver.active_forwarders.lock()[&p0],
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
                .active_forwarders
                .lock()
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
}
