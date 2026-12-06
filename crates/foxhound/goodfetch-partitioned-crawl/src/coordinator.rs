//! Partitioned crawl coordinator, operation guards, and mTLS peer-link
//! extension handlers (ADRs 0054, 0056, 0087, 0095 and 0140).
//!
//! Size: one concern, the Partitioned crawl coordinator contribution and its
//! peer-link RPC/extension handlers (`crawl.start`, `run.*`, `dataset.*`,
//! `partition.*`) kept together so every Partition fan-out, forwarder lifecycle,
//! and local/SQLite state transition shares one state registry.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_crawl::CrawlRuntime;
use goodfetch_crawl::partition::{
    DomainHandoffSnapshot, ForwardedItem, PartitionRouter, PartitionStartOptions,
};
use goodfetch_dataset::Query;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::run::{run_id, run_layer, settings_error};
use goodfetch_engine::settings::Opening;
use goodfetch_engine::tasks::BlockingThreads;
use goodfetch_engine::{
    Answered, CallContext, CallError, Contribution, GroupMembershipContext, GroupMembershipHook,
    GroupPeer, Guard, PeerExtensionAnswer, PeerExtensionHandler, RunIndex, give_scoped_limits,
};
use goodfetch_frontier::{DomainKeys, host_of};
use goodfetch_protocol::catalog::{Operation, Product};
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
    Checkpoint, Lifecycle, LimitScope, RUN_ABORT, RUN_NOT_FOUND, RUN_PROGRESS_READ, RUN_REPORT,
    RUN_STOP, RUN_USAGE, RunAbortParams, RunId, RunParams, RunProgress, RunProgressParams,
    RunReport, RunStarted, RunStopParams, RunUsage, StartedAs,
};
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_protocol::settings::{RunOrigin, SESSION_SOURCE, TIMEOUT_RUN};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::aggregation::{aggregate_lifecycle, aggregate_reports, running_placeholder, sum_usage};
use crate::forwarding::{
    CreditWindow, ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, PEER_FORWARD_LINKS,
    classify_incoming,
};
use crate::handoff::{
    ActivateDomainRequest, ArchivePartitionRequest, DrainDomainsRequest, DrainDomainsResponse,
    EndedSourceError, HandoffDomainRequest, HandoffDomainResponse, ListDomainsRequest,
    ListDomainsResponse, PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION, PEER_DRAIN_DOMAINS,
    PEER_HANDOFF_DOMAIN, PEER_LIST_DOMAINS, PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP,
    PartitionAdoptHook, PublishMapRequest, RemoveMemberMapRequest, RemoveMemberMapResponse,
    TransferredRefetchStop, compute_moves, distinct_domains_in_run_file, map_with_added_member,
    map_without_member, read_ended_domain_snapshots, remove_ended_domain_state, trace_ack_handoff,
    trace_admit_domain, trace_assign_initial, trace_drain_inflight, trace_fence_domain,
    trace_finish_fetch, trace_publish_map, trace_reroute_forward, trace_send_handoff,
    trace_start_fetch, try_distinct_domains_in_run_file,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    self, ArchivedPartition, PartitionedCrawlRecord, RUN_STATE_TABLES, STORE,
    read_partition_limit_scopes, write_partition_membership,
};
use crate::sync::{Mutex, RwLock};
use crate::validation::{
    PartitionedStartCheck, ValidatedPartitions, check_session_source_for_partitions,
    validate_and_select,
};

/// Peer extension method that persists & caches a [`PartitionedCrawlRecord`].
const PEER_REGISTER: &str = "partition.register";
/// Peer extension method that prepares a target Group member to start a
/// Partition Run with its own `PartitionMap` and initial seeds.
const PEER_PREPARE_MEMBER: &str = "partition.prepare_member";
/// Peer extension method that reads committed Dataset Records from a local
/// Partition's run file so `run.records` returns the union across Partitions.
const PEER_READ_RECORDS: &str = "partition.read_records";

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

/// Retry backoff when forwarding links to a peer fails transiently.
const FORWARD_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Bounded channel capacity between Run-state admission and the per-Partition
/// peer-link forwarder task (`STYLE.md` bounded channels).
const FORWARDER_CHANNEL_CAPACITY: usize = 128;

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

/// Result of installing a transferred domain snapshot on a receiving Partition.
enum HandoffInstall {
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
        run_epoch: u64,
        snapshots: Vec<DomainHandoffSnapshot>,
    },
}

/// Source-side post-ack cleanup metadata for a single handoff batch.
enum SourceCleanup {
    Live,
    Ended { run_file: PathBuf, run_epoch: u64 },
}

/// Lazily populated handles to the host engine, grouped under one lock so
/// first-call initialization updates them together without holding strong
/// `EngineContext` or `Runs` references.
#[derive(Default)]
struct HostHandles {
    /// Tracked blocking threads handle from the engine's task owner (no strong
    /// `EngineContext` or `Runs` reference, so no shutdown `Arc` cycle).
    blocking: Option<BlockingThreads>,
    /// Path to this engine's per-major `partitioned-crawls.sqlite` (populated
    /// lazily from `EngineContext::home()` on first call).
    store_path: Option<PathBuf>,
    /// Weak handle to the engine's `GroupPeer` (never strong, avoiding any
    /// `EngineContext <-> State` shutdown `Arc` cycle).
    peer_weak: Option<Weak<dyn GroupPeer>>,
    /// Local Run index handle for moving Wall allowance refetch stops
    /// (ADR 0052 and 0054; holds no `EngineContext`).
    run_index: Option<RunIndex>,
    /// Engine clock for deterministic retry and commit-wait sleeps (ADR 0059).
    clock: Option<Clock>,
}

/// Logically coupled in-memory Partitioned crawl and local Partition metadata,
/// kept under one `RwLock` so `cache_record`, reverse lookups, and domain
/// queries observe a single consistent snapshot without nested locks.
#[derive(Default)]
struct CrawlRegistry {
    /// Known Partitioned crawls keyed by Partitioned crawl ID.
    known: BTreeMap<RunId, PartitionedCrawlRecord>,
    /// Reverse lookup from a Partition's Run ID to `(crawl_id, partition_index)`.
    by_partition_run: BTreeMap<RunId, (RunId, u32)>,
    /// Pending Partition start preparations keyed by Partition Run ID.
    prepared: BTreeMap<RunId, PreparedPartition>,
    /// Local Partition run folders keyed by Partition Run ID (for read-only
    /// Dataset reads after a Partition finishes).
    run_folders: BTreeMap<RunId, PathBuf>,
    /// Domain-key settings cached per Partition Run ID so resume preserves them.
    domain_keys: BTreeMap<RunId, Arc<DomainKeys>>,
    /// Shared live `PartitionMap` handles per Partitioned crawl ID so
    /// membership changes atomically update every live router and forwarder.
    live_maps: BTreeMap<RunId, Arc<RwLock<Arc<PartitionMap>>>>,
    /// Start parameters cached on the Lead Daemon so a newly added Group
    /// member can start a new Partition for any running Partitioned crawl.
    start_params: BTreeMap<RunId, CrawlStartParams>,
    /// Known domain keys seen/seeded for each Partitioned crawl (used when a
    /// Group member joins to hold incoming moving domains on the new Partition).
    known_domains: BTreeMap<RunId, BTreeSet<String>>,
    /// `(target_run_id, domain_key, map_epoch)` triples already activated by
    /// `ActivateDomainHandler` so retried/fallback activations stay idempotent
    /// and never emit duplicate `admit_domain` transitions (ADR 0054).
    activated_domains: BTreeSet<(RunId, String, u64)>,
}

