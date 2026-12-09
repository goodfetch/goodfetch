//! Partitioned crawl coordinator, operation guards, and mTLS peer-link
//! extension handlers (ADRs 0054, 0056, 0087, 0095 and 0140).
//!
//! Size: one concern, the Partitioned crawl coordinator contribution, its
//! shared state registry, link forwarder, and run/dataset fan-out handlers
//! (`crawl.start`, `run.*`, `dataset.*`, `partition.register`,
//! `partition.prepare_member`, `partition.forward_links`,
//! `partition.read_records`); handoff RPC handlers, membership rebalancing,
//! removal drain, and archival live in `coordinator::handoff`.

mod handoff;

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

use goodfetch_crawl::CrawlRuntime;
use goodfetch_crawl::partition::{
    DomainHandoffSnapshot, ForwardedItem, PartitionRouter, PartitionStartOptions,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::run::{run_id, run_layer, settings_error};
use goodfetch_engine::settings::Opening;
use goodfetch_engine::tasks::BlockingThreads;
use goodfetch_engine::{
    Answered, CallContext, CallError, Contribution, GroupMembershipContext, GroupPeer, Guard,
    PeerExtensionAnswer, PeerExtensionHandler, RunIndex, give_scoped_limits,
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

use self::handoff::{
    ActivateDomainHandler, ArchivePartitionHandler, DrainDomainsHandler, HandoffDomainHandler,
    HandoffInstall, ListDomainsHandler, PartitionMembershipHook, PublishMapHandler,
    RemoveMemberMapHandler, RerouteAdoptedDomainHandler,
};
use crate::aggregation::{aggregate_lifecycle, aggregate_reports, running_placeholder, sum_usage};
use crate::forwarding::{
    CreditWindow, ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, PEER_FORWARD_LINKS,
    classify_incoming,
};
use crate::handoff::{
    FencedDomainMove, PEER_ACTIVATE_DOMAIN, PEER_ARCHIVE_PARTITION, PEER_DRAIN_DOMAINS,
    PEER_HANDOFF_DOMAIN, PEER_LIST_DOMAINS, PEER_PUBLISH_MAP, PEER_REMOVE_MEMBER_MAP,
    PEER_REROUTE_ADOPTED_DOMAIN, PartitionAdoptHook, lookup_run_folder_in_index,
    read_partition_dataset_records_offline, trace_assign_initial, trace_finish_fetch,
    trace_reroute_forward, trace_start_fetch, try_distinct_domains_in_run_file,
};
use crate::rendezvous::{PartitionMap, PartitionSlot};
use crate::store::{
    self, PartitionedCrawlRecord, RUN_STATE_TABLES, STORE, read_partition_limit_scopes,
    write_partition_membership,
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
    /// Domain handoffs already fenced during `on_removal_drain`, keyed by
    /// Partitioned crawl ID, so a later `runs adopt` emits `adopt_handoff`
    /// directly without duplicating `fence_domain` (ADRs 0054 and 0060).
    fenced_removals: BTreeMap<RunId, BTreeSet<FencedDomainMove>>,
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

    fn is_activated(&self, run_id: &RunId, domain_key: &str, map_epoch: u64) -> bool {
        self.registry.read().activated_domains.contains(&(
            run_id.clone(),
            domain_key.to_owned(),
            map_epoch,
        ))
    }

    fn record_activated(&self, run_id: &RunId, domain_key: &str, map_epoch: u64) -> bool {
        self.registry.write().activated_domains.insert((
            run_id.clone(),
            domain_key.to_owned(),
            map_epoch,
        ))
    }

    fn record_fenced_removals(
        &self,
        crawl_id: &RunId,
        moves: impl IntoIterator<Item = FencedDomainMove>,
    ) {
        self.registry
            .write()
            .fenced_removals
            .entry(crawl_id.clone())
            .or_default()
            .extend(moves);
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
        let per_major = self.per_major();
        let local_member = self.peer().map(|peer| peer.member_name().to_owned());
        let (mut set, mut folders, uncached_local_runs) = {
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
        if let Some(ref pm) = per_major {
            for run_id in uncached_local_runs {
                if let Some(indexed) = lookup_run_folder_in_index(pm, &run_id) {
                    self.set_run_folder(run_id, indexed.clone());
                    folders.push(indexed);
                } else {
                    folders.push(pm.join(RUNS).join(run_id.as_str()));
                }
            }
        }
        for folder in folders {
            if let Ok(domains) =
                try_distinct_domains_in_run_file(&folder.join(RUN_FILE), per_major.as_deref())
            {
                set.extend(domains);
            }
        }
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

    async fn commit_drained_domain_if_live(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        match self.runtime.commit_drained_domain(run_id, domain_key).await {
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
        let Some(folder) = self.resolve_run_folder(run_id).await else {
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

    fn set_run_folder(&self, run_id: RunId, folder: PathBuf) {
        self.registry.write().run_folders.insert(run_id, folder);
    }

    fn run_folder(&self, run_id: &RunId) -> Option<PathBuf> {
        self.registry.read().run_folders.get(run_id).cloned()
    }

    fn per_major(&self) -> Option<PathBuf> {
        self.host
            .lock()
            .store_path
            .as_ref()
            .and_then(|path| path.parent())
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
        .with_peer_extension(
            PEER_REROUTE_ADOPTED_DOMAIN,
            Arc::new(RerouteAdoptedDomainHandler(Arc::clone(&state))),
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
    let per_major = context
        .engine()
        .home()
        .per_major(&context.identity().product_version);
    if let Some(indexed) = lookup_run_folder_in_index(&per_major, &run_id) {
        state.set_run_folder(run_id, indexed);
    }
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

    // Record the authoritative run folder from the Runs registry (`RunStateLocation`)
    // immediately, then refresh from `RunIdentity::folder()` once started (#4504).
    if let Ok(folder) = context.runs().folder(prepared.run_id.clone()).await {
        state.set_run_folder(prepared.run_id.clone(), folder);
    }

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
