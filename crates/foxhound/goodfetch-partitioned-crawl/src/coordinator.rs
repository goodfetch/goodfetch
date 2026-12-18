//! Partitioned crawl contribution to the engine (ADRs 0054, 0056, 0087,
//! 0095 and 0140).
//!
//! Size: the operation guards dispatch start, lifecycle and Dataset calls
//! against the same engine handles and fan out to the current Partitions.
//! The registry owns assignment changes. Peer handlers enter through the
//! same State as the guards.

mod forwarder;
mod handoff;
#[cfg(test)]
mod handoff_tests;
mod peer_handlers;
mod registry;
#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests use #[tokio::test] for async peer-handler harnesses"
)]
mod tests;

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
    RunIndex, give_scoped_limits,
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
    DatasetRecord, RECORD, RUN_RECORDS, RecordsRead, RunRecordsParams,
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
use self::peer_handlers::{
    ForwardLinksHandler, PrepareMemberHandler, ReadRecordsHandler, RegisterHandler,
    ReleaseMemberHandler, UnprepareMemberHandler, UnregisterHandler,
};
use self::registry::{
    CrawlRegistry, ForwardingUpdate, MemberStart, OpeningPartition, OpeningState, StartPhase,
    UnregisterOutcome, store_error,
};
use crate::aggregation::{
    aggregate_lifecycle, aggregate_reports_with_availability, refresh_yield_comparison,
    running_placeholder, sum_usage,
};
use crate::forwarding::PEER_FORWARD_LINKS;
use crate::handoff::{
    ForwardStatusRequest, ForwardStatusResponse, PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION,
    PEER_DRAIN_DOMAINS, PEER_FORWARD_STATUS, PEER_HANDOFF_DOMAIN, PEER_LIST_DOMAINS,
    PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP, PEER_REPORT_INCOMPLETE_FORWARD,
    PEER_REROUTE_ADOPTED_DOMAIN, PEER_RESOLVE_FORWARD_OWNER, PartitionAdoptHook,
    lookup_run_folder_in_index, trace_assign_initial, try_distinct_domains_in_run_file,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    self, FailedStartGuard, ForwardingIncompleteRecord, ForwardingSettlement,
    PartitionedCrawlRecord, RUN_STATE_TABLES, STORE, read_partition_limit_scopes,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

/// Response payload for `partition.read_records`.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ReadRecordsResponse {
    records: Vec<DatasetRecord>,
    #[serde(default)]
    has_more: bool,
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
    let coordinated = Arc::clone(state);
    contribution
        .with_local_run_coordinator(Arc::new(move |run_id| {
            coordinated.registry.read().known.contains_key(run_id)
        }))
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

fn append_departed_reports(record: &PartitionedCrawlRecord, reports: &mut Vec<RunReport>) -> bool {
    let mut member_report_unavailable = false;
    for archived in &record.departed {
        if let Some(report) = &archived.report {
            reports.push(report.clone());
        } else {
            member_report_unavailable = true;
            let mut placeholder = running_placeholder(
                &archived.run_id,
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(record.created_at).unwrap_or(0)),
                archived.usage.clone(),
            );
            placeholder.lifecycle = Lifecycle::Finished;
            reports.push(placeholder);
        }
    }
    member_report_unavailable
}

async fn handle_report(
    state: &Arc<State>,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let (current, unavailable) = wait_for_partitions(state, record, context, &peer).await?;
    let mut reports = Vec::with_capacity(current.map.slots.len() + current.departed.len());
    let mut member_report_unavailable = append_departed_reports(&current, &mut reports);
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
            member_report_unavailable = true;
            let usage = fetch_partition_usage(&peer, slot).await.unwrap_or_default();
            reports.push(running_placeholder(
                &slot.run_id,
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(record.created_at).unwrap_or(0)),
                usage,
            ));
        }
    }
    let mut aggregated = aggregate_reports_with_availability(
        &record.crawl_id,
        &reports,
        unavailable || member_report_unavailable,
    );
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
    refresh_yield_comparison(&mut aggregated);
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
    let mut reports = Vec::with_capacity(record.map.slots.len() + record.departed.len());
    let member_report_unavailable = append_departed_reports(record, &mut reports);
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
    Ok(aggregate_reports_with_availability(
        &record.crawl_id,
        &reports,
        member_report_unavailable,
    ))
}

async fn handle_fanout_report(
    record: &PartitionedCrawlRecord,
    method: &str,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let mut reports = Vec::with_capacity(record.map.slots.len() + record.departed.len());
    let member_report_unavailable = append_departed_reports(record, &mut reports);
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
    Ok(aggregate_reports_with_availability(
        &record.crawl_id,
        &reports,
        member_report_unavailable,
    ))
}