/// Shared state of the Partitioned crawl contribution on one engine instance.
///
/// Holds NO strong `EngineContext` or `Runs` handles so shutdown never forms an
/// `Arc` cycle.
struct State {
    runtime: CrawlRuntime,
    /// Lazily populated engine handles (`blocking`, `store_path`, `peer_weak`,
    /// `run_index`).
    host: Mutex<HostHandles>,
    /// Serializes one-time startup hydration from `partitioned-crawls.sqlite`
    /// without holding `registry` during SQLite I/O.
    hydrated: Mutex<bool>,
    /// In-memory Partitioned crawl records, live map handles, preparations,
    /// run folders, domain keys, and activated domains.
    registry: RwLock<CrawlRegistry>,
}

impl State {
    fn new(runtime: CrawlRuntime) -> Self {
        Self {
            runtime,
            host: Mutex::new(HostHandles::default()),
            hydrated: Mutex::new(false),
            registry: RwLock::new(CrawlRegistry::default()),
        }
    }

    fn record_activated(&self, run_id: &RunId, domain_key: &str, map_epoch: u64) -> bool {
        self.registry.write().activated_domains.insert((
            run_id.clone(),
            domain_key.to_owned(),
            map_epoch,
        ))
    }

    fn live_map_handle(
        &self,
        crawl_id: &RunId,
        initial: PartitionMap,
    ) -> Arc<RwLock<Arc<PartitionMap>>> {
        let mut registry = self.registry.write();
        Arc::clone(
            registry
                .live_maps
                .entry(crawl_id.clone())
                .or_insert_with(|| Arc::new(RwLock::new(Arc::new(initial)))),
        )
    }

    fn record_domains(&self, crawl_id: &RunId, domains: impl IntoIterator<Item = String>) {
        self.registry
            .write()
            .known_domains
            .entry(crawl_id.clone())
            .or_default()
            .extend(domains);
    }

    fn known_domains_of(&self, crawl_id: &RunId) -> Vec<String> {
        let (mut set, folders) = {
            let registry = self.registry.read();
            let set: BTreeSet<String> = registry
                .known_domains
                .get(crawl_id)
                .cloned()
                .unwrap_or_default();
            let folders: Vec<PathBuf> = registry
                .known
                .get(crawl_id)
                .map(|record| {
                    record
                        .map
                        .slots
                        .iter()
                        .filter_map(|slot| registry.run_folders.get(&slot.run_id).cloned())
                        .collect()
                })
                .unwrap_or_default();
            (set, folders)
        };
        for folder in folders {
            set.extend(distinct_domains_in_run_file(&folder.join("run.sqlite")));
        }
        set.into_iter().collect()
    }

    fn peer(&self) -> Option<Arc<dyn GroupPeer>> {
        self.host.lock().peer_weak.as_ref().and_then(Weak::upgrade)
    }

    fn run_index(&self) -> Option<RunIndex> {
        self.host.lock().run_index.clone()
    }

    fn handoff_handles(&self) -> Option<(Arc<dyn GroupPeer>, RunIndex, Clock)> {
        let host = self.host.lock();
        let peer = host.peer_weak.as_ref().and_then(Weak::upgrade)?;
        let run_index = host.run_index.clone()?;
        let clock = host.clock?;
        Some((peer, run_index, clock))
    }

    fn cache_record(&self, record: PartitionedCrawlRecord) {
        let new_map = record.map.clone();
        let live_map = {
            let mut registry = self.registry.write();
            let live_map = registry.live_maps.get(&record.crawl_id).cloned();
            if let Some(params) = &record.start_params {
                registry
                    .start_params
                    .insert(record.crawl_id.clone(), params.clone());
            }
            if !record.known_domains.is_empty() {
                registry
                    .known_domains
                    .entry(record.crawl_id.clone())
                    .or_default()
                    .extend(record.known_domains.iter().cloned());
            }
            let dk = (!record.domain_keys.is_empty())
                .then(|| Arc::new(DomainKeys::new(record.domain_keys.clone())));
            for slot in &record.map.slots {
                registry.by_partition_run.insert(
                    slot.run_id.clone(),
                    (record.crawl_id.clone(), slot.partition),
                );
                if let Some(ref dk) = dk {
                    registry
                        .domain_keys
                        .insert(slot.run_id.clone(), Arc::clone(dk));
                }
            }
            registry.known.insert(record.crawl_id.clone(), record);
            live_map
        };
        if let Some(handle) = live_map {
            let mut slot = handle.write();
            if new_map.map_epoch >= slot.map_epoch {
                *slot = Arc::new(new_map);
            }
        }
    }

    fn remember_host_handles(
        &self,
        store_path: impl FnOnce() -> PathBuf,
        blocking: impl FnOnce() -> BlockingThreads,
        peer: Option<&Arc<dyn GroupPeer>>,
        run_index: impl FnOnce() -> RunIndex,
        clock: impl FnOnce() -> Clock,
    ) -> Option<PathBuf> {
        let mut host = self.host.lock();
        if host.store_path.is_none() {
            host.store_path = Some(store_path());
        }
        if host.blocking.is_none() {
            host.blocking = Some(blocking());
        }
        if let Some(peer) = peer {
            host.peer_weak = Some(Arc::downgrade(peer));
        }
        if host.run_index.is_none() {
            host.run_index = Some(run_index());
        }
        if host.clock.is_none() {
            host.clock = Some(clock());
        }
        host.store_path.clone()
    }

    fn remember_store_path(&self, context: &CallContext) -> Option<PathBuf> {
        let peer = context.engine().group_peer();
        self.remember_host_handles(
            || {
                context
                    .engine()
                    .home()
                    .per_major(&context.identity().product_version)
                    .join(STORE.file())
            },
            || context.engine().task_starter().blocking_threads(),
            peer.as_ref(),
            || context.engine().run_index().clone(),
            || context.engine().clock(),
        )
    }

    fn remember_membership_context(&self, ctx: &GroupMembershipContext) {
        let _ = self.remember_host_handles(
            || ctx.home.per_major(&ctx.product_version).join(STORE.file()),
            || ctx.task_starter.blocking_threads(),
            Some(&ctx.peer),
            || ctx.run_index.clone(),
            || ctx.clock,
        );
    }

    /// Ensures `known` is hydrated from the local `partitioned-crawls.sqlite`
    /// after a Daemon restart so guards see persisted Partitioned crawl IDs
    /// synchronously.
    fn hydrate_if_needed(&self, context: &CallContext) {
        let path = self.remember_store_path(context);
        let mut hydrated = self.hydrated.lock();
        if *hydrated {
            return;
        }
        *hydrated = true;
        let Some(path) = path else {
            return;
        };
        if !path.exists() {
            return;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "the Partitioned crawl store opens a one-off read-only connection to hydrate at startup (ADR 0138)"
        )]
        if let Ok(conn) = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            && let Ok(mut stmt) = conn.prepare("SELECT record_json FROM partitioned_crawls")
            && let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0))
        {
            for raw in rows.flatten() {
                if let Ok(record) = serde_json::from_str::<PartitionedCrawlRecord>(&raw) {
                    self.cache_record(record);
                }
            }
        }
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

    fn persist_local_sqlite(&self, record: &PartitionedCrawlRecord) {
        let path = self.host.lock().store_path.clone();
        let Some(path) = path else {
            return;
        };
        if let Ok(conn) = Connection::open(&path) {
            for stmt in store::STORE_STATEMENTS {
                let _ = conn.execute_batch(stmt);
            }
            let record_json =
                serde_json::to_string(record).expect("invariant: PartitionedCrawlRecord encodes");
            if let Ok(mut stmt) = conn.prepare_cached(
                "INSERT INTO partitioned_crawls (crawl_id, record_json, created_at)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (crawl_id) DO UPDATE SET record_json = excluded.record_json",
            ) {
                let _ = stmt.execute((record.crawl_id.as_str(), record_json, record.created_at));
            }
        }
    }

    fn attach_forwarder(
        &self,
        target: ForwarderTarget,
        peer: Arc<dyn GroupPeer>,
        context: &CallContext,
        register: bool,
    ) -> Arc<dyn PartitionRouter> {
        let run_id = target.local_run_id.clone();
        let router: Arc<dyn PartitionRouter> =
            spawn_forwarder(target, self.runtime.clone(), peer, context);
        if register {
            self.runtime.register_router(run_id, Arc::clone(&router));
        }
        router
    }

    async fn admit_forwarded(&self, run_id: &RunId, seeds: Vec<Seed>) -> Result<usize, CallError> {
        self.runtime.admit_forwarded(run_id, seeds).await
    }

    async fn hold_incoming_domains_if_live(&self, run_id: &RunId, domains: Vec<String>) {
        if self.runtime.is_live(run_id).await {
            let _ = self.runtime.hold_incoming_domains(run_id, domains).await;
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
    ) -> Result<(), CallError> {
        match self.runtime.unfence_domains(run_id, vec![domain_key]).await {
            Ok(()) => Ok(()),
            Err(error) if error.code() == RUN_NOT_FOUND.name => Ok(()),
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
        let folder = match self.live_folder(run_id).await {
            Some(folder) => Some(folder),
            None => self.resolve_run_folder(run_id),
        };
        let Some(folder) = folder else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                format!("cannot resolve run folder for `{run_id}`"),
            ));
        };
        let run_file = folder.join(RUN_FILE);
        let path_for_error = run_file.clone();
        self.run_blocking(move || try_distinct_domains_in_run_file(&run_file))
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

    async fn seal_and_list_domains(&self, run_id: &RunId) -> Vec<String> {
        self.try_seal_and_list_domains(run_id)
            .await
            .unwrap_or_default()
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

    fn insert_prepared(&self, prepared: PreparedPartition) {
        self.registry
            .write()
            .prepared
            .insert(prepared.run_id.clone(), prepared);
    }

    fn take_prepared(&self, run_id: &RunId) -> Option<PreparedPartition> {
        self.registry.write().prepared.remove(run_id)
    }

    fn domain_keys_for(
        &self,
        record: &PartitionedCrawlRecord,
        run_id: &RunId,
        settings: &Map<String, Value>,
    ) -> Arc<DomainKeys> {
        let mut overrides = record.domain_keys.clone();
        if let Some(map) = settings
            .get("crawl")
            .and_then(|c| c.get("domain_keys"))
            .and_then(Value::as_object)
        {
            for (host, key) in map {
                if let Some(key_str) = key.as_str() {
                    overrides.insert(host.clone(), key_str.to_owned());
                }
            }
        }
        if !overrides.is_empty() {
            let resolved = Arc::new(DomainKeys::new(overrides));
            self.set_domain_keys(run_id.clone(), Arc::clone(&resolved));
            return resolved;
        }
        self.registry
            .read()
            .domain_keys
            .get(run_id)
            .cloned()
            .unwrap_or_else(|| Arc::new(DomainKeys::default()))
    }

    fn set_domain_keys(&self, run_id: RunId, domain_keys: Arc<DomainKeys>) {
        self.registry
            .write()
            .domain_keys
            .insert(run_id, domain_keys);
    }

    fn ensure_run_folder(&self, run_id: RunId, fallback_folder: PathBuf) {
        self.registry
            .write()
            .run_folders
            .entry(run_id)
            .or_insert(fallback_folder);
    }

    fn set_run_folder(&self, run_id: RunId, folder: PathBuf) {
        self.registry.write().run_folders.insert(run_id, folder);
    }

    fn run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        self.registry.read().run_folders.get(run_id).cloned()
    }

    fn resolve_run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        if let Some(folder) = self.run_folder(run_id) {
            return Some(folder);
        }
        self.host
            .lock()
            .store_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(|per_major| per_major.join(RUNS).join(run_id.as_str()))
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
        self.registry.read().start_params.get(crawl_id).cloned()
    }

    fn set_start_params(&self, crawl_id: RunId, params: CrawlStartParams) {
        self.registry.write().start_params.insert(crawl_id, params);
    }
}

/// Live [`PartitionRouter`] sharing an atomically updatable [`PartitionMap`]
/// across `partition_map_epoch` changes (ADR 0054 and ADR 0140, F3).
#[derive(Debug)]
struct LivePartitionRouter {
    local_partition: u32,
    member_name: String,
    map: Arc<RwLock<Arc<PartitionMap>>>,
    domain_keys: Arc<DomainKeys>,
    outbound: mpsc::Sender<Vec<ForwardedItem>>,
    /// Per-domain active fetch count so `goodfetch::partition` `start_fetch` /
    /// `finish_fetch` transitions match `PartitionHandoff.tla`'s set-valued
    /// `inFlight[d]` (`0 -> 1` emits `start_fetch`, `1 -> 0` emits `finish_fetch`).
    active_fetches: Mutex<BTreeMap<String, usize>>,
}

impl LivePartitionRouter {
    fn current_map(&self) -> Arc<PartitionMap> {
        Arc::clone(&self.map.read())
    }
}

impl PartitionRouter for LivePartitionRouter {
    fn map_epoch(&self) -> u64 {
        self.current_map().map_epoch
    }