async fn handle_abort(
    record: &PartitionedCrawlRecord,
    params: RunAbortParams,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    let mut reports = Vec::with_capacity(record.map.slots.len() + record.departed.len());
    let member_report_unavailable = append_departed_reports(record, &mut reports);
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
    Ok(aggregate_reports_with_availability(
        &record.crawl_id,
        &reports,
        member_report_unavailable,
    ))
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

const PARTITION_RECORDS_PAGE: usize = 256;

async fn call_member_read_records(
    peer: &Arc<dyn GroupPeer>,
    slot: &PartitionSlot,
    req: &ReadRecordsRequest,
) -> Result<ReadRecordsResponse, CallError> {
    let payload = serde_json::to_value(req).expect("invariant: ReadRecordsRequest encodes");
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
            warm_member_host_handles(peer, &slot.member, &slot.peer_address, &slot.run_id).await;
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
    serde_json::from_value(raw).map_err(|error| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("decoding Partition records failed: {error}"),
        )
    })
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
            limit: None,
        };
        let resp = call_member_read_records(peer, slot, &req).await?;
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
    context.check_authority()?;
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
    context.check_authority()?;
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
    context.check_authority()?;
    if params.fresh && params.after.is_some() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`fresh` cannot be combined with `after`",
        ));
    }
    let peer = require_peer(context)?;
    let after = params.after.unwrap_or_default();
    let mut cursor = RecordsCursor {
        params: &params,
        context,
        after,
        union_number: 0,
        read: RecordsRead {
            count: 0,
            last: after,
        },
    };
    if !cursor.stream_departed(&record.departed).await? {
        return Ok(cursor.read);
    }
    for slot in &record.map.slots {
        if !cursor.stream_active_slot(&peer, slot).await? {
            return Ok(cursor.read);
        }
    }
    Ok(cursor.read)
}

struct RecordsCursor<'a> {
    params: &'a RunRecordsParams,
    context: &'a CallContext,
    after: u64,
    union_number: u64,
    read: RecordsRead,
}

enum SlotCredits {
    Credits(usize),
    SlotDone,
    Closed,
}