    fn route_url(&self, url: &str) -> Option<(String, u32)> {
        let host = host_of(url);
        if host.is_empty() {
            return None;
        }
        let domain_key = self.domain_keys.key(host);
        let map = self.current_map();
        let owner = map.owner_of(&domain_key);
        if owner.partition == self.local_partition {
            None
        } else {
            Some((domain_key, owner.partition))
        }
    }

    fn forward(&self, items: Vec<ForwardedItem>) {
        if items.is_empty() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            if let Err(mpsc::error::TrySendError::Full(items)) = self.outbound.try_send(items) {
                tracing::warn!(
                    partition = self.local_partition,
                    dropped = items.len(),
                    "bounded forwarder channel full on inline runtime"
                );
            }
        } else {
            let _ = self.outbound.blocking_send(items);
        }
    }

    fn on_start_fetch(&self, domain_key: &str) {
        let mut counts = self.active_fetches.lock();
        let count = counts.entry(domain_key.to_owned()).or_insert(0);
        if *count == 0 {
            trace_start_fetch(domain_key, &self.member_name);
        }
        *count = count.saturating_add(1);
    }

    fn on_finish_fetch(&self, domain_key: &str) {
        let mut counts = self.active_fetches.lock();
        if let Some(count) = counts.get_mut(domain_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(domain_key);
                trace_finish_fetch(domain_key, &self.member_name);
            }
        }
    }
}

struct ForwarderTarget {
    crawl_id: RunId,
    local_partition: u32,
    local_run_id: RunId,
    map: Arc<RwLock<Arc<PartitionMap>>>,
    domain_keys: Arc<DomainKeys>,
}

/// Spawns the per-Partition bounded credit-based at-least-once link forwarder
/// task on `context.engine().task_starter()`.
fn spawn_forwarder(
    target: ForwarderTarget,
    runtime: CrawlRuntime,
    peer: Arc<dyn GroupPeer>,
    context: &CallContext,
) -> Arc<LivePartitionRouter> {
    let (tx, mut rx) = mpsc::channel::<Vec<ForwardedItem>>(FORWARDER_CHANNEL_CAPACITY);
    let router = Arc::new(LivePartitionRouter {
        local_partition: target.local_partition,
        member_name: peer.member_name().to_owned(),
        map: Arc::clone(&target.map),
        domain_keys: Arc::clone(&target.domain_keys),
        outbound: tx,
        active_fetches: Mutex::new(BTreeMap::new()),
    });
    let starter = context.engine().task_starter().clone();
    let clock = context.engine().clock();
    let task_starter = starter.clone();
    starter.spawn(async move {
        let mut windows: BTreeMap<u32, CreditWindow> = BTreeMap::new();
        loop {
            tokio::select! {
                () = task_starter.cancelled() => return,
                batch = rx.recv() => {
                    let Some(mut pending_items) = batch else {
                        return;
                    };
                    // Coalesce any already-queued outbound batches so links
                    // discovered in one commit batch together per target and
                    // cannot head-of-line block behind another target's retry.
                    while let Ok(more) = rx.try_recv() {
                        pending_items.extend(more);
                    }
                    loop {
                        let map = Arc::clone(&target.map.read());
                        let mut overflow = enqueue_outbound_items(&mut windows, pending_items, &map);
                        let forwarder_ctx = ForwarderDrainContext {
                            target: &target,
                            runtime: &runtime,
                            peer: &peer,
                            clock: &clock,
                            starter: &task_starter,
                        };
                        if !drain_outbound_windows(
                            &mut windows,
                            &mut rx,
                            &mut overflow,
                            &forwarder_ctx,
                        )
                        .await
                        {
                            return;
                        }
                        if overflow.is_empty() {
                            break;
                        }
                        pending_items = overflow;
                    }
                }
            }
        }
    });
    router
}

fn enqueue_outbound_items(
    windows: &mut BTreeMap<u32, CreditWindow>,
    items: Vec<ForwardedItem>,
    map: &PartitionMap,
) -> Vec<ForwardedItem> {
    let mut overflow = Vec::new();
    for item in items {
        let target = map.owner_of(&item.domain_key).partition;
        let window = windows.entry(target).or_default();
        let link = ForwardedLink {
            url: item.url.clone(),
            label: item.label.clone(),
            payload: item.payload.clone(),
            method: item.method.clone(),
            body: item.body.clone(),
            key: item.key.clone(),
            priority: item.priority,
            forefront: item.forefront,
            domain_key: item.domain_key.clone(),
        };
        if window.push(link).is_err() {
            overflow.push(item);
        }
    }
    overflow
}

struct ForwarderDrainContext<'a> {
    target: &'a ForwarderTarget,
    runtime: &'a CrawlRuntime,
    peer: &'a Arc<dyn GroupPeer>,
    clock: &'a goodfetch_engine::clock::Clock,
    starter: &'a goodfetch_engine::tasks::TaskStarter,
}

fn absorb_ready_outbound(
    windows: &mut BTreeMap<u32, CreditWindow>,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    deferred: &mut Vec<ForwardedItem>,
    map: &PartitionMap,
) {
    if !deferred.is_empty() {
        return;
    }
    while !windows.values().any(CreditWindow::is_full) {
        match rx.try_recv() {
            Ok(more) => {
                let extra = enqueue_outbound_items(windows, more, map);
                if !extra.is_empty() {
                    deferred.extend(extra);
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn reclassify_removed_target(
    windows: &mut BTreeMap<u32, CreditWindow>,
    target: u32,
    local_partition: u32,
    map: &PartitionMap,
) {
    if let Some(mut stale) = windows.remove(&target) {
        while let Some(batch) = stale.take_batch() {
            for link in batch {
                let next_owner = map.owner_of(&link.domain_key).partition;
                if next_owner != local_partition {
                    let _ = windows.entry(next_owner).or_default().push(link);
                }
            }
            stale.acknowledge(64);
        }
    }
}

async fn drain_outbound_windows(
    windows: &mut BTreeMap<u32, CreditWindow>,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    deferred: &mut Vec<ForwardedItem>,
    ctx: &ForwarderDrainContext<'_>,
) -> bool {
    let crawl_id = &ctx.target.crawl_id;
    let local_partition = ctx.target.local_partition;
    let local_run_id = &ctx.target.local_run_id;
    let map_handle = &ctx.target.map;
    let runtime = ctx.runtime;
    let peer = ctx.peer;
    let clock = ctx.clock;
    let starter = ctx.starter;
    let mut not_live_streak: BTreeMap<u32, u32> = BTreeMap::new();
    loop {
        let map = Arc::clone(&map_handle.read());
        absorb_ready_outbound(windows, rx, deferred, &map);
        let mut any_sent = false;
        let mut any_failed = false;
        let targets: Vec<u32> = windows.keys().copied().collect();
        for target in targets {
            let Some(slot) = map.slot(target) else {
                reclassify_removed_target(windows, target, local_partition, &map);
                continue;
            };
            let Some(window) = windows.get_mut(&target) else {
                continue;
            };
            let Some(links) = window.take_batch() else {
                continue;
            };
            any_sent = true;
            let run_epoch = runtime.live_run_epoch(local_run_id).await.unwrap_or(1);
            let req = ForwardLinksRequest {
                partitioned_crawl_id: crawl_id.clone(),
                target_partition: slot.partition,
                target_run_id: slot.run_id.clone(),
                sender_partition: local_partition,
                sender_run_epoch: run_epoch,
                partition_map_epoch: map.map_epoch,
                credits_requested: u32::try_from(links.len()).unwrap_or(16),
                links,
            };
            let payload =
                serde_json::to_value(&req).expect("invariant: ForwardLinksRequest encodes");
            match peer
                .call_member_extension(
                    slot.member.clone(),
                    slot.peer_address.clone(),
                    PEER_FORWARD_LINKS.to_owned(),
                    payload,
                )
                .await
            {
                Ok(raw) => {
                    not_live_streak.remove(&target);
                    let granted = serde_json::from_value::<ForwardLinksResponse>(raw)
                        .map_or(16, |resp| resp.credits_granted);
                    window.acknowledge(granted);
                }
                Err(error) => {
                    let msg = error.to_string();
                    if msg.contains("run_not_found") {
                        let streak = not_live_streak.entry(target).or_insert(0);
                        *streak += 1;
                        if *streak >= 3 {
                            tracing::debug!(
                                %crawl_id,
                                target,
                                "target Partition Run has ended; dropping undeliverable links"
                            );
                            window.acknowledge(0);
                            continue;
                        }
                    }
                    tracing::debug!(
                        %crawl_id,
                        target,
                        %error,
                        "forwarded link batch failed; requeuing for at-least-once delivery"
                    );
                    window.fail_in_flight();
                    any_failed = true;
                }
            }
        }
        if any_failed {
            tokio::select! {
                () = starter.cancelled() => return false,
                () = clock.sleep(FORWARD_RETRY_DELAY) => {}
            }
        }
        if !any_sent || !windows.values().any(CreditWindow::has_unacked) {
            return true;
        }
    }
}

/// What Foxhound's Partitioned crawl crate adds to the engine (ADRs 0054,
/// 0087 and 0088).
pub fn contribution(runtime: CrawlRuntime) -> Contribution {
    let state = Arc::new(State::new(runtime));
    let crawl_start_guard = build_crawl_start_guard(Arc::clone(&state));
    let run_ops_guard = build_run_ops_guard(Arc::clone(&state));

    Contribution::new("goodfetch-partitioned-crawl")
        .with_user_store(&STORE)
        .with_run_state_tables(RUN_STATE_TABLES)
        .with_limit_scope_reader(Arc::new(read_partition_limit_scopes))
        .with_peer_extension(PEER_REGISTER, Arc::new(RegisterHandler(Arc::clone(&state))))
        .with_peer_extension(
            PEER_PREPARE_MEMBER,
            Arc::new(PrepareMemberHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_FORWARD_LINKS,
            Arc::new(ForwardLinksHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_READ_RECORDS,
            Arc::new(ReadRecordsHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_PUBLISH_MAP,
            Arc::new(PublishMapHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_DRAIN_DOMAINS,
            Arc::new(DrainDomainsHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_HANDOFF_DOMAIN,
            Arc::new(HandoffDomainHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_ACTIVATE_DOMAIN,
            Arc::new(ActivateDomainHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_REMOVE_MEMBER_MAP,
            Arc::new(RemoveMemberMapHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_LIST_DOMAINS,
            Arc::new(ListDomainsHandler(Arc::clone(&state))),
        )
        .with_peer_extension(
            PEER_ARCHIVE_PARTITION,
            Arc::new(ArchivePartitionHandler(Arc::clone(&state))),
        )
        .with_group_membership_hook(Arc::new(PartitionMembershipHook(Arc::clone(&state))))
        .with_run_adopt_hook(Arc::new(PartitionAdoptHook))
        .with_operation_guard(&[CRAWL_START.name], crawl_start_guard)
        .with_operation_guard(PARTITIONED_RUN_OPS, run_ops_guard)
}

fn build_crawl_start_guard(crawl_start_state: Arc<State>) -> Guard {
    Arc::new(move |_op, _params, typed, context| {
        crawl_start_state.hydrate_if_needed(context);
        let params = typed.get::<CrawlStartParams>()?.clone();

        // Case A: Prepared Partition member start triggered by coordinator.
        if let Some(id_str) = params.run_id.as_deref()
            && let Ok(parsed_id) = RunId::parse(id_str)
            && let Some(prepared) = crawl_start_state.take_prepared(&parsed_id)
        {
            let state = Arc::clone(&crawl_start_state);
            let context = context.clone();
            return Some(Box::pin(async move {
                let started = Box::pin(start_prepared_partition(
                    state,
                    prepared,
                    params,
                    context.clone(),
                ))
                .await?;
                Answered::encode(&context, &started)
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
        run_ops_state.hydrate_if_needed(context);

        // On `run.resume` for an individual Partition Run, re-attach its
        // PartitionRouter synchronously before letting the normal `run.resume`
        // handler run.
        if op.name == "run.resume"
            && let Some(params) = typed.get::<RunResumeParams>()
            && let Some((record, partition_idx)) = run_ops_state.partition_of(&params.run_id)
            && let Some(peer) = context.engine().group_peer()
        {
            reattach_partition_router(&run_ops_state, params, record, partition_idx, peer, context);
            return None;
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

fn reattach_partition_router(
    state: &State,
    params: &RunResumeParams,
    record: PartitionedCrawlRecord,
    partition_idx: u32,
    peer: Arc<dyn GroupPeer>,
    context: &CallContext,
) {
    let run_id = params.run_id.clone();
    let domain_keys = state.domain_keys_for(&record, &run_id, &params.settings);
    let map_handle = state.live_map_handle(&record.crawl_id, record.map);
    let _router = state.attach_forwarder(
        ForwarderTarget {
            crawl_id: record.crawl_id,
            local_partition: partition_idx,
            local_run_id: run_id.clone(),
            map: map_handle,
            domain_keys,
        },
        peer,
        context,
        true,
    );
    let fallback_folder = context
        .engine()
        .home()
        .per_major(&context.identity().product_version)
        .join("runs")
        .join(run_id.as_str());
    state.ensure_run_folder(run_id, fallback_folder);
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
            let progress = handle_progress(&record, &context).await?;
            Answered::encode(&context, &progress)
        })),
        name if name == RUN_STOP.name => {
            let params = typed.get::<RunStopParams>()?.clone();
            Some(Box::pin(async move {
                let report = handle_stop(&record, params, &context).await?;
                Answered::encode(&context, &report)
            }))
        }
        name if name == RUN_PAUSE.name => Some(Box::pin(async move {
            let report = handle_fanout_report(&record, RUN_PAUSE.name, &context).await?;
            Answered::encode(&context, &report)
        })),
        name if name == RUN_ABORT.name => {
            let params = typed.get::<RunAbortParams>()?.clone();
            Some(Box::pin(async move {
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
                let started = handle_resume(&record, params, &context).await?;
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
            state.persist_local_sqlite(&record);
            state.cache_record(record);
            Ok(json!({ "ok": true }))
        })
    }
}

struct PrepareMemberHandler(Arc<State>);

impl PeerExtensionHandler for PrepareMemberHandler {
    fn handle(
        &self,
        _sender_member: String,
        _lead_epoch: LeadEpoch,
        payload: Value,
    ) -> PeerExtensionAnswer {
        let state = Arc::clone(&self.0);
        Box::pin(async move {
            let prepared: PreparedPartition = serde_json::from_value(payload).map_err(|error| {
                CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    format!("invalid `partition.prepare_member` payload: {error}"),
                )
            })?;
            state.insert_prepared(prepared);
            Ok(json!({ "ok": true }))
        })
    }
}

struct ForwardLinksHandler(Arc<State>);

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
            let current_record = state.get_known(&req.partitioned_crawl_id);
            let current_map_epoch = current_record
                .as_ref()
                .map_or(req.partition_map_epoch, |r| r.map.map_epoch);

            let (local_links, reroute) = if let Some(record) = &current_record {
                classify_incoming(&record.map, req.target_partition, req.links)
            } else {
                (req.links, BTreeMap::new())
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
            // Re-route links whose domain key this Partition no longer owns
            // under the current `PartitionMap` (ADR 0054).
            let mut rerouted = 0_usize;
            if let Some(record) = &current_record
                && let Some(peer) = state.peer()
            {
                let from_member = peer.member_name().to_owned();
                for (next_partition, links) in reroute {
                    let Some(target_slot) = record.map.slot(next_partition) else {
                        continue;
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
                    let payload = serde_json::to_value(&reroute_req)
                        .expect("invariant: ForwardLinksRequest encodes");
                    peer.call_member_extension(
                        target_slot.member.clone(),
                        target_slot.peer_address.clone(),
                        PEER_FORWARD_LINKS.to_owned(),
                        payload,
                    )
                    .await?;
                    rerouted += count;
                }
            } else {
                rerouted = reroute.values().map(Vec::len).sum();
            }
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

struct PublishMapHandler(Arc<State>);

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

struct DrainDomainsHandler(Arc<State>);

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

struct HandoffDomainHandler(Arc<State>);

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
            if !state.runtime.is_live(&req.to_run_id).await {
                tracing::warn!(
                    crawl_id = %req.crawl_id,
                    target_run_id = %req.to_run_id,
                    domain = %domain_key,
                    map_epoch = req.map_epoch,
                    "declining domain handoff because target Partition is not live"
                );
                return Ok(serde_json::to_value(HandoffDomainResponse {
                    acked: false,
                    map_epoch: req.map_epoch,
                    installed: 0,
                })
                .expect("invariant: HandoffDomainResponse encodes"));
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
            let installed = match state
                .install_domain_handoff_if_live(&req.to_run_id, req.snapshot)
                .await?
            {
                HandoffInstall::TargetNotLive => {
                    tracing::warn!(
                        crawl_id = %req.crawl_id,
                        target_run_id = %req.to_run_id,
                        domain = %domain_key,
                        map_epoch = req.map_epoch,
                        "declining domain handoff because target Partition is not live"
                    );
                    return Ok(serde_json::to_value(HandoffDomainResponse {
                        acked: false,
                        map_epoch: req.map_epoch,
                        installed: 0,
                    })
                    .expect("invariant: HandoffDomainResponse encodes"));
                }
                HandoffInstall::Installed(installed) => installed,
            };
            // Install Wall allowance refetch stops in the receiving member's
            // Run index (ADR 0052 and 0054). Domain stays fenced in memory
            // (`held_incoming`) until `activate_domain`, and snapshot install
            // is idempotent on retry.
            if let Some(run_index) = run_index {
                for stop in req.refetch_stops {
                    run_index
                        .record_transferred_refetch_stop(stop.into_index(req.to_run_id.clone()))
                        .await
                        .map_err(|error| {
                            CallError::protocol(
                                ProtocolFailure::InternalError,
                                format!(
                                    "failed recording transferred refetch stop on `{}` for domain `{domain_key}`: {error}",
                                    req.to_run_id
                                ),
                            )
                        })?;
                }
            }
            state.record_domains(&req.crawl_id, [domain_key.clone()]);
            if !req.adopted {
                trace_ack_handoff(&domain_key, &req.from_member, &req.to_member, req.map_epoch);
            }
            Ok(serde_json::to_value(HandoffDomainResponse {
                acked: true,
                map_epoch: req.map_epoch,
                installed,
            })
            .expect("invariant: HandoffDomainResponse encodes"))
        })
    }
}

struct ActivateDomainHandler(Arc<State>);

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
            if state.record_activated(&req.target_run_id, &req.domain_key, req.map_epoch) {
                trace_admit_domain(&req.domain_key, &req.member, req.map_epoch);
                state
                    .unfence_domain_if_live(&req.target_run_id, req.domain_key.clone())
                    .await?;
            }
            Ok(json!({ "ok": true }))
        })
    }
}

struct RemoveMemberMapHandler(Arc<State>);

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
                all_domains.extend(req.moving_domains);
                let domain_list: Vec<String> = all_domains.into_iter().collect();
                let mut hold_by_member = req.hold_by_member;
                for mv in compute_moves(&old_map, &new_map, &domain_list) {
                    if mv.from_member == req.member {
                        let entry = hold_by_member.entry(mv.to_member).or_default();
                        if !entry.contains(&mv.domain_key) {
                            entry.push(mv.domain_key);
                        }
                    }
                }
                trace_publish_map(new_map.map_epoch);
                record.map = new_map.clone();
                state.persist_local_sqlite(&record);
                state.cache_record(record.clone());
                if let Some(peer) = state.peer() {
                    broadcast_publish_map(&peer, &req.crawl_id, &new_map, &hold_by_member).await;
                }
            }
            Ok(
                serde_json::to_value(RemoveMemberMapResponse { map: record.map })
                    .expect("invariant: RemoveMemberMapResponse encodes"),
            )
        })
    }
}

struct ListDomainsHandler(Arc<State>);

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

struct ArchivePartitionHandler(Arc<State>);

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
    let folder = state.resolve_run_folder(source_run_id).ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("cannot resolve run folder for ended Partition `{source_run_id}`"),
        )
    })?;
    let run_file = folder.join(RUN_FILE);
    for attempt in 0..100_u32 {
        let export_path = run_file.clone();
        let domains_for_read = domains.clone();
        match state
            .run_blocking(move || read_ended_domain_snapshots(&export_path, &domains_for_read))
            .await
        {
            Ok(export) => {
                return Ok(HandoffSource::Ended {
                    run_file,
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
    if let SourceCleanup::Ended {
        run_file,
        run_epoch,
    } = cleanup
        && !transferred_areas.is_empty()
    {
        let cleanup_path = run_file.clone();
        let expected_run_epoch = *run_epoch;
        let domain = domain_key.to_owned();
        if let Err(error) = state
            .run_blocking(move || {
                remove_ended_domain_state(
                    &cleanup_path,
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
                "receiver returned acked=false for live-source domain handoff; retaining refetch_stops (pending items and domain state already drained pre-RPC per #4475)"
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
        match export_handoff_source(state, source_run_id, domains, clock).await? {
            HandoffSource::Live {
                run_epoch,
                snapshots,
            } => (SourceCleanup::Live, run_epoch, snapshots),
            HandoffSource::Ended {
                run_file,
                run_epoch,
                snapshots,
            } => (
                SourceCleanup::Ended {
                    run_file,
                    run_epoch,
                },
                run_epoch,
                snapshots,
            ),
        };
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
            activate_acked_domain(peer, crawl_id, &mv, map_epoch).await?;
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
struct PartitionMembershipHook(Arc<State>);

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
            let runs_root = ctx.home.runs(&ctx.product_version);
            for record in state.all_known_crawls() {
                for slot in &record.map.slots {
                    if slot.member == local_member {
                        state.ensure_run_folder(
                            slot.run_id.clone(),
                            runs_root.join(slot.run_id.as_str()),
                        );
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
            let runs_root = ctx.home.runs(&ctx.product_version);
            let local_partitions = state.local_partitions_for_member(&member);

            let mut handled_runs = Vec::with_capacity(local_partitions.len());
            for (crawl_id, part_run_id, part_idx) in local_partitions {
                state.ensure_run_folder(part_run_id.clone(), runs_root.join(part_run_id.as_str()));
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

fn read_partition_records_from_sqlite(
    db_path: &std::path::Path,
    dataset_names: Vec<String>,
) -> BTreeMap<String, Vec<DatasetRecord>> {
    let mut by_name = BTreeMap::new();
    let Ok(conn) = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY) else {
        return by_name;
    };
    let names = if dataset_names.is_empty() {
        #[expect(
            clippy::disallowed_methods,
            reason = "the Partitioned crawl store opens a one-off read-only connection on a Partition run file (ADR 0138)"
        )]
        conn.prepare("SELECT DISTINCT dataset FROM records")
            .and_then(|mut s| {
                s.query_map([], |r| r.get::<_, String>(0))
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default()
    } else {
        dataset_names
    };
    for dataset in names {
        let mut all = Vec::new();
        let mut cursor = 0_u64;
        loop {
            let Ok(page) = goodfetch_dataset::read(
                &conn,
                Query {
                    dataset: &dataset,
                    after: cursor,
                    through: None,
                    wall: None,
                },
                512,
            ) else {
                break;
            };
            let page_len = page.len();
            if let Some(last) = page.last() {
                cursor = last.number;
            }
            all.extend(page);
            if page_len < 512 {
                break;
            }
        }
        if !all.is_empty() {
            by_name.insert(dataset, all);
        }
    }
    by_name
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
    if let Some(folder) = state.run_folder(run_id) {
        let db_path = folder.join("run.sqlite");
        let dataset_names: Vec<String> = datasets.iter().map(|d| d.name.clone()).collect();
        records = state
            .run_blocking(move || read_partition_records_from_sqlite(&db_path, dataset_names))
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
            let Some(folder) = state.run_folder(&req.run_id) else {
                return Ok(serde_json::to_value(ReadRecordsResponse {
                    records: Vec::new(),
                })
                .expect("invariant: ReadRecordsResponse encodes"));
            };
            let db_path = folder.join("run.sqlite");
            let read_work = move || -> Result<Vec<DatasetRecord>, String> {
                let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .map_err(|e| e.to_string())?;
                let mut all = Vec::new();
                let mut cursor = req.after;
                loop {
                    let page = goodfetch_dataset::read(
                        &conn,
                        Query {
                            dataset: &req.dataset,
                            after: cursor,
                            through: req.through,
                            wall: req.wall,
                        },
                        512,
                    )
                    .map_err(|e| e.to_string())?;
                    let page_len = page.len();
                    if let Some(last) = page.last() {
                        cursor = last.number;
                    }
                    all.extend(page);
                    if page_len < 512 {
                        break;
                    }
                }
                Ok(all)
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

/// Starts one prepared Partition Run on the local Group member.
async fn start_prepared_partition(
    state: Arc<State>,
    prepared: PreparedPartition,
    params: CrawlStartParams,
    context: CallContext,
) -> Result<RunStarted, CallError> {
    state.remember_store_path(&context);
    let resolved_settings = open_settings_for_check(&params, &context).await?;
    let domain_keys = Arc::new(DomainKeys::of(resolved_settings.resolved()));
    state.set_domain_keys(prepared.run_id.clone(), Arc::clone(&domain_keys));

    // Remember a fallback folder immediately, then overwrite with the exact
    // run folder from `RunIdentity::folder()` once started.
    let fallback_folder = context
        .engine()
        .home()
        .per_major(&context.identity().product_version)
        .join("runs")
        .join(prepared.run_id.as_str());
    state.set_run_folder(prepared.run_id.clone(), fallback_folder);

    let peer = context.engine().group_peer().ok_or_else(|| {
        CallError::protocol(
            ProtocolFailure::InternalError,
            "Partition member start invoked on an engine outside a Daemon group",
        )
    })?;

    let map_handle = state.live_map_handle(&prepared.crawl_id, prepared.map.clone());
    let router = state.attach_forwarder(
        ForwarderTarget {
            crawl_id: prepared.crawl_id.clone(),
            local_partition: prepared.partition,
            local_run_id: prepared.run_id.clone(),
            map: map_handle,
            domain_keys,
        },
        peer,
        &context,
        false,
    );

    let crawl_id_for_row = prepared.crawl_id.clone();
    let partition_for_row = prepared.partition;
    let map_for_row = prepared.map.clone();
    let part_run_id = prepared.run_id.clone();

    let options = PartitionStartOptions {
        extra_limit_scopes: vec![LimitScope {
            kind: PARTITIONED_CRAWL.to_owned(),
            id: prepared.crawl_id.as_str().to_owned(),
        }],
        router,
        membership_writer: Some(Box::new(move |connection| {
            write_partition_membership(
                connection,
                &crawl_id_for_row,
                partition_for_row,
                &map_for_row,
            )
        })),
        allow_empty_seeds: true,
        initial_held_domains: prepared.initial_held_domains,
    };

    let started = state
        .start_partition(params, prepared.initial_seeds, options, context)
        .await?;
    if let Some(actual_folder) = state.live_folder(&part_run_id).await {
        state.set_run_folder(part_run_id, actual_folder);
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
    state.remember_store_path(&context);
    let requested_run_id = run_id(params.run_id.as_deref())?;
    if let Some(Some(millis)) = params.timeout {
        let _ = Deadline::argument(&TIMEOUT_RUN, millis)?;
    }
    let peer = context.engine().group_peer();

    let resolved = open_settings_for_check(&params, &context).await?;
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
    let crawl_id = requested_run_id.unwrap_or_else(|| generate_crawl_id(now));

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
            .unwrap_or_else(|_| generate_crawl_id(now));
        slots.push(PartitionSlot {
            partition: part_idx,
            member: member.member,
            run_id: part_run_id,
            peer_address: member.peer_address,
        });
    }

    let map = PartitionMap::new(1, slots.clone());
    let domain_keys = DomainKeys::of(resolved.resolved());
    let initial_domains = collect_initial_seed_domains(&params, &map, &domain_keys);
    let record = PartitionedCrawlRecord {
        crawl_id: crawl_id.clone(),
        map: map.clone(),
        created_at: epoch_millis(now),
        domain_keys: domain_keys.overrides().clone(),
        start_params: Some(params.clone()),
        known_domains: initial_domains.clone(),
        departed: Vec::new(),
    };
    register_partitioned_record(&state, &peer, &record, &context).await?;
    state.set_start_params(crawl_id.clone(), params.clone());
    state.record_domains(&crawl_id, initial_domains);
    let seeds_by_partition = distribute_initial_seeds(&params, &map, &domain_keys);
    let started_partitions =
        launch_partitions(&peer, &crawl_id, &map, &params, seeds_by_partition).await?;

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

async fn register_partitioned_record(
    state: &State,
    peer: &Arc<dyn GroupPeer>,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<(), CallError> {
    if let Some(user_store) = context.engine().user_store(&STORE) {
        let _ = store::save_record(user_store, record.clone()).await;
    }
    state.cache_record(record.clone());
    let record_json =
        serde_json::to_value(record).expect("invariant: PartitionedCrawlRecord encodes");
    let _ = peer
        .call_lead_extension(PEER_REGISTER.to_owned(), record_json.clone())
        .await?;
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
                PEER_REGISTER.to_owned(),
                record_json.clone(),
            )
        })
        .collect();
    let _ = join_all_slots(pending).await;
    Ok(())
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

async fn launch_partitions(
    peer: &Arc<dyn GroupPeer>,
    crawl_id: &RunId,
    map: &PartitionMap,
    params: &CrawlStartParams,
    mut seeds_by_partition: BTreeMap<u32, Vec<Seed>>,
) -> Result<Vec<StartedPartition>, CallError> {
    let code_free = params.extraction.is_some() || params.declaration.is_some();
    // Phase 1: prepare every Partition member concurrently before starting any
    // Partition so an early-starting Partition cannot exhaust a tight
    // `partitioned_crawl` Limit while another member is still being prepared.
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
            let payload =
                serde_json::to_value(&prepared).expect("invariant: PreparedPartition encodes");
            peer.call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_PREPARE_MEMBER.to_owned(),
                payload,
            )
        })
        .collect();
    let _ = try_join_all_slots(prepare_pending).await?;

    // Phase 2: start all prepared Partitions concurrently without bare
    // `tokio::spawn` so every Partition enters `open_crawl_run` together.
    let pending: Vec<_> = map
        .slots
        .iter()
        .map(|slot| {
            let mut member_params = params.clone();
            member_params.run_id = Some(slot.run_id.as_str().to_owned());
            member_params.partitions = None;
            member_params.group_member = None;
            member_params.limits.clear();
            if code_free {
                member_params.detached = true;
            }
            let rpc_params =
                serde_json::to_value(&member_params).expect("invariant: CrawlStartParams encodes");
            peer.call_member_rpc(
                slot.member.clone(),
                slot.peer_address.clone(),
                CRAWL_START.name.to_owned(),
                rpc_params,
            )
        })
        .collect();
    let results = join_all_slots(pending).await;

    collect_launched_partitions(peer, &map.slots, results).await
}

async fn collect_launched_partitions(
    peer: &Arc<dyn GroupPeer>,
    slots: &[PartitionSlot],
    results: Vec<Result<Value, CallError>>,
) -> Result<Vec<StartedPartition>, CallError> {
    let mut started_partitions = Vec::with_capacity(slots.len());
    let mut succeeded_slots = Vec::with_capacity(slots.len());
    let mut first_error = None;
    for (res, slot) in results.into_iter().zip(slots) {
        match res {
            Ok(_) => {
                succeeded_slots.push(slot);
                started_partitions.push(StartedPartition {
                    partition: slot.partition,
                    run_id: slot.run_id.clone(),
                    member: slot.member.clone(),
                });
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if let Some(error) = first_error {
        for slot in succeeded_slots {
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
        }
        return Err(error);
    }
    Ok(started_partitions)
}

async fn handle_report(
    state: &State,
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunReport, CallError> {
    let peer = require_peer(context)?;
    // Wait until every Partition has ended before calling `run.report` on each
    // member, so long-running Partitions never hit the 10s peer-link RPC
    // timeout while waiting for completion.
    let clock = context.engine().clock();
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
            break;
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

    let current = state
        .get_known(&record.crawl_id)
        .unwrap_or_else(|| record.clone());
    let mut reports = Vec::with_capacity(current.map.slots.len() + current.departed.len());
    for archived in &current.departed {
        if let Some(report) = &archived.report {
            reports.push(report.clone());
        } else {
            reports.push(running_placeholder(
                &archived.run_id,
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(current.created_at).unwrap_or(0)),
                archived.usage.clone(),
            ));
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
    Ok(aggregate_reports(&record.crawl_id, &reports))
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
    record: &PartitionedCrawlRecord,
    context: &CallContext,
) -> Result<RunProgress, CallError> {
    let peer = require_peer(context)?;
    let mut progresses = Vec::with_capacity(record.map.slots.len());
    for slot in &record.map.slots {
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
    let lifecycle = aggregate_lifecycle(progresses.iter().map(|p| p.lifecycle));
    let last = progresses.iter().all(|p| p.last);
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
    record: &PartitionedCrawlRecord,
    params: RunResumeParams,
    context: &CallContext,
) -> Result<RunStarted, CallError> {
    let peer = require_peer(context)?;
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
        let raw = peer
            .call_member_extension(
                slot.member.clone(),
                slot.peer_address.clone(),
                PEER_READ_RECORDS.to_owned(),
                serde_json::to_value(&req).expect("invariant: ReadRecordsRequest encodes"),
            )
            .await?;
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

async fn open_settings_for_check(
    params: &CrawlStartParams,
    context: &CallContext,
) -> Result<goodfetch_engine::settings::RunSettings, CallError> {
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            project: params.project.clone(),
            recipe: None,
            settings: run_layer(&params.settings, context)?,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    Ok(settings)
}

fn epoch_millis(now: SystemTime) -> i64 {
    i64::try_from(
        now.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

fn generate_crawl_id(now: SystemTime) -> RunId {
    let mut bytes = [0_u8; 8];
    let nanos = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    bytes.copy_from_slice(&nanos.to_le_bytes()[..8]);
    let value = u64::from_le_bytes(bytes);
    RunId::parse(&format!("pc-{value:016x}"))
        .expect("invariant: valid generated Partitioned crawl ID")
}

#[cfg(test)]
mod tests {
    use std::future::{Future, pending, ready};
    use std::pin::{Pin, pin};
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    use super::try_join_all_slots;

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
}