impl RecordsCursor<'_> {
    /// Streams departed-Partition archive records one credit at a time so
    /// nothing is buffered upfront and revocation stops delivery immediately.
    async fn stream_departed(
        &mut self,
        departed: &[crate::store::ArchivedPartition],
    ) -> Result<bool, CallError> {
        let stream = self.context.stream();
        let snapshot = stream.is_snapshot();
        for archived in departed {
            let Some(archived_records) = archived.records.get(&self.params.dataset) else {
                continue;
            };
            for archived_rec in archived_records {
                if let Some(want_wall) = self.params.wall
                    && archived_rec.provenance.wall.is_some() != want_wall
                {
                    continue;
                }
                self.union_number += 1;
                if self.union_number <= self.after {
                    continue;
                }
                if let Some(through) = self.params.through
                    && self.union_number > through
                {
                    return Ok(false);
                }
                if !snapshot {
                    let spent = stream.spend(1).await;
                    if spent == 0 {
                        return Ok(false);
                    }
                    if let Err(error) = self.context.check_authority() {
                        stream.refund(spent);
                        return Err(error);
                    }
                }
                let mut rec = archived_rec.clone();
                rec.number = self.union_number;
                let sent = stream.notify_record(RECORD, self.union_number, &rec).await;
                if !sent {
                    if !snapshot {
                        stream.refund(1);
                    }
                    return Ok(false);
                }
                self.read.count += 1;
                self.read.last = self.union_number;
            }
        }
        Ok(true)
    }

    /// Streams one active Partition credit-bounded page by page, fetching from
    /// members only once credits are held and reauthorizing after every pause
    /// and member RPC.
    async fn stream_active_slot(
        &mut self,
        peer: &Arc<dyn GroupPeer>,
        slot: &PartitionSlot,
    ) -> Result<bool, CallError> {
        let stream = self.context.stream();
        let snapshot = stream.is_snapshot();
        let mut slot_after = 0_u64;
        let mut slot_known_non_empty = false;
        loop {
            if self.union_number < self.after {
                let Some(next_after) = self.skip_slot_page(peer, slot, slot_after).await? else {
                    break;
                };
                slot_after = next_after;
                slot_known_non_empty = true;
                continue;
            }
            if let Some(through) = self.params.through
                && self.union_number >= through
            {
                return Ok(false);
            }
            let want = self
                .params
                .through
                .map_or(PARTITION_RECORDS_PAGE, |through| {
                    usize::try_from(through - self.union_number)
                        .unwrap_or(PARTITION_RECORDS_PAGE)
                        .min(PARTITION_RECORDS_PAGE)
                });
            let credits = match self
                .acquire_slot_credits(peer, slot, slot_after, slot_known_non_empty, want)
                .await?
            {
                SlotCredits::Credits(credits) => credits,
                SlotCredits::SlotDone => break,
                SlotCredits::Closed => return Ok(false),
            };
            let resp = self
                .fetch_slot_page(peer, slot, slot_after, credits)
                .await?;
            let mut sent_count = 0_usize;
            for mut rec in resp.records {
                slot_after = rec.number;
                self.union_number += 1;
                rec.number = self.union_number;
                if !stream.notify_record(RECORD, self.union_number, &rec).await {
                    if !snapshot {
                        stream.refund(credits.saturating_sub(sent_count));
                    }
                    return Ok(false);
                }
                sent_count += 1;
                self.read.count += 1;
                self.read.last = self.union_number;
            }
            if !snapshot {
                stream.refund(credits.saturating_sub(sent_count));
            }
            if !resp.has_more {
                break;
            }
            slot_known_non_empty = true;
        }
        Ok(true)
    }

    async fn skip_slot_page(
        &mut self,
        peer: &Arc<dyn GroupPeer>,
        slot: &PartitionSlot,
        slot_after: u64,
    ) -> Result<Option<u64>, CallError> {
        self.context.check_authority()?;
        let to_skip = usize::try_from(self.after - self.union_number)
            .unwrap_or(PARTITION_RECORDS_PAGE)
            .min(PARTITION_RECORDS_PAGE);
        let resp = call_member_read_records(
            peer,
            slot,
            &ReadRecordsRequest {
                run_id: slot.run_id.clone(),
                dataset: self.params.dataset.clone(),
                after: slot_after,
                through: None,
                wall: self.params.wall,
                limit: Some(to_skip),
            },
        )
        .await?;
        let next_after = resp.records.last().map_or(slot_after, |last| last.number);
        self.union_number = self
            .union_number
            .saturating_add(u64::try_from(resp.records.len()).unwrap_or(u64::MAX));
        Ok(resp.has_more.then_some(next_after))
    }

    async fn acquire_slot_credits(
        &self,
        peer: &Arc<dyn GroupPeer>,
        slot: &PartitionSlot,
        slot_after: u64,
        slot_known_non_empty: bool,
        want: usize,
    ) -> Result<SlotCredits, CallError> {
        let stream = self.context.stream();
        let snapshot = stream.is_snapshot();
        let credits = if snapshot {
            want
        } else {
            let immediate = stream.try_spend(want);
            if immediate > 0 {
                immediate
            } else {
                if !slot_known_non_empty {
                    // Probe with `limit: Some(0)` (0 records returned) so an
                    // empty trailing Partition does not stall an exact-credit
                    // reader at 0 credits.
                    self.context.check_authority()?;
                    let probe = call_member_read_records(
                        peer,
                        slot,
                        &ReadRecordsRequest {
                            run_id: slot.run_id.clone(),
                            dataset: self.params.dataset.clone(),
                            after: slot_after,
                            through: None,
                            wall: self.params.wall,
                            limit: Some(0),
                        },
                    )
                    .await?;
                    if !probe.has_more {
                        return Ok(SlotCredits::SlotDone);
                    }
                }
                stream.spend(want).await
            }
        };
        if credits == 0 {
            return Ok(SlotCredits::Closed);
        }
        if let Err(error) = self.context.check_authority() {
            if !snapshot {
                stream.refund(credits);
            }
            return Err(error);
        }
        Ok(SlotCredits::Credits(credits))
    }

    async fn fetch_slot_page(
        &self,
        peer: &Arc<dyn GroupPeer>,
        slot: &PartitionSlot,
        slot_after: u64,
        credits: usize,
    ) -> Result<ReadRecordsResponse, CallError> {
        let stream = self.context.stream();
        let snapshot = stream.is_snapshot();
        let resp = match call_member_read_records(
            peer,
            slot,
            &ReadRecordsRequest {
                run_id: slot.run_id.clone(),
                dataset: self.params.dataset.clone(),
                after: slot_after,
                through: None,
                wall: self.params.wall,
                limit: Some(credits),
            },
        )
        .await
        {
            Ok(resp) => resp,
            Err(error) => {
                if !snapshot {
                    stream.refund(credits);
                }
                return Err(error);
            }
        };
        if let Err(error) = self.context.check_authority() {
            if !snapshot {
                stream.refund(credits);
            }
            return Err(error);
        }
        Ok(resp)
    }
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
