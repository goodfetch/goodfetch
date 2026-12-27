//! Bounded, durable, credit-based link forwarder with live-owner refresh,
//! memory/spill outbox, and explicit incomplete-crawl surfacing (ADRs 0024,
//! 0052, 0054, 0059 and 0142, Q22, #4478).
//!
//! Size: one cohesive concern — a Partition's outbound link forwarder
//! (`LivePartitionRouter`, `ForwarderHandle`, `ForwardOutbox` memory/SQLite
//! spill queue, live-owner refresh, and `drain_outbound_windows` task loop)
//! sharing one credit-window and sequence-tracking invariant.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use goodfetch_crawl::CrawlRuntime;
use goodfetch_crawl::partition::{ForwardedItem, PartitionRouter};
use goodfetch_engine::GroupPeer;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{Resolved, Values};
use goodfetch_engine::sqlite_store;
use goodfetch_engine::tasks::{BlockingThreads, TaskStarter};
use goodfetch_frontier::{DomainKeys, host_of};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::StoppedBy;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES, DEFAULT_REPORT_DOMAIN_BYTES, MAX_REPORT_DOMAIN_BYTES,
    PARTITION_FORWARD_INCOMPLETE,
};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::durability::{
    DURABILITY_BATCH, DURABILITY_FAST, DURABILITY_OFF, DURABILITY_PERIODIC, MEMORY_BUDGET,
    RUN_STATE_DURABILITY, RUN_STATE_MEMORY_BUDGET,
};
use goodfetch_protocol::run::{RunId, StopReason};
use goodfetch_protocol::settings::SettingsLayer;
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{Map, Value};
use tokio::sync::{Notify, mpsc, watch};

use super::{PREPARED_TTL, StartTicket, State};
use crate::forwarding::{
    CreditWindow, ForwardLinksRequest, ForwardLinksResponse, ForwardedLink, MAX_BATCH_LINKS,
    PEER_FORWARD_LINKS,
};
use crate::handoff::{
    ForwardStatusResponse, PEER_REPORT_INCOMPLETE_FORWARD, PEER_RESOLVE_FORWARD_OWNER,
    ReportIncompleteForwardRequest, ResolveForwardOwnerReason, ResolveForwardOwnerRequest,
    ResolveForwardOwnerResponse, trace_finish_fetch, trace_start_fetch,
};
use crate::rendezvous::PartitionMap;
use crate::store::{ForwardingIncompleteReason, ForwardingIncompleteRecord, ForwardingSettlement};
use crate::sync::{AtomicU64, Mutex, Ordering, RwLock};

/// Retry backoff when forwarding links to a peer fails transiently.
pub(super) const FORWARD_RETRY_DELAY: Duration = Duration::from_millis(50);

/// Consecutive `run_not_found` replies for one target Partition before the
/// forwarder refreshes ownership from Lead under the delivery deadline (#4478).
pub(super) const MISSING_RUN_REFRESH_THRESHOLD: u32 = 3;

/// Default deadline for ownership refresh and unrecovered forwarding stalls
/// before the crawl surfaces an explicit incomplete error (#4478).
pub(super) const DEFAULT_FORWARD_DELIVERY_DEADLINE: Duration = Duration::from_secs(5);

/// Bounded channel capacity between Run-state admission and the per-Partition
/// peer-link forwarder task (`STYLE.md` bounded channels).
const FORWARDER_CHANNEL_CAPACITY: usize = 128;

/// Maximum buffered items in [`ForwarderHandle`]'s overflow inbox before
/// failing closed with `partition_forward_incomplete` (`STYLE.md` bounded
/// buffers).
const MAX_OVERFLOW_INBOX_ITEMS: usize = 4096;

/// SQLite sidecar filename inside a Partition's run folder storing pending
/// forwarded links under the effective durability policy / memory spill budget.
pub(super) const FORWARD_OUTBOX_FILE: &str = "forward-outbox.sqlite";

const FORWARD_OUTBOX_SCHEMA: &str = "CREATE TABLE pending_forwards (
    seq INTEGER NOT NULL PRIMARY KEY,
    link_json TEXT NOT NULL
) STRICT";

/// Effective durability and memory-spill policy for a Partition's outbound
/// link forwarder (ADR 0142, Q22, #4478).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ForwardDurabilityPolicy {
    /// Persist pending forwarded links to disk so crashes/restarts recover
    /// unacked work (`true` for `full`, `batch`, `fast`, `periodic`; `false`
    /// for `off`).
    pub(super) persist_pending: bool,
    /// Use `PRAGMA synchronous = FULL` on outbox commits (`full`, `batch`) vs
    /// `NORMAL` (`fast`, `periodic`, `off`).
    pub(super) sync_writes: bool,
    /// Maximum heap bytes of pending forwarded links kept in memory before
    /// spilling excess items to SQLite (`0` keeps pending links spilled on
    /// disk and reloads one batch at a time).
    pub(super) memory_budget_bytes: usize,
    /// Compact JSON array bytes for each forwarding diagnostic, independent of spill.
    pub(super) report_domain_bytes: u64,
}

impl Default for ForwardDurabilityPolicy {
    fn default() -> Self {
        Self::from_durability_and_budget(DURABILITY_BATCH, MEMORY_BUDGET)
    }
}

impl ForwardDurabilityPolicy {
    pub(super) fn from_durability_and_budget(durability: &str, memory_budget: u64) -> Self {
        let (persist_pending, sync_writes) = match durability {
            DURABILITY_OFF => (false, false),
            DURABILITY_FAST | DURABILITY_PERIODIC => (true, false),
            _ => (true, true),
        };
        Self {
            persist_pending,
            sync_writes,
            memory_budget_bytes: usize::try_from(memory_budget).unwrap_or(usize::MAX),
            report_domain_bytes: DEFAULT_REPORT_DOMAIN_BYTES,
        }
    }

    pub(super) fn from_resolved(resolved: &Resolved) -> Self {
        let durability = resolved
            .effective(&RUN_STATE_DURABILITY)
            .and_then(|entry| entry.value.as_str())
            .unwrap_or(DURABILITY_BATCH);
        let memory_budget = resolved
            .effective(&RUN_STATE_MEMORY_BUDGET)
            .and_then(|entry| entry.value.as_u64())
            .unwrap_or(MEMORY_BUDGET);
        Self {
            report_domain_bytes: resolved.get(&CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES),
            ..Self::from_durability_and_budget(durability, memory_budget)
        }
    }

    pub(super) fn from_settings_map(settings: &Map<String, Value>) -> Self {
        Self::default().with_settings(settings)
    }

    pub(super) fn for_record(record: &crate::store::PartitionedCrawlRecord) -> Self {
        let mut policy = record
            .start_params
            .as_ref()
            .map(|params| Self::from_settings_map(&params.settings))
            .unwrap_or_default();
        if let Some(bytes) = record.report_domain_bytes {
            policy.report_domain_bytes = bytes.min(MAX_REPORT_DOMAIN_BYTES);
        }
        policy
    }

    pub(super) fn with_settings(mut self, settings: &Map<String, Value>) -> Self {
        if settings.is_empty() {
            return self;
        }
        let Ok(values) = Values::read(SettingsLayer::Run, settings, Product::Foxhound) else {
            return self;
        };
        if let Some(durability) = values
            .get(RUN_STATE_DURABILITY.name)
            .and_then(Value::as_str)
        {
            let policy = Self::from_durability_and_budget(durability, MEMORY_BUDGET);
            self.sync_writes = policy.sync_writes;
            self.persist_pending = policy.persist_pending;
        }
        if let Some(memory_budget) = values
            .get(RUN_STATE_MEMORY_BUDGET.name)
            .and_then(Value::as_u64)
        {
            self.memory_budget_bytes = usize::try_from(memory_budget).unwrap_or(usize::MAX);
        }
        if let Some(bytes) = values
            .get(CRAWL_FORWARDING_MAX_REPORT_DOMAIN_BYTES.name)
            .and_then(Value::as_u64)
        {
            self.report_domain_bytes = bytes.min(MAX_REPORT_DOMAIN_BYTES);
        }
        self
    }
}

/// Count the same UTF-8 bytes the peer will see without allocating an escaped key.
struct JsonBytes(u64);

impl std::io::Write for JsonBytes {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One compact JSON array. Reserve the closing bracket up front, then
/// charge the opening bracket or a comma with every retained key.
#[derive(Clone, Debug)]
pub(super) struct DomainBudget(u64);

impl DomainBudget {
    pub(super) fn new(bytes: u64) -> Self {
        Self(bytes.saturating_sub(1))
    }

    pub(super) fn take(&mut self, key: &str) -> bool {
        if u64::try_from(key.len()).unwrap_or(u64::MAX) >= self.0 {
            return false;
        }
        let mut size = JsonBytes(1);
        serde_json::to_writer(&mut size, key)
            .expect("invariant: counting a JSON string is infallible");
        let Some(left) = self.0.checked_sub(size.0) else {
            return false;
        };
        self.0 = left;
        true
    }
}

/// Retain whole, distinct keys as they arrive. A large key can be skipped
/// without denying space to a later small one. Routing uses the full keys.
#[derive(Clone, Debug)]
pub(super) struct ReportDomains {
    budget: DomainBudget,
    pub(super) keys: BTreeSet<String>,
    pub(super) truncated: bool,
}

impl ReportDomains {
    pub(super) fn new(bytes: u64) -> Self {
        Self {
            budget: DomainBudget::new(bytes),
            keys: BTreeSet::new(),
            truncated: false,
        }
    }

    fn insert(&mut self, key: &str) {
        if self.keys.contains(key) {
            return;
        }
        if self.budget.take(key) {
            self.keys.insert(key.to_owned());
        } else {
            self.truncated = true;
        }
    }

    pub(super) fn extend(&mut self, keys: impl IntoIterator<Item = impl AsRef<str>>) {
        for key in keys {
            self.insert(key.as_ref());
        }
    }
}

/// Lifecycle stop signal for a Partition's outbound link forwarder task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForwarderStop {
    Running,
    Cancelled,
    Replaced,
}

#[derive(Debug, Default)]
struct ForwarderHandleState {
    admission: Option<StartAdmission>,
    queued_items: usize,
    recovering: bool,
    closed: bool,
    failure: Option<ForwarderFailure>,
    settlement: Option<ForwardingSettlement>,
    overflow_inbox: VecDeque<ForwardedItem>,
}

/// One decision per launch attempt. A resumed driver can replace its initial
/// router before the coordinator receives the start reply.
#[derive(Clone, Debug)]
struct StartAdmission {
    ticket: StartTicket,
    deadline: tokio::time::Instant,
    decision: watch::Sender<AdmissionDecision>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdmissionDecision {
    Waiting,
    Released,
    Cancelled,
}

impl StartAdmission {
    fn decide(&self, decision: AdmissionDecision) -> AdmissionDecision {
        self.decision.send_if_modified(|current| {
            if *current == AdmissionDecision::Waiting {
                *current = decision;
                true
            } else {
                false
            }
        });
        *self.decision.borrow()
    }

    async fn wait(&self, run: &RunIdentity) -> Option<StopReason> {
        let mut decision = self.decision.subscribe();
        let clock = run.clock();
        let abandoned = StopReason::Abort {
            by: StoppedBy::Program,
            person: None,
        };
        tokio::select! {
            biased;
            reason = run.stopping() => return Some(reason),
            () = run.owner().cancelled() => return Some(run.stop_reason().unwrap_or(abandoned)),
            _ = decision.wait_for(|&value| value != AdmissionDecision::Waiting) => {}
            () = clock.sleep_until(self.deadline) => {}
        }
        (self.decide(AdmissionDecision::Cancelled) != AdmissionDecision::Released)
            .then(|| run.stop_reason().unwrap_or(abandoned))
    }
}

/// Only live routers, workers and their reports keep a source alive.
/// Prune dead entries at each attachment.
#[derive(Default)]
pub(super) struct ForwardingSources {
    by_source: BTreeMap<(RunId, u32, RunId), Weak<Mutex<SourceEvidence>>>,
}

#[derive(Debug)]
struct SourceEvidence {
    /// Links refused after admission closed, apart from the worker outcome.
    count: usize,
    domains: ReportDomains,
    /// One task reports the running total, so the Lead, which keeps the
    /// latest report, never ends on an older one.
    publishing: bool,
    /// At most one typed failure needs another local commit. Only the
    /// worker owning the outbox may replace this pair.
    uncommitted: Option<WorkerFailure>,
}

#[derive(Clone, Debug)]
struct WorkerFailure {
    record: ForwardingIncompleteRecord,
    settlement: ForwardingSettlement,
}

impl SourceEvidence {
    fn for_source(
        state: &State,
        crawl: &RunId,
        partition: u32,
        run: &RunId,
        bytes: u64,
    ) -> Arc<Mutex<Self>> {
        let mut registry = state.registry.write();
        let sources = &mut registry.forwarding_sources.by_source;
        sources.retain(|_, links| links.strong_count() > 0);
        let key = (crawl.clone(), partition, run.clone());
        if let Some(links) = sources.get(&key).and_then(Weak::upgrade) {
            let mut total = links.lock();
            let previous = std::mem::replace(&mut total.domains, ReportDomains::new(bytes));
            total.domains.truncated = previous.truncated;
            total.domains.extend(previous.keys);
            drop(total);
            return links;
        }
        // After restart the hydrated crawl already holds earlier refusals.
        // A cancelled worker's pending outbox, in contrast, can be recovered.
        let mut total = Self {
            count: 0,
            domains: ReportDomains::new(bytes),
            publishing: false,
            uncommitted: None,
        };
        if let Some(record) = registry.known.get(crawl)
            && let Some(previous) = record.incomplete_forwards.iter().find(|entry| {
                entry.source_partition == partition
                    && entry.source_run_id == *run
                    && entry.reason == ForwardingIncompleteReason::ForwarderClosed
            })
        {
            total.count = usize::try_from(previous.undelivered_count).unwrap_or(usize::MAX);
            total.domains.truncated = previous.domains_truncated;
            total.domains.extend(&previous.domains);
        }
        let links = Arc::new(Mutex::new(total));
        registry
            .forwarding_sources
            .by_source
            .insert(key, Arc::downgrade(&links));
        links
    }
}

#[derive(Debug)]
enum ForwarderFailure {
    /// Only the inbox and the batch that exceeded its cap were dropped.
    /// The worker still owns the channel and the outbox until settlement.
    Overflow {
        dropped: usize,
        domains: ReportDomains,
    },
    Recorded(ForwardingIncompleteRecord),
}

/// A router can outlive its worker. Keep the engine's executor available to
/// synchronous producers without keeping the coordinator or its peer alive.
struct LateReporter {
    runtime: tokio::runtime::Handle,
    starter: TaskStarter,
    state: Weak<State>,
    peer: Weak<dyn GroupPeer>,
}

/// Live handle to one Partition's outbound link forwarder task so `run.progress`,
/// `run.report`, `run.stop`/`run.abort`, `run.resume`, and tests observe pending
/// work, cancel or replace cleanly, and surface structured incomplete errors
/// (#4478).
pub(super) struct ForwarderHandle {
    state: Mutex<ForwarderHandleState>,
    attached_seq: AtomicU64,
    stop_tx: watch::Sender<ForwarderStop>,
    exit_tx: watch::Sender<bool>,
    overflow_notify: Notify,
    crawl_id: RunId,
    source_partition: u32,
    source_run_id: RunId,
    report_domain_bytes: u64,
    source: Arc<Mutex<SourceEvidence>>,
    late_reporter: LateReporter,
}

impl std::fmt::Debug for ForwarderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForwarderHandle")
            .field("crawl_id", &self.crawl_id)
            .field("source_partition", &self.source_partition)
            .field("source_run_id", &self.source_run_id)
            .field("pending", &self.pending_count())
            .finish_non_exhaustive()
    }
}

/// Drop guard attached to `run_forwarder_task` so any task exit (normal return,
/// cancellation, or panic unwind) marks the handle closed, resets pending
/// counts to zero, and drops buffered overflow items without aborting on an
/// interrupted lock (`STYLE.md`, ADR 0148).
struct ForwarderExitGuard {
    handle: Arc<ForwarderHandle>,
}

impl Drop for ForwarderExitGuard {
    fn drop(&mut self) {
        self.handle.mark_exited_on_drop();
    }
}

impl ForwarderHandle {
    pub(super) fn blocks_start(
        &self,
        ticket: Option<&StartTicket>,
        now: tokio::time::Instant,
    ) -> bool {
        self.state.lock().admission.as_ref().is_some_and(|start| {
            // A cancelled opener may never have spawned the driver that
            // would observe this deadline. A new attempt can take over then.
            Some(&start.ticket) == ticket
                || (now < start.deadline && *start.decision.borrow() == AdmissionDecision::Waiting)
        })
    }

    pub(super) fn blocks_failed_start_removal(
        &self,
        failed_token: Option<&str>,
        now: tokio::time::Instant,
    ) -> bool {
        if self.is_finished() || *self.stop_tx.borrow() != ForwarderStop::Running {
            return false;
        }
        let guard = self.state.lock();
        if self.is_finished() || *self.stop_tx.borrow() != ForwarderStop::Running {
            return false;
        }
        match guard.admission.as_ref() {
            // Live released, resumed, or unticketed running forwarder.
            None => true,
            Some(start) => match *start.decision.borrow() {
                AdmissionDecision::Released => true,
                AdmissionDecision::Cancelled => false,
                AdmissionDecision::Waiting => {
                    now < start.deadline && Some(start.ticket.token.as_str()) != failed_token
                }
            },
        }
    }

    pub(super) fn hold_start(&self, ticket: StartTicket, clock: Clock) {
        self.state.lock().admission = Some(StartAdmission {
            ticket,
            deadline: clock.now() + PREPARED_TTL,
            decision: watch::channel(AdmissionDecision::Waiting).0,
        });
    }

    pub(super) fn has_start_ticket(&self, ticket: &StartTicket) -> bool {
        self.state
            .lock()
            .admission
            .as_ref()
            .is_some_and(|start| start.ticket == *ticket)
    }

    pub(super) fn clear_start_admission(&self) {
        self.state.lock().admission = None;
    }

    pub(super) fn inherit_opening_start(
        &self,
        previous: &Self,
        ticket: &StartTicket,
        cancelled: bool,
        now: tokio::time::Instant,
    ) {
        let pending = previous
            .state
            .lock()
            .admission
            .take()
            .filter(|start| start.ticket == *ticket);
        if let Some(start) = pending {
            if cancelled || now >= start.deadline {
                start.decide(AdmissionDecision::Cancelled);
            }
            self.state.lock().admission = Some(start);
        }
    }

    pub(super) fn attached_seq(&self) -> u64 {
        self.attached_seq.load(Ordering::Acquire)
    }

    pub(super) fn set_attached_seq(&self, seq: u64) {
        self.attached_seq.store(seq, Ordering::Release);
    }

    pub(super) fn has_start_ticket_on_drop(&self, ticket: &StartTicket) -> bool {
        self.state.lock_on_drop().is_some_and(|guard| {
            guard
                .admission
                .as_ref()
                .is_some_and(|s| s.ticket == *ticket)
        })
    }

    pub(super) fn cancel_on_drop(&self) {
        if let Some(guard) = self.state.lock_on_drop()
            && let Some(start) = guard.admission.as_ref()
        {
            start.decide(AdmissionDecision::Cancelled);
        }
        self.stop_forwarding();
    }

    pub(super) fn cancel_start(&self, ticket: &StartTicket) -> bool {
        self.state.lock().admission.as_ref().is_some_and(|start| {
            start.ticket == *ticket
                && start.decide(AdmissionDecision::Cancelled) == AdmissionDecision::Cancelled
        })
    }

    pub(super) fn release_start(&self, ticket: &StartTicket, now: tokio::time::Instant) -> bool {
        let Some(start) = self.state.lock().admission.clone() else {
            return false;
        };
        // The timer may have expired without the driver having been polled.
        // A confirmed decision stays idempotent even if the answer was lost.
        let decision = if now < start.deadline {
            AdmissionDecision::Released
        } else {
            AdmissionDecision::Cancelled
        };
        start.ticket == *ticket && start.decide(decision) == AdmissionDecision::Released
    }

    pub(super) fn for_target(
        crawl_id: RunId,
        source_partition: u32,
        source_run_id: RunId,
        report_domain_bytes: u64,
        state: &Arc<State>,
        peer: &Arc<dyn GroupPeer>,
        starter: TaskStarter,
    ) -> (Arc<Self>, watch::Receiver<ForwarderStop>) {
        let (stop_tx, stop_rx) = watch::channel(ForwarderStop::Running);
        let (exit_tx, _exit_rx) = watch::channel(false);
        let source = SourceEvidence::for_source(
            state,
            &crawl_id,
            source_partition,
            &source_run_id,
            report_domain_bytes,
        );
        (
            Arc::new(Self {
                state: Mutex::new(ForwarderHandleState::default()),
                attached_seq: AtomicU64::new(0),
                stop_tx,
                exit_tx,
                overflow_notify: Notify::new(),
                crawl_id,
                source_partition,
                source_run_id,
                report_domain_bytes,
                source,
                late_reporter: LateReporter {
                    runtime: tokio::runtime::Handle::current(),
                    starter,
                    state: Arc::downgrade(state),
                    peer: Arc::downgrade(peer),
                },
            }),
            stop_rx,
        )
    }

    pub(super) fn crawl_id(&self) -> &RunId {
        &self.crawl_id
    }

    fn pending(&self, guard: &ForwarderHandleState) -> usize {
        if guard.recovering && !self.stop_tx.is_closed() {
            guard.queued_items.max(1)
        } else {
            guard.queued_items
        }
    }

    pub(super) fn pending_count(&self) -> usize {
        self.pending(&self.state.lock())
    }

    pub(super) fn status(&self) -> ForwardStatusResponse {
        let guard = self.state.lock();
        let pending = u64::try_from(self.pending(&guard)).unwrap_or(u64::MAX);
        let source = self.source.lock();
        let mut refused = self.rejected_record(&source);
        if pending == 0
            && guard.failure.is_none()
            && guard.settlement.is_none()
            && let Some(failure) = &source.uncommitted
        {
            return ForwardStatusResponse {
                pending,
                incomplete: Some(failure.record.clone()),
                settlement: Some(failure.settlement.clone()),
                recovery: None,
                refused,
            };
        }
        let incomplete = match &guard.failure {
            Some(ForwarderFailure::Overflow { domains, .. }) => {
                Some(self.overflow_error(guard.queued_items, domains.clone()))
            }
            Some(ForwarderFailure::Recorded(record)) => Some(record.clone()),
            None => refused.take(),
        };
        ForwardStatusResponse {
            pending,
            incomplete,
            refused,
            settlement: guard.settlement.clone(),
            recovery: None,
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.stop_tx.is_closed() || *self.exit_tx.borrow()
    }

    pub(super) fn cancel(&self) {
        if let Some(start) = &self.state.lock().admission {
            start.decide(AdmissionDecision::Cancelled);
        }
        self.stop_forwarding();
    }

    pub(super) fn stop_forwarding(&self) {
        let _ = self.stop_tx.send_if_modified(|stop| {
            if *stop == ForwarderStop::Running {
                *stop = ForwarderStop::Cancelled;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn cancel_for_replacement(&self) -> watch::Receiver<bool> {
        let _ = self.stop_tx.send_if_modified(|stop| {
            if *stop == ForwarderStop::Running {
                *stop = ForwarderStop::Replaced;
                true
            } else {
                false
            }
        });
        self.exit_tx.subscribe()
    }

    fn build_incomplete_record(
        &self,
        reason: ForwardingIncompleteReason,
        message: String,
        undelivered_count: usize,
        domains: ReportDomains,
    ) -> ForwardingIncompleteRecord {
        ForwardingIncompleteRecord {
            code: PARTITION_FORWARD_INCOMPLETE.name.to_owned(),
            message,
            source_partition: self.source_partition,
            source_run_id: self.source_run_id.clone(),
            undelivered_count: u64::try_from(undelivered_count).unwrap_or(u64::MAX),
            domains: domains.keys.into_iter().collect(),
            domains_truncated: domains.truncated,
            reason,
        }
    }

    fn rejected_record(&self, rejected: &SourceEvidence) -> Option<ForwardingIncompleteRecord> {
        let count = rejected.count;
        (count > 0).then(|| {
            self.build_incomplete_record(
                ForwardingIncompleteReason::ForwarderClosed,
                format!("forwarder closed before {count} link(s) could be queued"),
                count,
                rejected.domains.clone(),
            )
        })
    }

    /// Counts `items` as refused. Returns whether the caller has to start the
    /// task that reports the total: a running one picks the new total up.
    fn note_rejected(&self, items: &[ForwardedItem]) -> bool {
        let mut rejected = self.source.lock();
        rejected.count = rejected.count.saturating_add(items.len());
        rejected
            .domains
            .extend(items.iter().map(|item| &item.domain_key));
        !std::mem::replace(&mut rejected.publishing, true)
    }

    /// Stop the publisher only if no new batch arrived during the last attempt.
    fn next_rejected_total(&self, attempted: &mut usize) -> Option<ForwardingIncompleteRecord> {
        let mut rejected = self.source.lock();
        if rejected.count == *attempted {
            rejected.publishing = false;
            return None;
        }
        *attempted = rejected.count;
        self.rejected_record(&rejected)
    }

    fn publish_rejected(self: &Arc<Self>) {
        let reporter = &self.late_reporter;
        if reporter.starter.is_cancelled() {
            // `publishing` stays set because no report can start from here on.
            // The status still counts every refused link.
            tracing::warn!(crawl_id = %self.crawl_id, "forwarding failed after engine shutdown");
            return;
        }
        let handle = Arc::clone(self);
        let state = reporter.state.upgrade();
        let peer = reporter.peer.upgrade();
        // `forward` also runs on blocking threads outside the runtime.
        let _entered = reporter.runtime.enter();
        reporter.starter.spawn(async move {
            let mut attempted = 0;
            while let Some(record) = handle.next_rejected_total(&mut attempted) {
                report_terminal(
                    &handle.crawl_id,
                    peer.as_ref(),
                    state.as_ref(),
                    ForwardingReport::Incomplete(&record, None),
                )
                .await;
            }
        });
    }

    fn try_begin_enqueue(self: &Arc<Self>, items: &[ForwardedItem]) -> bool {
        let start_report = {
            let mut guard = self.state.lock();
            if !guard.closed {
                guard.queued_items = guard.queued_items.saturating_add(items.len());
                return true;
            }
            self.note_rejected(items)
        };
        if start_report {
            self.publish_rejected();
        }
        false
    }

    fn note_resolved(&self, count: usize) {
        let mut guard = self.state.lock();
        guard.queued_items = guard.queued_items.saturating_sub(count);
    }

    fn mark_recovering(&self) {
        let mut guard = self.state.lock();
        if !guard.closed {
            guard.recovering = true;
        }
    }

    fn count_recovered(&self, recovered_count: usize) {
        let mut guard = self.state.lock();
        guard.queued_items = guard.queued_items.saturating_add(recovered_count);
    }

    fn overflow_error(&self, count: usize, domains: ReportDomains) -> ForwardingIncompleteRecord {
        self.build_incomplete_record(
            ForwardingIncompleteReason::OverflowInboxFull,
            format!(
                "forwarder overflow inbox exceeded {MAX_OVERFLOW_INBOX_ITEMS}-item cap with {count} undelivered link(s)"
            ),
            count,
            domains,
        )
    }

    fn push_overflow_inbox(self: &Arc<Self>, items: Vec<ForwardedItem>) {
        let mut guard = self.state.lock();
        if guard.closed {
            drop(guard);
            self.fail_closed_post_exit(&items);
            return;
        }
        let count = guard.overflow_inbox.len().saturating_add(items.len());
        let exceeded = count > MAX_OVERFLOW_INBOX_ITEMS;
        if exceeded {
            let mut domains = ReportDomains::new(self.report_domain_bytes);
            domains.extend(
                guard
                    .overflow_inbox
                    .drain(..)
                    .chain(items)
                    .map(|item| item.domain_key),
            );
            guard.failure = Some(ForwarderFailure::Overflow {
                dropped: count,
                domains,
            });
            guard.closed = true;
        } else {
            guard.overflow_inbox.extend(items);
        }
        drop(guard);
        if exceeded {
            self.cancel();
        }
        self.overflow_notify.notify_one();
    }

    fn fail_closed_post_exit(self: &Arc<Self>, items: &[ForwardedItem]) {
        let start_report = {
            let mut guard = self.state.lock();
            guard.closed = true;
            // Undo only this producer's provisional admission. The worker may
            // still be draining earlier sends or writing a replacement outbox.
            guard.queued_items = guard.queued_items.saturating_sub(items.len());
            self.note_rejected(items)
        };
        if start_report {
            self.publish_rejected();
        }
    }

    fn take_overflow_inbox(&self) -> Vec<ForwardedItem> {
        let mut guard = self.state.lock();
        guard.overflow_inbox.drain(..).collect()
    }

    /// Close admission and take the worker's last batch together. An existing
    /// overflow belongs to the worker. From here on a rejected sender reports
    /// its own failure, even while the worker is still writing the outbox.
    fn close_inbox(&self) -> Vec<ForwardedItem> {
        let mut guard = self.state.lock();
        guard.closed = true;
        // Pending links stay visible to run.report until the terminal record
        // is ready or replacement has finished its durable write.
        guard.overflow_inbox.drain(..).collect()
    }

    fn overflow_loss(&self) -> Option<(usize, ReportDomains)> {
        match &self.state.lock().failure {
            Some(ForwarderFailure::Overflow { dropped, domains }) => {
                Some((*dropped, domains.clone()))
            }
            _ => None,
        }
    }

    fn record_terminal(
        &self,
        record: &ForwardingIncompleteRecord,
        settlement: ForwardingSettlement,
    ) {
        let mut guard = self.state.lock();
        guard.recovering = false;
        guard.queued_items = 0;
        // Refused links are counted and reported apart, as ForwarderClosed.
        // The worker publishes the outcome for the links it accepted.
        guard.failure = Some(ForwarderFailure::Recorded(record.clone()));
        guard.settlement = Some(settlement);
    }

    fn mark_exited_on_drop(&self) {
        if let Some(mut guard) = self.state.lock_on_drop() {
            guard.closed = true;
            guard.recovering = false;
            guard.queued_items = 0;
            guard.overflow_inbox.clear();
        }
        // A replacement may subscribe after the previous worker has exited.
        self.exit_tx.send_replace(true);
    }
}

/// Live [`PartitionRouter`] sharing an atomically updatable [`PartitionMap`]
/// across `partition_map_epoch` changes (ADR 0054 and ADR 0140, F3).
#[derive(Debug)]
pub(super) struct LivePartitionRouter {
    local_partition: u32,
    member_name: String,
    map: Arc<RwLock<Arc<PartitionMap>>>,
    domain_keys: Arc<DomainKeys>,
    outbound: mpsc::Sender<Vec<ForwardedItem>>,
    handle: Arc<ForwarderHandle>,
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
    fn wait_for_start<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<StopReason>> + Send + 'a>> {
        Box::pin(async move {
            let admission = self.handle.state.lock().admission.clone()?;
            let reason = admission.wait(run).await;
            // Cancel before clearing `admission` so `stop_tx` and the
            // admission decision transition to `Cancelled` before `admission`
            // becomes `None` (preventing a `blocks_failed_start_removal` TOCTOU).
            if reason.is_some() {
                self.handle.cancel();
            }
            // Routers can outlive their Runs. The bounded preparation table
            // owns replay receipts, so the router can forget its watch here.
            self.handle.state.lock().admission = None;
            reason
        })
    }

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
        if !self.handle.try_begin_enqueue(&items) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            match self.outbound.try_send(items) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(items)) => {
                    // On an inline runtime we cannot block inside `forward`;
                    // hand to the bounded overflow inbox (failing closed when
                    // full) so the task spills/enqueues without unbounded
                    // growth or silent drops (#4478).
                    self.handle.push_overflow_inbox(items);
                }
                Err(mpsc::error::TrySendError::Closed(items)) => {
                    self.handle.fail_closed_post_exit(&items);
                }
            }
        } else if let Err(mpsc::error::SendError(items)) = self.outbound.blocking_send(items) {
            self.handle.fail_closed_post_exit(&items);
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

pub(super) struct ForwarderTarget {
    pub(super) crawl_id: RunId,
    pub(super) local_partition: u32,
    pub(super) local_run_id: RunId,
    pub(super) map: Arc<RwLock<Arc<PartitionMap>>>,
    pub(super) domain_keys: Arc<DomainKeys>,
    pub(super) run_folder: Option<PathBuf>,
    pub(super) durability: ForwardDurabilityPolicy,
    pub(super) delivery_deadline: Duration,
}

#[derive(Default)]
struct TargetQueue {
    window: CreditWindow,
    pending_seqs: VecDeque<u64>,
    in_flight_seqs: Vec<u64>,
    in_flight_bytes: usize,
    pending_bytes: VecDeque<usize>,
}

impl TargetQueue {
    fn push(
        &mut self,
        seq: u64,
        link: ForwardedLink,
        est_bytes: usize,
    ) -> Result<(), Box<ForwardedLink>> {
        match self.window.push(link) {
            Ok(()) => {
                self.pending_seqs.push_back(seq);
                self.pending_bytes.push_back(est_bytes);
                Ok(())
            }
            Err(boxed) => Err(boxed),
        }
    }

    fn take_batch(&mut self) -> Option<(Vec<u64>, Vec<ForwardedLink>)> {
        let batch = self.window.take_batch()?;
        let count = batch.len();
        let mut seqs = Vec::with_capacity(count);
        let mut bytes = 0_usize;
        for _ in 0..count {
            if let Some(seq) = self.pending_seqs.pop_front() {
                seqs.push(seq);
            }
            if let Some(b) = self.pending_bytes.pop_front() {
                bytes = bytes.saturating_add(b);
            }
        }
        self.in_flight_seqs.clone_from(&seqs);
        self.in_flight_bytes = bytes;
        Some((seqs, batch))
    }

    fn acknowledge(&mut self, credits_granted: u32) -> (Vec<u64>, usize) {
        self.window.acknowledge(credits_granted);
        let seqs = std::mem::take(&mut self.in_flight_seqs);
        let bytes = std::mem::take(&mut self.in_flight_bytes);
        (seqs, bytes)
    }

    fn fail_in_flight(&mut self) {
        let count = self.in_flight_seqs.len();
        if count == 0 {
            return;
        }
        self.window.fail_in_flight();
        let seqs = std::mem::take(&mut self.in_flight_seqs);
        let total_bytes = std::mem::take(&mut self.in_flight_bytes);
        let per_item = total_bytes / count.max(1);
        for (idx, seq) in seqs.into_iter().rev().enumerate() {
            self.pending_seqs.push_front(seq);
            let b = if idx + 1 == count {
                total_bytes.saturating_sub(per_item.saturating_mul(count - 1))
            } else {
                per_item
            };
            self.pending_bytes.push_front(b);
        }
    }

    fn drain_all_unacked(&mut self) -> (Vec<(u64, ForwardedLink, usize)>, usize) {
        self.fail_in_flight();
        let mut out = Vec::new();
        let mut drained_bytes = 0_usize;
        while self.window.has_unacked() {
            if self.window.credits() == 0 {
                // `in_flight` is empty right after `fail_in_flight`, so
                // granting drain credits drops nothing and lets `take_batch`
                // empty `pending` cleanly without mutating `forwarding.rs`.
                self.window.acknowledge(64);
            }
            let Some(batch) = self.window.take_batch() else {
                break;
            };
            for link in batch {
                let seq = self.pending_seqs.pop_front().unwrap_or(0);
                let bytes = self
                    .pending_bytes
                    .pop_front()
                    .unwrap_or_else(|| estimate_link_bytes(&link));
                drained_bytes = drained_bytes.saturating_add(bytes);
                out.push((seq, link, bytes));
            }
            self.window.acknowledge(64);
        }
        (out, drained_bytes)
    }

    fn has_unacked(&self) -> bool {
        self.window.has_unacked()
    }

    fn unacked_len(&self) -> usize {
        self.pending_seqs.len() + self.in_flight_seqs.len()
    }

    fn credits(&self) -> u32 {
        self.window.credits()
    }

    fn is_full(&self) -> bool {
        self.window.is_full()
    }
}

fn estimate_link_bytes(link: &ForwardedLink) -> usize {
    let payload_bytes = link
        .payload
        .as_ref()
        .and_then(|v| serde_json::to_string(v).ok())
        .map_or(0, |s| s.len());
    let key_bytes = link.key.as_ref().map_or(0, String::len);
    64 + link.url.len() + link.label.len() + link.domain_key.len() + payload_bytes + key_bytes
}

fn item_into_link(item: ForwardedItem) -> ForwardedLink {
    ForwardedLink {
        url: item.url,
        label: item.label,
        payload: item.payload,
        method: item.method,
        body: item.body,
        key: item.key,
        priority: item.priority,
        forefront: item.forefront,
        domain_key: item.domain_key,
    }
}

struct OutboxDb {
    path: PathBuf,
    sync_writes: bool,
    conn: Option<Connection>,
    /// Only this worker skips rows accepted before a failed delete. Its
    /// successor starts at zero and offers every durable row again.
    first_eligible_seq: u64,
    /// A failed delete with work outstanding ends the drain. Keep just that
    /// final admission, which can straddle pending rows, for settlement.
    accepted_at_stop: Vec<u64>,
}

impl OutboxDb {
    fn new(path: PathBuf, sync_writes: bool) -> Self {
        Self {
            path,
            sync_writes,
            conn: None,
            first_eligible_seq: 0,
            accepted_at_stop: Vec::new(),
        }
    }

    fn open_existing(&self) -> Result<Connection, String> {
        let sync = if self.sync_writes {
            sqlite_store::Synchronous::Full
        } else {
            sqlite_store::Synchronous::Normal
        };
        let opening = sqlite_store::Opening {
            folder: sqlite_store::Folder::Exists,
            access: sqlite_store::Access::ReadWrite,
            wait: sqlite_store::Wait::Busy(Duration::from_secs(5)),
            durability: sqlite_store::Durability {
                synchronous: sync,
                opening: sync,
                full_fsync: if self.sync_writes {
                    sqlite_store::FullFsync::Commits
                } else {
                    sqlite_store::FullFsync::Off
                },
                wal_on_close: sqlite_store::WalOnClose::Kept,
            },
            counting: None,
            schema: None,
        };
        sqlite_store::File::new(&self.path, None)
            .open(&opening)
            .map_err(|e| format!("open forward outbox: {e}"))
    }

    fn open_for_write(&self) -> Result<Connection, String> {
        // Only the first writer may initialize the schema. An existing
        // database without its table is damage, even if it is empty.
        match std::fs::File::create_new(&self.path) {
            Ok(file) => drop(file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return self.open_existing();
            }
            Err(error) => return Err(format!("create forward outbox: {error}")),
        }
        let conn = self.open_existing()?;
        conn.execute_batch(FORWARD_OUTBOX_SCHEMA)
            .map_err(|e| format!("init forward outbox schema: {e}"))?;
        Ok(conn)
    }

    fn open_existing_stats(&mut self) -> Result<Option<(usize, u64)>, String> {
        if !self
            .path
            .try_exists()
            .map_err(|error| format!("inspect forward outbox: {error}"))?
        {
            return Ok(None);
        }
        let conn = self.open_existing()?;
        // Keep the connection for the independent COUNT(*) fallback.
        let conn = self.conn.insert(conn);
        let (count, sequenced, max_seq): (i64, i64, i64) = conn
            .prepare_cached(
                "SELECT COUNT(*), COUNT(seq), COALESCE(MAX(seq), 0)
                 FROM (SELECT seq, link_json FROM pending_forwards)",
            )
            .and_then(|mut stmt| {
                stmt.query_row([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            })
            .map_err(|e| format!("query forward outbox stats: {e}"))?;
        // A NULL sequence falls outside both ranges in for_each_pending.
        if sequenced != count {
            return Err("a pending forwarded link has no sequence number".to_owned());
        }
        Ok(Some((
            usize::try_from(count.max(0)).unwrap_or(0),
            u64::try_from(max_seq.max(0)).unwrap_or(0),
        )))
    }

    fn persist_entries(&mut self, entries: &[(u64, ForwardedLink)]) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let conn = match self.conn.as_mut() {
            Some(conn) => conn,
            None => self.conn.insert(self.open_for_write()?),
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin forward outbox write: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT OR REPLACE INTO pending_forwards (seq, link_json) VALUES (?1, ?2)",
                )
                .map_err(|e| format!("prepare forward outbox insert: {e}"))?;
            for (seq, link) in entries {
                let json =
                    serde_json::to_string(link).expect("invariant: ForwardedLink encodes as JSON");
                stmt.execute((i64::try_from(*seq).unwrap_or(i64::MAX), json))
                    .map_err(|e| format!("insert forward outbox row: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("commit forward outbox write: {e}"))
    }

    /// Deletes every row of `seqs` or none: a failure drops the transaction,
    /// which rolls it back. A row that is already gone is not a failure, and
    /// a file this worker never opened holds none of its rows.
    fn delete_seqs(&mut self, seqs: &[u64]) -> Result<(), String> {
        if seqs.is_empty() {
            return Ok(());
        }
        let Some(conn) = self.conn.as_mut() else {
            return Ok(());
        };
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| format!("begin forward outbox delete: {e}"))?;
        {
            let mut stmt = tx
                .prepare_cached("DELETE FROM pending_forwards WHERE seq = ?1")
                .map_err(|e| format!("prepare forward outbox delete: {e}"))?;
            for seq in seqs {
                stmt.execute([i64::try_from(*seq).unwrap_or(i64::MAX)])
                    .map_err(|e| format!("delete forward outbox row {seq}: {e}"))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("commit forward outbox delete: {e}"))
    }

    fn forget_accepted(
        &mut self,
        mut seqs: Vec<u64>,
        next_if_drained: Option<u64>,
    ) -> Result<(), DeleteFailure> {
        let Err(error) = self.delete_seqs(&seqs) else {
            return Ok(());
        };
        let links = seqs.len();
        tracing::warn!(%error, links, "accepted forwarded links stay in the outbox");
        if let Some(next_seq) = next_if_drained {
            self.first_eligible_seq = next_seq;
            return Ok(());
        }
        seqs.sort_unstable();
        self.accepted_at_stop = seqs;
        let detail =
            format!("failed deleting {links} accepted forwarded link(s) from outbox: {error}");
        Err(DeleteFailure { detail })
    }

    fn read_unloaded(
        &mut self,
        loaded_seqs: &BTreeSet<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, ForwardedLink)>, String> {
        if self.conn.is_none() {
            self.conn = Some(self.open_existing()?);
        }
        let mut out = Vec::with_capacity(limit);
        self.for_each_pending(|seq, json| {
            if loaded_seqs.contains(&seq) {
                return Ok(ControlFlow::Continue(()));
            }
            out.push((seq, decode_row(seq, json)?));
            Ok(if out.len() >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(out)
    }

    /// Ownership refresh needs every key, independently of the diagnostic limit.
    fn domains_for_target(
        &self,
        target: u32,
        map: &PartitionMap,
    ) -> Result<BTreeSet<String>, String> {
        let mut domains = BTreeSet::new();
        self.for_each_pending(|seq, json| {
            let link = decode_row(seq, json)?;
            if map.owner_of(&link.domain_key).partition == target {
                domains.insert(link.domain_key);
            }
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(domains)
    }

    fn for_each_pending(
        &self,
        mut visit: impl FnMut(u64, &str) -> Result<ControlFlow<()>, String>,
    ) -> Result<(), String> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(());
        };
        // Two primary-key ranges expose corrupt negative keys without
        // walking the accepted prefix on every refill or domain scan.
        let mut stmt = conn
            .prepare_cached(
                "SELECT seq, link_json FROM pending_forwards WHERE seq < 0
                 UNION ALL
                 SELECT seq, link_json FROM pending_forwards WHERE seq >= ?1
                 ORDER BY seq",
            )
            .map_err(|e| format!("prepare forward outbox scan: {e}"))?;
        let first = i64::try_from(self.first_eligible_seq)
            .map_err(|_| "forward outbox sequence exceeds SQLite integer range".to_owned())?;
        let rows = stmt
            .query_map([first], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query forward outbox scan: {e}"))?;
        for row in rows {
            let (seq, json) = row.map_err(|e| format!("read forward outbox row: {e}"))?;
            let seq =
                u64::try_from(seq).map_err(|_| format!("invalid negative outbox seq `{seq}`"))?;
            if self.accepted_at_stop.binary_search(&seq).is_err() && visit(seq, &json)?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

fn decode_row(seq: u64, json: &str) -> Result<ForwardedLink, String> {
    serde_json::from_str(json).map_err(|e| format!("decode forward outbox row {seq}: {e}"))
}

/// Async facade running all [`OutboxDb`] SQLite and filesystem calls on the
/// owner's tracked [`BlockingThreads`] (`STYLE.md`, ADR 0060).
struct OutboxStore {
    blocking: BlockingThreads,
    db: Arc<Mutex<OutboxDb>>,
}

impl OutboxStore {
    fn new(path: PathBuf, sync_writes: bool, blocking: BlockingThreads) -> Self {
        Self {
            blocking,
            db: Arc::new(Mutex::new(OutboxDb::new(path, sync_writes))),
        }
    }

    async fn open_existing_stats(&self) -> Result<Option<(usize, u64)>, (String, Option<usize>)> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || {
                let mut db = db.lock();
                db.open_existing_stats().map_err(|error| {
                    // A broken sequence column prevents delivery but need
                    // not hide how many rows remain.
                    let count = db.conn.as_ref().and_then(|conn| {
                        conn.prepare_cached("SELECT COUNT(*) FROM pending_forwards")
                            .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, i64>(0)))
                            .ok()
                            .and_then(|count| usize::try_from(count).ok())
                    });
                    (error, count)
                })
            })
            .await
    }

    async fn persist_entries(&self, entries: Vec<(u64, ForwardedLink)>) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().persist_entries(&entries))
            .await
    }

    async fn forget_accepted(
        &self,
        seqs: Vec<u64>,
        next_if_drained: Option<u64>,
    ) -> Result<(), DeleteFailure> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().forget_accepted(seqs, next_if_drained))
            .await
    }

    async fn read_unloaded(
        &self,
        loaded_seqs: BTreeSet<u64>,
        limit: usize,
    ) -> Result<Vec<(u64, ForwardedLink)>, String> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().read_unloaded(&loaded_seqs, limit))
            .await
    }

    async fn domains_for_target(
        &self,
        target: u32,
        map: PartitionMap,
    ) -> Result<BTreeSet<String>, String> {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || db.lock().domains_for_target(target, &map))
            .await
    }

    async fn report_domains(&self, mut domains: ReportDomains) -> ReportDomains {
        let db = Arc::clone(&self.db);
        self.blocking
            .run(move || {
                let result = db.lock().for_each_pending(|seq, json| {
                    domains.insert(&decode_row(seq, json)?.domain_key);
                    Ok(ControlFlow::Continue(()))
                });
                if let Err(error) = result {
                    domains.truncated = true;
                    tracing::warn!(%error, "some domains of undelivered forwarded links are unknown");
                }
                domains
            })
            .await
    }
}

/// Terminal failure when [`ForwardOutbox`] cannot durably spill or reload
/// links exceeding in-memory `CreditWindow` or memory-budget bounds (#4478).
#[derive(Clone, Debug)]
pub(super) struct SpillFailure {
    pub(super) reason: ForwardingIncompleteReason,
    pub(super) detail: String,
    pub(super) dropped_count: usize,
    pub(super) dropped_domains: ReportDomains,
}

/// A live owner accepted links whose rows [`ForwardOutbox`] could not delete
/// while other links still wait for delivery. Unlike a [`SpillFailure`] it
/// drops nothing: the accepted links are delivered, and every row stays
/// durable for a successor to offer again (at-least-once).
#[derive(Debug)]
pub(super) struct DeleteFailure {
    detail: String,
}

/// Only an inspected outbox can establish that a previous balance has
/// drained. A worker without a Run folder has no such evidence.
#[derive(PartialEq, Eq)]
enum PriorOutbox {
    Missing,
    Uncounted,
    Counted,
}

/// Durable + memory-bounded outbound link queue with SQLite spill (#4478).
pub(super) struct ForwardOutbox {
    policy: ForwardDurabilityPolicy,
    store: Option<OutboxStore>,
    next_seq: u64,
    windows: BTreeMap<u32, TargetQueue>,
    in_memory_bytes: usize,
    loaded_seqs: BTreeSet<u64>,
    /// Seqs currently tracked in memory (in `windows` or handed out as
    /// `local_items`) that have NOT yet been persisted to SQLite.
    unpersisted_loaded: BTreeSet<u64>,
    spilled_count: usize,
    prior: PriorOutbox,
    /// Domain keys currently represented in in-memory windows per target.
    in_memory_domains: BTreeMap<u64, String>,
}

impl ForwardOutbox {
    pub(super) fn new(
        run_folder: Option<&Path>,
        policy: ForwardDurabilityPolicy,
        blocking: BlockingThreads,
    ) -> Self {
        let store = run_folder.map(|folder| {
            OutboxStore::new(
                folder.join(FORWARD_OUTBOX_FILE),
                policy.sync_writes,
                blocking,
            )
        });
        Self {
            policy,
            store,
            next_seq: 1,
            windows: BTreeMap::new(),
            in_memory_bytes: 0,
            loaded_seqs: BTreeSet::new(),
            unpersisted_loaded: BTreeSet::new(),
            spilled_count: 0,
            prior: PriorOutbox::Missing,
            in_memory_domains: BTreeMap::new(),
        }
    }

    /// Account for a predecessor's durable links before testing the stop signal.
    /// Loading links into delivery windows is a separate step for a live worker.
    async fn recover_pending(&mut self) -> Result<(), SpillFailure> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let stats = store
            .open_existing_stats()
            .await
            .map_err(|(error, count)| {
                self.prior = if count.is_some() {
                    PriorOutbox::Counted
                } else {
                    PriorOutbox::Uncounted
                };
                self.spilled_count = count.unwrap_or_default();
                let mut dropped_domains = ReportDomains::new(self.policy.report_domain_bytes);
                dropped_domains.truncated = true;
                SpillFailure {
                    reason: ForwardingIncompleteReason::OutboxSpillFailed,
                    detail: format!("failed reading pending forwarded links: {error}"),
                    dropped_count: 0,
                    dropped_domains,
                }
            })?;
        if let Some((count, max_seq)) = stats {
            self.prior = PriorOutbox::Counted;
            self.spilled_count = count;
            self.next_seq = max_seq.saturating_add(1);
        }
        Ok(())
    }

    async fn persist_entries(&self, entries: Vec<(u64, ForwardedLink)>) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.as_ref() else {
            return Err("no run folder configured for forward outbox spill".to_owned());
        };
        store.persist_entries(entries).await
    }

    /// Deletes the rows of links a live owner accepted. On failure the rows
    /// all stay and leave delivery to a successor. That is an error only
    /// while other links wait: with nothing undelivered the worker goes on,
    /// so links found later still reach their owner.
    async fn forget_accepted(&mut self, seqs: Vec<u64>) -> Result<(), DeleteFailure> {
        if seqs.is_empty() {
            return Ok(());
        }
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        // Loaded sequences include local admissions outside the target windows.
        let drained = self.loaded_seqs.is_empty() && !self.has_spilled();
        store
            .forget_accepted(seqs, drained.then_some(self.next_seq))
            .await
    }

    /// Persists any unpersisted `overflow` items to SQLite (even under
    /// `durability=off`) before incrementing `spilled_count`. If no spill store
    /// is configured or the SQLite write fails, fails closed without bumping
    /// `spilled_count` so links are never silently lost and the drain loop
    /// cannot enter a 0-sleep livelock (#4478).
    async fn persist_or_fail_spill_overflow(
        &mut self,
        overflow: Vec<(u64, ForwardedLink)>,
    ) -> Result<(), SpillFailure> {
        if overflow.is_empty() {
            return Ok(());
        }
        let mut already_persisted = 0_usize;
        let mut need_persist = Vec::new();
        for (seq, link) in overflow {
            if self.unpersisted_loaded.contains(&seq) {
                need_persist.push((seq, link));
            } else {
                already_persisted = already_persisted.saturating_add(1);
            }
        }
        if already_persisted > 0 {
            self.spilled_count = self.spilled_count.saturating_add(already_persisted);
        }
        if need_persist.is_empty() {
            return Ok(());
        }
        let persist_count = need_persist.len();
        let persist_seqs: Vec<u64> = need_persist.iter().map(|(seq, _)| *seq).collect();
        let mut domains = ReportDomains::new(self.policy.report_domain_bytes);
        domains.extend(need_persist.iter().map(|(_, link)| &link.domain_key));
        match self.persist_entries(need_persist).await {
            Ok(()) => {
                for seq in persist_seqs {
                    self.unpersisted_loaded.remove(&seq);
                }
                self.spilled_count = self.spilled_count.saturating_add(persist_count);
                Ok(())
            }
            Err(error) => {
                for seq in persist_seqs {
                    self.unpersisted_loaded.remove(&seq);
                }
                Err(SpillFailure {
                    reason: ForwardingIncompleteReason::OutboxSpillFailed,
                    detail: format!(
                        "failed spilling {persist_count} overflow forwarded link(s) to outbox: {error}"
                    ),
                    dropped_count: persist_count,
                    dropped_domains: domains,
                })
            }
        }
    }

    /// A spill failure aborts local admission too. Only the links that have
    /// no durable copy belong to the loss, the rest return to the spill.
    fn abandon_local(
        &mut self,
        mut failure: SpillFailure,
        local: &[(u64, ForwardedLink)],
    ) -> SpillFailure {
        for (seq, link) in local {
            self.loaded_seqs.remove(seq);
            if self.unpersisted_loaded.remove(seq) {
                failure.dropped_count = failure.dropped_count.saturating_add(1);
                failure.dropped_domains.insert(&link.domain_key);
            } else {
                self.spilled_count = self.spilled_count.saturating_add(1);
            }
        }
        failure
    }

    /// Enqueues newly discovered items, persisting under the effective
    /// durability policy and spilling excess items to SQLite whenever the
    /// memory budget (or per-target `CreditWindow` cap) would be exceeded.
    /// Returns any items already owned by `local_partition` under `map`, or a
    /// terminal [`SpillFailure`] if overflow links could not be spilled.
    pub(super) async fn enqueue(
        &mut self,
        items: Vec<ForwardedItem>,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardedLink)>, SpillFailure> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut assigned: Vec<(u64, ForwardedLink)> = Vec::with_capacity(items.len());
        for item in items {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            assigned.push((seq, item_into_link(item)));
        }
        let batch_persisted = if self.policy.persist_pending && self.store.is_some() {
            match self.persist_entries(assigned.clone()).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(%error, "failed persisting pending forwarded links to outbox");
                    false
                }
            }
        } else {
            false
        };
        let mut to_spill_only: Vec<(u64, ForwardedLink)> = Vec::new();
        let mut local_items: Vec<(u64, ForwardedLink)> = Vec::new();
        for (seq, link) in assigned {
            if !batch_persisted {
                self.unpersisted_loaded.insert(seq);
            }
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.loaded_seqs.insert(seq);
                local_items.push((seq, link));
                continue;
            }
            let est_bytes = estimate_link_bytes(&link);
            let fits_budget = self.policy.memory_budget_bytes > 0
                && self.in_memory_bytes.saturating_add(est_bytes)
                    <= self.policy.memory_budget_bytes;
            let can_spill = self.store.is_some();
            if fits_budget || !can_spill {
                let target_queue = self.windows.entry(owner).or_default();
                let domain_key = link.domain_key.clone();
                match target_queue.push(seq, link, est_bytes) {
                    Ok(()) => {
                        self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                        self.loaded_seqs.insert(seq);
                        self.in_memory_domains.insert(seq, domain_key);
                    }
                    Err(overflow_link) => {
                        to_spill_only.push((seq, *overflow_link));
                    }
                }
            } else {
                to_spill_only.push((seq, link));
            }
        }
        if let Err(err) = self.persist_or_fail_spill_overflow(to_spill_only).await {
            return Err(self.abandon_local(err, &local_items));
        }
        Ok(local_items)
    }

    /// Reloads spilled links from SQLite into in-memory windows as budget and
    /// `CreditWindow` capacity allow. At `memory_budget_bytes == 0`, reloads
    /// up to one batch (`MAX_BATCH_LINKS`) whenever no in-memory links remain.
    pub(super) async fn refill_from_spill(
        &mut self,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardedLink)>, SpillFailure> {
        if self.spilled_count == 0 {
            return Ok(Vec::new());
        }
        let zero_budget = self.policy.memory_budget_bytes == 0;
        if zero_budget && !self.in_memory_domains.is_empty() {
            return Ok(Vec::new());
        }
        if !zero_budget && self.in_memory_bytes >= self.policy.memory_budget_bytes {
            return Ok(Vec::new());
        }
        let Some(store) = self.store.as_ref() else {
            return Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "outbox expected {} spilled link(s) with no spill store configured",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            });
        };
        let limit = if zero_budget {
            MAX_BATCH_LINKS
        } else {
            MAX_BATCH_LINKS * 4
        };
        let rows = store
            .read_unloaded(self.loaded_seqs.clone(), limit)
            .await
            .map_err(|error| SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "failed reloading {} spilled forwarded link(s) from outbox: {error}",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            })?;
        if rows.is_empty() {
            return Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "outbox expected {} spilled link(s) but SQLite returned no unloaded rows",
                    self.spilled_count
                ),
                dropped_count: 0,
                dropped_domains: ReportDomains::new(self.policy.report_domain_bytes),
            });
        }

        let mut local_items = Vec::new();
        for (seq, link) in rows {
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.spilled_count = self.spilled_count.saturating_sub(1);
                self.loaded_seqs.insert(seq);
                local_items.push((seq, link));
                continue;
            }
            let est_bytes = estimate_link_bytes(&link);
            if !zero_budget
                && !self.in_memory_domains.is_empty()
                && self.in_memory_bytes.saturating_add(est_bytes) > self.policy.memory_budget_bytes
            {
                break;
            }
            let queue = self.windows.entry(owner).or_default();
            if queue.is_full() {
                continue;
            }
            let domain_key = link.domain_key.clone();
            if queue.push(seq, link, est_bytes).is_ok() {
                self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                self.loaded_seqs.insert(seq);
                self.in_memory_domains.insert(seq, domain_key);
                self.spilled_count = self.spilled_count.saturating_sub(1);
            }
        }
        Ok(local_items)
    }

    pub(super) fn target_ids(&self) -> Vec<u32> {
        self.windows.keys().copied().collect()
    }

    pub(super) fn target_has_unacked(&self, target: u32) -> bool {
        self.windows
            .get(&target)
            .is_some_and(TargetQueue::has_unacked)
    }

    pub(super) fn take_batch(&mut self, target: u32) -> Option<(Vec<u64>, Vec<ForwardedLink>)> {
        self.windows.get_mut(&target)?.take_batch()
    }

    /// Settles the in-flight batch `target` acknowledged, however many of its
    /// links were new to that owner, and returns how many links it held.
    pub(super) async fn acknowledge_batch(
        &mut self,
        target: u32,
        credits_granted: u32,
    ) -> Result<usize, DeleteFailure> {
        let Some(queue) = self.windows.get_mut(&target) else {
            return Ok(0);
        };
        let (seqs, freed_bytes) = queue.acknowledge(credits_granted);
        let acked_count = seqs.len();
        self.in_memory_bytes = self.in_memory_bytes.saturating_sub(freed_bytes);
        let mut persisted_seqs = Vec::with_capacity(seqs.len());
        for seq in seqs {
            self.loaded_seqs.remove(&seq);
            self.in_memory_domains.remove(&seq);
            if !self.unpersisted_loaded.remove(&seq) {
                persisted_seqs.push(seq);
            }
        }
        self.forget_accepted(persisted_seqs).await?;
        Ok(acked_count)
    }

    /// Re-inserts items whose local admission failed (e.g. because
    /// `local_partition` itself ended before `admit_forwarded` ran) back into
    /// `outbox` under `local_partition` so the pending count remains exact and
    /// ownership can be re-resolved off the ended local Partition (#4478).
    /// Persists any `CreditWindow` overflow to SQLite (even on `durability=off`)
    /// or returns a terminal [`SpillFailure`].
    pub(super) async fn restore_local_unadmitted(
        &mut self,
        local_partition: u32,
        items: Vec<(u64, ForwardedLink)>,
    ) -> Result<(), SpillFailure> {
        let mut spill_overflow = Vec::new();
        for (seq, link) in items {
            let est_bytes = estimate_link_bytes(&link);
            let domain_key = link.domain_key.clone();
            let queue = self.windows.entry(local_partition).or_default();
            match queue.push(seq, link, est_bytes) {
                Ok(()) => {
                    self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                    self.loaded_seqs.insert(seq);
                    self.in_memory_domains.insert(seq, domain_key);
                }
                Err(overflow_link) => {
                    self.loaded_seqs.remove(&seq);
                    self.in_memory_domains.remove(&seq);
                    spill_overflow.push((seq, *overflow_link));
                }
            }
        }
        self.persist_or_fail_spill_overflow(spill_overflow).await
    }

    pub(super) async fn mark_local_admitted(&mut self, seqs: &[u64]) -> Result<(), DeleteFailure> {
        let mut persisted_seqs = Vec::with_capacity(seqs.len());
        for &seq in seqs {
            self.loaded_seqs.remove(&seq);
            self.in_memory_domains.remove(&seq);
            if !self.unpersisted_loaded.remove(&seq) {
                persisted_seqs.push(seq);
            }
        }
        self.forget_accepted(persisted_seqs).await
    }

    pub(super) fn fail_in_flight(&mut self, target: u32) {
        if let Some(queue) = self.windows.get_mut(&target) {
            queue.fail_in_flight();
        }
    }

    pub(super) fn is_credit_stalled(&self, target: u32) -> bool {
        self.windows
            .get(&target)
            .is_some_and(|q| q.has_unacked() && q.credits() == 0 && q.in_flight_seqs.is_empty())
    }

    /// Reclassifies all in-memory unacked items against an updated
    /// [`PartitionMap`], moving items whose domain owner changed to their new
    /// target window, persisting any `CreditWindow` overflow to SQLite (even
    /// under `durability=off`), and returning any items now owned by
    /// `local_partition`.
    pub(super) async fn reclassify_all(
        &mut self,
        map: &PartitionMap,
        local_partition: u32,
    ) -> Result<Vec<(u64, ForwardedLink)>, SpillFailure> {
        let targets: Vec<u32> = self.windows.keys().copied().collect();
        let mut drained = Vec::new();
        for target in targets {
            if let Some(mut queue) = self.windows.remove(&target) {
                let (items, bytes) = queue.drain_all_unacked();
                self.in_memory_bytes = self.in_memory_bytes.saturating_sub(bytes);
                drained.extend(items);
            }
        }
        let mut local_items = Vec::new();
        let mut spill_overflow = Vec::new();
        for (seq, link, est_bytes) in drained {
            let owner = map.owner_of(&link.domain_key).partition;
            if owner == local_partition {
                self.in_memory_domains.remove(&seq);
                local_items.push((seq, link));
                continue;
            }
            let queue = self.windows.entry(owner).or_default();
            match queue.push(seq, link, est_bytes) {
                Ok(()) => {
                    self.in_memory_bytes = self.in_memory_bytes.saturating_add(est_bytes);
                }
                Err(overflow_link) => {
                    self.loaded_seqs.remove(&seq);
                    self.in_memory_domains.remove(&seq);
                    spill_overflow.push((seq, *overflow_link));
                }
            }
        }
        if let Err(err) = self.persist_or_fail_spill_overflow(spill_overflow).await {
            return Err(self.abandon_local(err, &local_items));
        }
        Ok(local_items)
    }

    /// Distinct domain keys among all unacked (in-memory and spilled) links
    /// currently targeting `target` under `map`.
    pub(super) async fn domains_for_target(
        &self,
        target: u32,
        map: &PartitionMap,
    ) -> Result<Vec<String>, String> {
        let mut domains = BTreeSet::new();
        if let Some(queue) = self.windows.get(&target) {
            for seq in queue.in_flight_seqs.iter().chain(queue.pending_seqs.iter()) {
                if let Some(dk) = self.in_memory_domains.get(seq) {
                    domains.insert(dk.clone());
                }
            }
        }
        if self.spilled_count > 0
            && let Some(store) = self.store.as_ref()
        {
            domains.extend(store.domains_for_target(target, map.clone()).await?);
        }
        Ok(domains.into_iter().collect())
    }

    /// Keep known keys even when the spilled rows cannot all be read.
    async fn collect_unacked_domains(&self, mut domains: ReportDomains) -> ReportDomains {
        domains.extend(self.in_memory_domains.values());
        if self.spilled_count > 0
            && let Some(store) = self.store.as_ref()
        {
            return store.report_domains(domains).await;
        }
        domains
    }

    /// Flushes any unpersisted in-memory outbox links and buffered inbox/channel
    /// items into `forward-outbox.sqlite` before exiting on forwarder
    /// replacement (`run.resume`) so the replacement task recovers 100% of
    /// undelivered links without poisoning `incomplete_forwards` (#4478).
    async fn flush_for_replacement(
        &mut self,
        extra_items: Vec<ForwardedItem>,
    ) -> Result<(), SpillFailure> {
        let mut to_persist: Vec<(u64, ForwardedLink)> = Vec::new();
        if !self.unpersisted_loaded.is_empty() {
            for queue in self.windows.values_mut() {
                let (drained, _) = queue.drain_all_unacked();
                for (seq, link, _) in drained {
                    if self.unpersisted_loaded.remove(&seq) {
                        to_persist.push((seq, link));
                    } else {
                        // Loading this row removed it from the spill count. The
                        // durable copy remains even when the new write fails.
                        self.spilled_count = self.spilled_count.saturating_add(1);
                    }
                }
            }
            self.windows.clear();
            self.in_memory_domains.clear();
            self.in_memory_bytes = 0;
            self.loaded_seqs.clear();
        }
        for item in extra_items {
            let seq = self.next_seq;
            self.next_seq = self.next_seq.saturating_add(1);
            to_persist.push((seq, item_into_link(item)));
        }
        if to_persist.is_empty() {
            return Ok(());
        }
        let count = to_persist.len();
        let mut domains = ReportDomains::new(self.policy.report_domain_bytes);
        domains.extend(to_persist.iter().map(|(_, link)| &link.domain_key));
        match self.persist_entries(to_persist).await {
            Ok(()) => {
                self.spilled_count = self.spilled_count.saturating_add(count);
                Ok(())
            }
            Err(error) => Err(SpillFailure {
                reason: ForwardingIncompleteReason::OutboxSpillFailed,
                detail: format!(
                    "failed flushing {count} forwarded link(s) to outbox during forwarder replacement: {error}"
                ),
                dropped_count: count,
                dropped_domains: domains,
            }),
        }
    }

    pub(super) fn total_unacked_count(&self) -> usize {
        let mem: usize = self.windows.values().map(TargetQueue::unacked_len).sum();
        mem.saturating_add(self.spilled_count)
    }

    pub(super) fn has_unacked(&self) -> bool {
        self.spilled_count > 0 || self.windows.values().any(TargetQueue::has_unacked)
    }

    pub(super) fn has_spilled(&self) -> bool {
        self.spilled_count > 0
    }
}

pub(super) struct ForwarderDrainContext<'a> {
    pub(super) target: &'a ForwarderTarget,
    pub(super) state: &'a Arc<State>,
    pub(super) runtime: &'a CrawlRuntime,
    pub(super) peer: &'a Arc<dyn GroupPeer>,
    pub(super) clock: &'a Clock,
    pub(super) starter: &'a TaskStarter,
    pub(super) handle: &'a Arc<ForwarderHandle>,
    pub(super) stop_rx: &'a mut watch::Receiver<ForwarderStop>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrainOutcome {
    Drained,
    Cancelled,
    Replaced,
    TerminalIncomplete,
}

enum LocalAdmitOutcome {
    Admitted,
    LocalEnded(String),
    LocalBusy(String),
    Failed(String),
    SpillFailed(SpillFailure),
    DeleteFailed(DeleteFailure),
}

enum LocalHandled {
    Progressed,
    Retryable(String),
}

enum DrainStop {
    Replaced,
    Cancelled(&'static str),
    NoLiveOwner(String),
    DeadlineExceeded(String),
    Spill(SpillFailure),
    Delete(DeleteFailure),
}

impl From<SpillFailure> for DrainStop {
    fn from(error: SpillFailure) -> Self {
        Self::Spill(error)
    }
}

impl From<DeleteFailure> for DrainStop {
    fn from(error: DeleteFailure) -> Self {
        Self::Delete(error)
    }
}

async fn admit_local_reclassified(
    outbox: &mut ForwardOutbox,
    local_items: Vec<(u64, ForwardedLink)>,
    ctx: &ForwarderDrainContext<'_>,
) -> LocalAdmitOutcome {
    if local_items.is_empty() {
        return LocalAdmitOutcome::Admitted;
    }
    let seqs: Vec<u64> = local_items.iter().map(|(seq, _)| *seq).collect();
    let seeds = local_items
        .iter()
        .cloned()
        .map(|(_, link)| link.into_seed())
        .collect();
    match ctx
        .runtime
        .admit_forwarded(&ctx.target.local_run_id, seeds)
        .await
    {
        // The links stay pending for `run.report` until their rows are gone,
        // or kept after a failed delete.
        Ok(_) => match outbox.mark_local_admitted(&seqs).await {
            Ok(()) => {
                ctx.handle.note_resolved(seqs.len());
                LocalAdmitOutcome::Admitted
            }
            Err(error) => LocalAdmitOutcome::DeleteFailed(error),
        },
        Err(error) => {
            let msg = error.code();
            if let Err(spill_err) = outbox
                .restore_local_unadmitted(ctx.target.local_partition, local_items)
                .await
            {
                return LocalAdmitOutcome::SpillFailed(spill_err);
            }
            let detail = format!(
                "local Partition `{}` could not admit reclassified links: {msg}",
                ctx.target.local_run_id
            );
            if error.code() == goodfetch_protocol::run::RUN_NOT_FOUND.name {
                LocalAdmitOutcome::LocalEnded(detail)
            } else if error.code() == goodfetch_protocol::run::RUN_BUSY.name || error.retryable() {
                LocalAdmitOutcome::LocalBusy(detail)
            } else {
                LocalAdmitOutcome::Failed(detail)
            }
        }
    }
}

/// Admits items newly owned by `local_partition`; if `local_partition` itself
/// has ended (`run_not_found`), refreshes ownership off `local_partition` to
/// another live Partition (never reopening `local_partition`).
async fn handle_local_items(
    outbox: &mut ForwardOutbox,
    local_items: Vec<(u64, ForwardedLink)>,
    map: &PartitionMap,
    ctx: &ForwarderDrainContext<'_>,
) -> Result<LocalHandled, DrainStop> {
    if local_items.is_empty() {
        return Ok(LocalHandled::Progressed);
    }
    let local_domains: BTreeSet<String> = local_items
        .iter()
        .map(|(_, link)| link.domain_key.clone())
        .collect();
    match admit_local_reclassified(outbox, local_items, ctx).await {
        LocalAdmitOutcome::Admitted => Ok(LocalHandled::Progressed),
        LocalAdmitOutcome::SpillFailed(err) => Err(DrainStop::Spill(err)),
        LocalAdmitOutcome::DeleteFailed(err) => Err(DrainStop::Delete(err)),
        LocalAdmitOutcome::LocalBusy(detail) => {
            tracing::debug!(%detail, "local Partition busy/fenced for reclassified links; retrying");
            Ok(LocalHandled::Retryable(detail))
        }
        LocalAdmitOutcome::Failed(detail) => Err(DrainStop::NoLiveOwner(detail)),
        LocalAdmitOutcome::LocalEnded(detail) => {
            match refresh_ownership_for_target(outbox, ctx.target.local_partition, map, ctx).await {
                RefreshOutcome::Refreshed => {
                    let updated_map = Arc::clone(&ctx.target.map.read());
                    let moved_off_local = updated_map.map_epoch > map.map_epoch
                        && local_domains.iter().any(|domain| {
                            updated_map.owner_of(domain).partition != ctx.target.local_partition
                        });
                    if moved_off_local {
                        Ok(LocalHandled::Progressed)
                    } else {
                        tracing::debug!(
                            %detail,
                            map_epoch = updated_map.map_epoch,
                            "ended local Partition owner refresh left local domains unchanged; backing off"
                        );
                        Ok(LocalHandled::Retryable(detail))
                    }
                }
                RefreshOutcome::TerminalNoLiveOwner(term) => Err(DrainStop::NoLiveOwner(term)),
                RefreshOutcome::Retryable(retry) => {
                    tracing::debug!(%detail, %retry, "ended local Partition owner refresh retryable");
                    Ok(LocalHandled::Retryable(retry))
                }
            }
        }
    }
}

enum RefreshOutcome {
    Refreshed,
    Retryable(String),
    TerminalNoLiveOwner(String),
}

async fn refresh_ownership_for_target(
    outbox: &mut ForwardOutbox,
    target: u32,
    current_map: &PartitionMap,
    ctx: &ForwarderDrainContext<'_>,
) -> RefreshOutcome {
    // Asking about a partial list could settle the crawl for links whose
    // domain is unknown here.
    let domains = match outbox.domains_for_target(target, current_map).await {
        Ok(domains) => domains,
        Err(error) => {
            return RefreshOutcome::Retryable(format!(
                "cannot read the domains to refresh: {error}"
            ));
        }
    };
    if domains.is_empty() {
        return RefreshOutcome::Refreshed;
    }
    let mut latest_map = current_map.clone();
    let mut any_unresolved_retryable: Option<String> = None;
    for domain_key in domains {
        if latest_map.owner_of(&domain_key).partition != target {
            continue;
        }
        let req = ResolveForwardOwnerRequest {
            crawl_id: ctx.target.crawl_id.clone(),
            domain_key: domain_key.clone(),
            ended_partition: target,
            known_map_epoch: latest_map.map_epoch,
        };
        let payload =
            serde_json::to_value(&req).expect("invariant: ResolveForwardOwnerRequest encodes");
        let raw = match ctx
            .peer
            .call_lead_extension(PEER_RESOLVE_FORWARD_OWNER.to_owned(), payload)
            .await
        {
            Ok(raw) => raw,
            Err(error) => {
                any_unresolved_retryable = Some(format!(
                    "refreshing the live owner failed ({})",
                    error.code()
                ));
                continue;
            }
        };
        let Ok(resp) = serde_json::from_value::<ResolveForwardOwnerResponse>(raw) else {
            any_unresolved_retryable =
                Some("invalid `partition.resolve_owner` response".to_owned());
            continue;
        };
        if resp.owner.is_some()
            && let Some(updated_map) = resp.map
            && updated_map.map_epoch > latest_map.map_epoch
        {
            latest_map = updated_map;
        }
        if resp.owner.is_none() {
            let reason = resp
                .reason
                .unwrap_or(ResolveForwardOwnerReason::HandoffUnavailable);
            if reason == ResolveForwardOwnerReason::NoLiveOwner {
                return RefreshOutcome::TerminalNoLiveOwner(format!(
                    "no live Partition remains to accept forwarded links after Partition {target} ended"
                ));
            }
            any_unresolved_retryable = Some(format!("live owner not yet ready ({reason})"));
        }
    }
    if latest_map.map_epoch > current_map.map_epoch
        && let Err(error) = ctx
            .state
            .apply_published_map(&ctx.target.crawl_id, latest_map, None)
            .await
    {
        return RefreshOutcome::Retryable(format!(
            "cannot install the refreshed Partition map: {error}"
        ));
    }
    if let Some(err) = any_unresolved_retryable {
        RefreshOutcome::Retryable(err)
    } else {
        RefreshOutcome::Refreshed
    }
}

async fn absorb_ready_channels(
    outbox: &mut ForwardOutbox,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    map: &PartitionMap,
    local_partition: u32,
    handle: &ForwarderHandle,
) -> Result<Vec<(u64, ForwardedLink)>, SpillFailure> {
    let mut local_items = Vec::new();
    let overflow = handle.take_overflow_inbox();
    if !overflow.is_empty() {
        local_items.extend(
            outbox
                .enqueue(overflow, map, local_partition)
                .await
                .map_err(|err| outbox.abandon_local(err, &local_items))?,
        );
    }
    while let Ok(more) = rx.try_recv() {
        local_items.extend(
            outbox
                .enqueue(more, map, local_partition)
                .await
                .map_err(|err| outbox.abandon_local(err, &local_items))?,
        );
    }
    local_items.extend(
        outbox
            .refill_from_spill(map, local_partition)
            .await
            .map_err(|err| outbox.abandon_local(err, &local_items))?,
    );
    Ok(local_items)
}

#[derive(Default)]
struct PerTargetStalls {
    deadlines: BTreeMap<u32, tokio::time::Instant>,
    next_retry_at: BTreeMap<u32, tokio::time::Instant>,
    last_error: BTreeMap<u32, String>,
    fallback_deadline: Option<tokio::time::Instant>,
}

impl PerTargetStalls {
    fn mark_stalled(
        &mut self,
        target: u32,
        now: tokio::time::Instant,
        delivery_deadline: Duration,
        detail: String,
    ) {
        self.deadlines
            .entry(target)
            .or_insert_with(|| now + delivery_deadline);
        self.next_retry_at.insert(target, now + FORWARD_RETRY_DELAY);
        self.last_error.insert(target, detail);
    }

    fn clear_target(&mut self, target: u32) {
        self.deadlines.remove(&target);
        self.next_retry_at.remove(&target);
        self.last_error.remove(&target);
    }

    fn prune_inactive(&mut self, outbox: &ForwardOutbox) {
        self.deadlines
            .retain(|&target, _| outbox.target_has_unacked(target));
        self.next_retry_at
            .retain(|&target, _| outbox.target_has_unacked(target));
        self.last_error
            .retain(|&target, _| outbox.target_has_unacked(target));
    }

    fn earliest_expired(&self, now: tokio::time::Instant) -> Option<String> {
        self.deadlines
            .iter()
            .filter(|(_, deadline)| now >= **deadline)
            .min_by_key(|(target, deadline)| (**deadline, **target))
            .map(|(&target, _)| {
                self.last_error
                    .get(&target)
                    .cloned()
                    .unwrap_or_else(|| format!("target Partition {target} stalled"))
            })
    }

    fn next_wake(&self) -> Option<tokio::time::Instant> {
        self.next_retry_at
            .values()
            .chain(self.deadlines.values())
            .copied()
            .min()
    }
}

async fn sleep_or_cancel(
    duration: Duration,
    ctx: &mut ForwarderDrainContext<'_>,
) -> Result<(), DrainStop> {
    tokio::select! {
        () = ctx.starter.cancelled() => Err(DrainStop::Cancelled("during retry backoff")),
        changed = ctx.stop_rx.changed() => {
            let stop = if changed.is_err() {
                ForwarderStop::Cancelled
            } else {
                *ctx.stop_rx.borrow()
            };
            match stop {
                ForwarderStop::Running => Ok(()),
                ForwarderStop::Replaced => Err(DrainStop::Replaced),
                ForwarderStop::Cancelled => Err(DrainStop::Cancelled("during retry backoff")),
            }
        }
        () = ctx.clock.sleep(duration) => Ok(()),
    }
}

fn stop_reason(starter: &TaskStarter, stop_rx: &watch::Receiver<ForwarderStop>) -> ForwarderStop {
    match *stop_rx.borrow() {
        ForwarderStop::Replaced => ForwarderStop::Replaced,
        ForwarderStop::Cancelled => ForwarderStop::Cancelled,
        ForwarderStop::Running if starter.is_cancelled() => ForwarderStop::Cancelled,
        ForwarderStop::Running => ForwarderStop::Running,
    }
}

enum ForwardingReport<'a> {
    Incomplete(
        &'a ForwardingIncompleteRecord,
        Option<&'a ForwardingSettlement>,
    ),
    Recovered(
        Option<&'a ForwardingIncompleteRecord>,
        &'a ForwardingSettlement,
    ),
}

impl ForwardingReport<'_> {
    fn request(&self, crawl_id: &RunId, budget: Option<u64>) -> (&'static str, Value) {
        use crate::handoff::{ForwardRecoveredRequest, PEER_FORWARD_RECOVERED};
        let (record, settlement) = match *self {
            Self::Incomplete(record, settlement) => (record, settlement),
            Self::Recovered(Some(record), settlement) => (record, Some(settlement)),
            Self::Recovered(None, settlement) => {
                return (
                    PEER_FORWARD_RECOVERED,
                    serde_json::to_value(ForwardRecoveredRequest {
                        crawl_id: crawl_id.clone(),
                        settlement: settlement.clone(),
                    })
                    .expect("invariant: ForwardRecoveredRequest encodes"),
                );
            }
        };
        let mut record = record.clone();
        let mut settlement = settlement.cloned();
        if let Some(bytes) = budget {
            State::trim_diagnostic(&mut record, settlement.as_mut(), bytes);
        }
        (
            PEER_REPORT_INCOMPLETE_FORWARD,
            serde_json::to_value(ReportIncompleteForwardRequest {
                crawl_id: crawl_id.clone(),
                record,
                settlement,
            })
            .expect("invariant: ReportIncompleteForwardRequest encodes"),
        )
    }
}

#[derive(PartialEq, Eq)]
enum LocalCommit {
    Advanced,
    Unchanged,
    Unavailable,
}

async fn report_terminal(
    crawl_id: &RunId,
    mut peer: Option<&Arc<dyn GroupPeer>>,
    state: Option<&Arc<State>>,
    report: ForwardingReport<'_>,
) -> LocalCommit {
    // A final revision may have no later total to carry it. Retry its
    // idempotent snapshot once, only where the first attempt failed.
    let (entry, settlement) = match report {
        ForwardingReport::Incomplete(record, settlement) => (Some(record), settlement),
        ForwardingReport::Recovered(record, settlement) => (record, Some(settlement)),
    };
    let mut uncommitted = state;
    let mut committed = LocalCommit::Unavailable;
    for _ in 0..2 {
        if let Some(local) = uncommitted.take() {
            match local
                .record_forwarding(crawl_id, entry.cloned(), settlement.cloned())
                .await
            {
                Ok(true) => committed = LocalCommit::Advanced,
                Ok(false) => committed = LocalCommit::Unchanged,
                Err(error) => {
                    tracing::warn!(%crawl_id, %error, "could not commit forwarding status locally");
                    if error.code() != ProtocolFailure::InvalidParams.name() {
                        uncommitted = Some(local);
                    }
                }
            }
        }
        // A failure remains useful if only the Lead can record it. A
        // recovery must never outrun its evidence on the source.
        if matches!(report, ForwardingReport::Recovered(..)) && committed != LocalCommit::Advanced {
            continue;
        }
        if let Some(lead) = peer.take() {
            let budget = state.map_or(Some(0), |state| state.report_limit(crawl_id));
            let (method, payload) = report.request(crawl_id, budget);
            if let Err(error) = lead.call_lead_extension(method.to_owned(), payload).await {
                // Earlier peer minors do not speak the recovery extension.
                // Never send them an incomplete record with no failure.
                if matches!(report, ForwardingReport::Recovered(None, _))
                    && error.code() == ProtocolFailure::MethodNotFound.name()
                {
                    continue;
                }
                tracing::warn!(%crawl_id, %error, "could not report forwarding status to the Lead");
                if error.code() != ProtocolFailure::InvalidParams.name() {
                    peer = Some(lead);
                }
            }
        }
        if uncommitted.is_none() && peer.is_none() {
            break;
        }
    }
    committed
}

/// Every worker exit that can strand accepted links closes admission before
/// inspecting the outbox. Even a sender already holding a channel permit
/// must have finished by the time we build the terminal report.
async fn settle_forwarder(
    outbox: &mut ForwardOutbox,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    stop: DrainStop,
    ctx: &ForwarderDrainContext<'_>,
) -> DrainOutcome {
    let mut buffered = ctx.handle.close_inbox();
    rx.close();
    while let Some(more) = rx.recv().await {
        buffered.extend(more);
    }

    // A replacement may meet a failed delete. The rows remain durable,
    // but an overflow has already lost links and cannot be handed off.
    let overflow = ctx.handle.overflow_loss();
    let stop = match stop {
        DrainStop::Cancelled(_) | DrainStop::Delete(_)
            if stop_reason(ctx.starter, ctx.stop_rx) == ForwarderStop::Replaced =>
        {
            DrainStop::Replaced
        }
        other => other,
    };
    let overflowed = overflow.is_some();
    let (mut dropped, mut domains) =
        overflow.unwrap_or_else(|| (0, ReportDomains::new(outbox.policy.report_domain_bytes)));
    let (reason, detail) = if overflowed {
        if let DrainStop::Spill(error) = stop {
            dropped = dropped.saturating_add(error.dropped_count);
            domains.truncated |= error.dropped_domains.truncated;
            domains.extend(error.dropped_domains.keys);
        }
        (
            ForwardingIncompleteReason::OverflowInboxFull,
            "forwarder overflow inbox full".to_owned(),
        )
    } else {
        match stop {
            DrainStop::Replaced => {
                let Err(error) = outbox
                    .flush_for_replacement(std::mem::take(&mut buffered))
                    .await
                else {
                    return DrainOutcome::Replaced;
                };
                dropped = error.dropped_count;
                domains = error.dropped_domains;
                (error.reason, error.detail)
            }
            DrainStop::Cancelled(phase) => {
                (ForwardingIncompleteReason::Cancelled, phase.to_owned())
            }
            DrainStop::DeadlineExceeded(detail) => {
                (ForwardingIncompleteReason::DeadlineExceeded, detail)
            }
            DrainStop::NoLiveOwner(detail) => (ForwardingIncompleteReason::NoLiveOwner, detail),
            DrainStop::Spill(error) => {
                dropped = error.dropped_count;
                domains = error.dropped_domains;
                (error.reason, error.detail)
            }
            DrainStop::Delete(error) => {
                (ForwardingIncompleteReason::OutboxSpillFailed, error.detail)
            }
        }
    };
    publish_incomplete(ctx, outbox, reason, detail, buffered, dropped, domains).await
}

/// A durable row belongs to the replacement worker. Only links without a
/// durable copy add to the cumulative losses for this source.
async fn publish_incomplete(
    ctx: &ForwarderDrainContext<'_>,
    outbox: &ForwardOutbox,
    reason: ForwardingIncompleteReason,
    detail: String,
    buffered: Vec<ForwardedItem>,
    dropped: usize,
    mut domains: ReportDomains,
) -> DrainOutcome {
    let lost = dropped
        .saturating_add(buffered.len())
        .saturating_add(outbox.unpersisted_loaded.len());
    let pending = outbox
        .total_unacked_count()
        .saturating_sub(outbox.unpersisted_loaded.len());
    if reason == ForwardingIncompleteReason::Cancelled && lost == 0 && pending == 0 {
        return DrainOutcome::Cancelled;
    }
    domains.extend(buffered.into_iter().map(|item| item.domain_key));
    domains.extend(
        outbox
            .unpersisted_loaded
            .iter()
            .filter_map(|seq| outbox.in_memory_domains.get(seq)),
    );
    let (mut settlement, prior) = next_settlement(ctx, Some(&mut domains));
    settlement.count_unknown = outbox.prior == PriorOutbox::Uncounted;
    if lost > 0 {
        let total = settlement.lost.entry(reason).or_default();
        *total = total.saturating_add(u64::try_from(lost).unwrap_or(u64::MAX));
    }
    settlement.lost_domains_truncated = domains.truncated && !settlement.lost.is_empty();
    let mut all = outbox.collect_unacked_domains(domains.clone()).await;
    // A missing or unreadable file says nothing about the previous rows.
    // Fresh losses are disjoint from that lower bound.
    let mut count = lost_count(&settlement).saturating_add(pending);
    if outbox.prior != PriorOutbox::Counted
        && let PreviousBalance::Pending(lower) = prior
    {
        count = count.saturating_add(lower);
        settlement.count_unknown = true;
        all.truncated = true;
    }
    settlement.lost_domains = all
        .keys
        .iter()
        .map(|key| domains.keys.contains(key))
        .collect();
    let message = match reason {
        ForwardingIncompleteReason::Cancelled => {
            format!("forwarding cancelled {detail} with {count} undelivered link(s)")
        }
        ForwardingIncompleteReason::DeadlineExceeded => format!(
            "forwarding delivery deadline exceeded with {count} undelivered link(s): {detail}"
        ),
        _ => detail,
    };
    let record = ctx
        .handle
        .build_incomplete_record(reason, message, count, all);
    ctx.handle.record_terminal(&record, settlement.clone());
    tracing::warn!(
        crawl_id = %ctx.target.crawl_id,
        source_partition = ctx.target.local_partition,
        undelivered_count = record.undelivered_count,
        reason = %record.reason,
        "Partition link forwarding ended incomplete with structured error"
    );
    WorkerFailure { record, settlement }.publish(ctx).await;
    if reason == ForwardingIncompleteReason::Cancelled {
        DrainOutcome::Cancelled
    } else {
        DrainOutcome::TerminalIncomplete
    }
}

impl WorkerFailure {
    async fn publish(self, ctx: &ForwarderDrainContext<'_>) {
        let committed = report_terminal(
            &ctx.target.crawl_id,
            Some(ctx.peer),
            Some(ctx.state),
            ForwardingReport::Incomplete(&self.record, Some(&self.settlement)),
        )
        .await;
        ctx.handle.source.lock().uncommitted =
            (committed == LocalCommit::Unavailable).then_some(self);
    }

    async fn retry(ctx: &ForwarderDrainContext<'_>) {
        let previous = ctx.handle.source.lock().uncommitted.clone();
        if let Some(mut failure) = previous {
            let limit = ctx.target.durability.report_domain_bytes;
            let current = ctx.state.report_limit(&ctx.target.crawl_id);
            if let Some(bytes) = current {
                State::trim_diagnostic(
                    &mut failure.record,
                    Some(&mut failure.settlement),
                    bytes.min(limit),
                );
            } else {
                State::trim_failure(
                    &mut failure.record,
                    Some(&mut failure.settlement),
                    &mut DomainBudget::new(limit),
                );
            }
            failure.publish(ctx).await;
        }
    }
}

fn lost_count(settlement: &ForwardingSettlement) -> usize {
    usize::try_from(settlement.lost_count()).unwrap_or(usize::MAX)
}

enum PreviousBalance {
    Settled,
    /// An earlier inspection counted an empty table but could not read it.
    Empty,
    /// The lower bound can be zero when even the row count was unavailable.
    Pending(usize),
}

/// Read the previous outcome only after the predecessor released its outbox.
/// Keep permanent losses separate from rows a successor may recover.
fn next_settlement(
    ctx: &ForwarderDrainContext<'_>,
    domains: Option<&mut ReportDomains>,
) -> (ForwardingSettlement, PreviousBalance) {
    let mut next = ForwardingSettlement {
        source_partition: ctx.target.local_partition,
        source_run_id: ctx.target.local_run_id.clone(),
        revision: 1,
        recovered: false,
        lost: BTreeMap::new(),
        lost_domains: Vec::new(),
        lost_domains_truncated: false,
        count_unknown: false,
        unclassified: None,
        deferred: None,
    };
    let registry = ctx.state.registry.read();
    let Some(crawl) = registry.known.get(&ctx.target.crawl_id) else {
        return (next, PreviousBalance::Settled);
    };
    let prior = crawl
        .incomplete_forwards
        .iter()
        .find(|f| next.same_worker(f));
    let committed = crawl
        .forwarding_settlements
        .iter()
        .find(|s| next.same_source(s));
    let source = ctx.handle.source.lock();
    let (previous, prior) = if let Some(failure) = &source.uncommitted
        && committed.is_none_or(|saved| saved.revision < failure.settlement.revision)
    {
        (&failure.settlement, Some(&failure.record))
    } else if let Some(saved) = committed {
        (saved, prior)
    } else {
        // An older peer recorded no distinction between durable rows and
        // lost links. An empty outbox cannot disprove that failure.
        return (next, PreviousBalance::Settled);
    };
    next.revision = previous.revision.saturating_add(1);
    next.lost.clone_from(&previous.lost);
    if let Some(previous_failure) = prior.filter(|_| !previous.recovered) {
        if let Some(domains) = domains {
            domains.truncated |= previous.lost_domains_truncated;
            domains.extend(
                previous_failure
                    .domains
                    .iter()
                    .zip(&previous.lost_domains)
                    .filter(|(_, lost)| **lost)
                    .map(|(name, _)| name),
            );
        }
        let pending = previous.pending(previous_failure);
        if pending > 0 || previous.count_unknown {
            return (
                next,
                PreviousBalance::Pending(usize::try_from(pending).unwrap_or(usize::MAX)),
            );
        }
        if previous_failure.undelivered_count == 0 {
            return (next, PreviousBalance::Empty);
        }
    }
    (next, PreviousBalance::Settled)
}

/// Only a successful drain can retire a pending balance. Keep recovery
/// visible until both the local writer and the Lead have answered.
async fn confirm_recovery(ctx: &ForwarderDrainContext<'_>) {
    let mut domains = ReportDomains::new(ctx.target.durability.report_domain_bytes);
    let (mut next, prior) = next_settlement(ctx, Some(&mut domains));
    if matches!(prior, PreviousBalance::Settled) {
        return;
    }
    let id = &ctx.target.crawl_id;
    let failure = if let Some(&reason) = next.lost.keys().next() {
        next.lost_domains = vec![true; domains.keys.len()];
        next.lost_domains_truncated = domains.truncated;
        Some(ctx.handle.build_incomplete_record(
            reason,
            "Some forwarded links could not be recovered".to_owned(),
            lost_count(&next),
            domains,
        ))
    } else {
        next.recovered = true;
        None
    };
    if report_terminal(
        id,
        Some(ctx.peer),
        Some(ctx.state),
        ForwardingReport::Recovered(failure.as_ref(), &next),
    )
    .await
        != LocalCommit::Advanced
    {
        return;
    }
    let mut guard = ctx.handle.state.lock();
    ctx.handle.source.lock().uncommitted = None;
    if guard.failure.is_none() {
        guard.failure = failure.map(ForwarderFailure::Recorded);
        guard.settlement = Some(next);
    }
}

pub(super) async fn drain_outbound_windows(
    outbox: &mut ForwardOutbox,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    ctx: &mut ForwarderDrainContext<'_>,
) -> DrainOutcome {
    match try_drain_outbound_windows(outbox, rx, ctx).await {
        Ok(()) => DrainOutcome::Drained,
        Err(stop) => settle_forwarder(outbox, rx, stop, ctx).await,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single forwarder drain loop coordinating batch send, 3-streak ownership refresh under per-target deadlines, local reclassification, spill refill, and cancellation"
)]
async fn try_drain_outbound_windows(
    outbox: &mut ForwardOutbox,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    ctx: &mut ForwarderDrainContext<'_>,
) -> Result<(), DrainStop> {
    let crawl_id = &ctx.target.crawl_id;
    let local_partition = ctx.target.local_partition;
    let local_run_id = &ctx.target.local_run_id;
    let mut not_live_streak: BTreeMap<u32, u32> = BTreeMap::new();
    let mut stalls = PerTargetStalls::default();
    let mut last_map_epoch = ctx.target.map.read().map_epoch;

    loop {
        match stop_reason(ctx.starter, ctx.stop_rx) {
            ForwarderStop::Running => {}
            ForwarderStop::Replaced => {
                return Err(DrainStop::Replaced);
            }
            ForwarderStop::Cancelled => {
                return Err(DrainStop::Cancelled("during drain"));
            }
        }

        let mut made_progress = false;
        let map = Arc::clone(&ctx.target.map.read());
        if map.map_epoch != last_map_epoch {
            last_map_epoch = map.map_epoch;
            not_live_streak.clear();
            stalls.next_retry_at.clear();
            made_progress = true;
            let local_reclassified = outbox.reclassify_all(&map, local_partition).await?;
            match handle_local_items(outbox, local_reclassified, &map, ctx).await? {
                LocalHandled::Progressed => {}
                LocalHandled::Retryable(detail) => {
                    stalls.mark_stalled(
                        local_partition,
                        ctx.clock.now(),
                        ctx.target.delivery_deadline,
                        detail,
                    );
                }
            }
        }

        let local_absorbed =
            absorb_ready_channels(outbox, rx, &map, local_partition, ctx.handle).await?;
        if !local_absorbed.is_empty() {
            match handle_local_items(outbox, local_absorbed, &map, ctx).await? {
                LocalHandled::Progressed => {
                    made_progress = true;
                }
                LocalHandled::Retryable(detail) => {
                    stalls.mark_stalled(
                        local_partition,
                        ctx.clock.now(),
                        ctx.target.delivery_deadline,
                        detail,
                    );
                }
            }
        }

        if !outbox.has_unacked() {
            return Ok(());
        }

        stalls.prune_inactive(outbox);
        if let Some(detail) = stalls.earliest_expired(ctx.clock.now()) {
            return Err(DrainStop::DeadlineExceeded(detail));
        }

        let targets = outbox.target_ids();
        for target in targets {
            let now = ctx.clock.now();
            if let Some(&deadline) = stalls.deadlines.get(&target)
                && now >= deadline
            {
                let detail = stalls
                    .last_error
                    .get(&target)
                    .cloned()
                    .unwrap_or_else(|| format!("target Partition {target} stalled"));
                return Err(DrainStop::DeadlineExceeded(detail));
            }
            if let Some(&retry_at) = stalls.next_retry_at.get(&target)
                && now < retry_at
            {
                continue;
            }
            stalls.next_retry_at.remove(&target);

            if target == local_partition {
                // Items restored after `local_partition` ended: reclassify if
                // map advanced, otherwise refresh ownership off `local_partition`.
                let latest_map = Arc::clone(&ctx.target.map.read());
                let re_local = outbox.reclassify_all(&latest_map, local_partition).await?;
                if re_local.is_empty() {
                    made_progress = true;
                } else {
                    match handle_local_items(outbox, re_local, &latest_map, ctx).await? {
                        LocalHandled::Progressed => {
                            stalls.clear_target(local_partition);
                            made_progress = true;
                        }
                        LocalHandled::Retryable(detail) => {
                            stalls.mark_stalled(
                                local_partition,
                                ctx.clock.now(),
                                ctx.target.delivery_deadline,
                                detail,
                            );
                        }
                    }
                }
                continue;
            }
            let Some(slot) = map.slot(target) else {
                let local_reclassified = outbox.reclassify_all(&map, local_partition).await?;
                match handle_local_items(outbox, local_reclassified, &map, ctx).await? {
                    LocalHandled::Progressed => {
                        made_progress = true;
                    }
                    LocalHandled::Retryable(detail) => {
                        stalls.mark_stalled(
                            local_partition,
                            ctx.clock.now(),
                            ctx.target.delivery_deadline,
                            detail,
                        );
                    }
                }
                continue;
            };

            if outbox.is_credit_stalled(target) {
                stalls.mark_stalled(
                    target,
                    ctx.clock.now(),
                    ctx.target.delivery_deadline,
                    format!(
                        "target Partition {target} granted zero send credits with {} pending link(s)",
                        outbox.total_unacked_count()
                    ),
                );
                continue;
            }

            let Some((_seqs, links)) = outbox.take_batch(target) else {
                continue;
            };
            let run_epoch = ctx.runtime.live_run_epoch(local_run_id).await.unwrap_or(1);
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
            let rpc_outcome = tokio::select! {
                () = ctx.starter.cancelled() => {
                    outbox.fail_in_flight(target);
                    return Err(DrainStop::Cancelled("awaiting acknowledgement"));
                }
                changed = ctx.stop_rx.changed() => {
                    let stop = if changed.is_err() {
                        ForwarderStop::Cancelled
                    } else {
                        *ctx.stop_rx.borrow()
                    };
                    match stop {
                        ForwarderStop::Running => continue,
                        ForwarderStop::Replaced => {
                            outbox.fail_in_flight(target);
                            return Err(DrainStop::Replaced);
                        }
                        ForwarderStop::Cancelled => {
                            outbox.fail_in_flight(target);
                            return Err(DrainStop::Cancelled("awaiting acknowledgement"));
                        }
                    }
                }
                res = ctx.peer.call_member_extension(
                    slot.member.clone(),
                    slot.peer_address.clone(),
                    PEER_FORWARD_LINKS.to_owned(),
                    payload,
                ) => res,
            };

            match rpc_outcome {
                Ok(raw) => {
                    if let Ok(resp) = serde_json::from_value::<ForwardLinksResponse>(raw) {
                        not_live_streak.remove(&target);
                        // The batch stays pending for `run.report` until its
                        // rows are gone, or kept after a failed delete.
                        let acked = outbox
                            .acknowledge_batch(target, resp.credits_granted)
                            .await?;
                        ctx.handle.note_resolved(acked);
                        made_progress = true;
                        stalls.clear_target(target);
                        if resp.credits_granted == 0 && outbox.is_credit_stalled(target) {
                            stalls.mark_stalled(
                                target,
                                ctx.clock.now(),
                                ctx.target.delivery_deadline,
                                format!(
                                    "target Partition {target} acknowledged batch with zero credits while pending links remained"
                                ),
                            );
                        }
                    } else {
                        outbox.fail_in_flight(target);
                        stalls.mark_stalled(
                            target,
                            ctx.clock.now(),
                            ctx.target.delivery_deadline,
                            format!(
                                "malformed `partition.forward_links` response from Partition {target}"
                            ),
                        );
                    }
                }
                Err(error) => {
                    // Never acknowledge(0) or silently drop on `run_not_found`:
                    // restore credits and keep all links pending for live-owner
                    // re-resolution and deduplication (ADR 0054, Q22, #4478).
                    outbox.fail_in_flight(target);
                    let msg = error.code();
                    let err_detail = format!(
                        "forwarding to Partition {target} (`{}`) failed: {msg}",
                        slot.run_id
                    );
                    if error.code() == goodfetch_protocol::run::RUN_NOT_FOUND.name {
                        let streak = not_live_streak.entry(target).or_insert(0);
                        *streak = streak.saturating_add(1);
                        if *streak >= MISSING_RUN_REFRESH_THRESHOLD {
                            match refresh_ownership_for_target(outbox, target, &map, ctx).await {
                                RefreshOutcome::Refreshed => {
                                    not_live_streak.remove(&target);
                                    let updated_map = Arc::clone(&ctx.target.map.read());
                                    if updated_map.map_epoch != last_map_epoch {
                                        last_map_epoch = updated_map.map_epoch;
                                        stalls.next_retry_at.clear();
                                        made_progress = true;
                                        let local_reclassified = outbox
                                            .reclassify_all(&updated_map, local_partition)
                                            .await?;
                                        match handle_local_items(
                                            outbox,
                                            local_reclassified,
                                            &updated_map,
                                            ctx,
                                        )
                                        .await?
                                        {
                                            LocalHandled::Progressed => {}
                                            LocalHandled::Retryable(detail) => {
                                                stalls.mark_stalled(
                                                    local_partition,
                                                    ctx.clock.now(),
                                                    ctx.target.delivery_deadline,
                                                    detail,
                                                );
                                            }
                                        }
                                    } else if outbox.target_has_unacked(target) {
                                        stalls.mark_stalled(
                                            target,
                                            ctx.clock.now(),
                                            ctx.target.delivery_deadline,
                                            err_detail,
                                        );
                                    }
                                }
                                RefreshOutcome::TerminalNoLiveOwner(detail) => {
                                    return Err(DrainStop::NoLiveOwner(detail));
                                }
                                RefreshOutcome::Retryable(detail) => {
                                    stalls.mark_stalled(
                                        target,
                                        ctx.clock.now(),
                                        ctx.target.delivery_deadline,
                                        detail,
                                    );
                                }
                            }
                        } else {
                            stalls.mark_stalled(
                                target,
                                ctx.clock.now(),
                                ctx.target.delivery_deadline,
                                err_detail,
                            );
                        }
                    } else {
                        tracing::debug!(
                            %crawl_id,
                            target,
                            %error,
                            "forwarded link batch failed; requeuing for at-least-once delivery"
                        );
                        stalls.mark_stalled(
                            target,
                            ctx.clock.now(),
                            ctx.target.delivery_deadline,
                            err_detail,
                        );
                    }
                }
            }
        }

        stalls.prune_inactive(outbox);
        if !outbox.has_unacked() {
            return Ok(());
        }
        let now = ctx.clock.now();
        if let Some(detail) = stalls.earliest_expired(now) {
            return Err(DrainStop::DeadlineExceeded(detail));
        }
        if made_progress {
            stalls.fallback_deadline = None;
        }

        let has_ready_target = outbox.target_ids().into_iter().any(|target| {
            outbox.target_has_unacked(target)
                && stalls
                    .next_retry_at
                    .get(&target)
                    .is_none_or(|&at| now >= at)
        });
        if made_progress && (has_ready_target || outbox.has_spilled()) {
            continue;
        }

        let sleep_dur = if let Some(wake_at) = stalls.next_wake() {
            let dur = wake_at.saturating_duration_since(now);
            if dur.is_zero() && !made_progress {
                FORWARD_RETRY_DELAY
            } else {
                dur
            }
        } else {
            // Defense-in-depth 0-sleep livelock guard: unacked items exist but
            // no target made progress or scheduled a retry.
            let deadline = *stalls
                .fallback_deadline
                .get_or_insert_with(|| now + ctx.target.delivery_deadline);
            if now >= deadline {
                return Err(DrainStop::DeadlineExceeded(
                    "no forwarder target could make progress".to_owned(),
                ));
            }
            FORWARD_RETRY_DELAY.min(deadline.saturating_duration_since(now))
        };
        if !sleep_dur.is_zero() {
            sleep_or_cancel(sleep_dur, ctx).await?;
        }
    }
}

struct ForwarderTask {
    target: ForwarderTarget,
    state: Arc<State>,
    runtime: CrawlRuntime,
    peer: Arc<dyn GroupPeer>,
    clock: Clock,
    starter: TaskStarter,
    handle: Arc<ForwarderHandle>,
}

enum NextForwardBatch {
    Items(Vec<ForwardedItem>),
    Replaced,
    Cancelled,
    Closed,
}

async fn recv_next_forward_batch(
    task: &ForwarderTask,
    rx: &mut mpsc::Receiver<Vec<ForwardedItem>>,
    stop_rx: &mut watch::Receiver<ForwarderStop>,
) -> NextForwardBatch {
    loop {
        match stop_reason(&task.starter, stop_rx) {
            ForwarderStop::Running => {}
            ForwarderStop::Replaced => return NextForwardBatch::Replaced,
            ForwarderStop::Cancelled => return NextForwardBatch::Cancelled,
        }
        let overflow = task.handle.take_overflow_inbox();
        if !overflow.is_empty() {
            return NextForwardBatch::Items(overflow);
        }
        tokio::select! {
            () = task.starter.cancelled() => return NextForwardBatch::Cancelled,
            changed = stop_rx.changed() => {
                let stop = if changed.is_err() {
                    ForwarderStop::Cancelled
                } else {
                    *stop_rx.borrow()
                };
                match stop {
                    ForwarderStop::Running => {}
                    ForwarderStop::Replaced => return NextForwardBatch::Replaced,
                    ForwarderStop::Cancelled => return NextForwardBatch::Cancelled,
                }
            }
            () = task.handle.overflow_notify.notified() => {
                let overflow = task.handle.take_overflow_inbox();
                if !overflow.is_empty() {
                    return NextForwardBatch::Items(overflow);
                }
            }
            batch = rx.recv() => {
                let Some(mut pending_items) = batch else {
                    let overflow = task.handle.take_overflow_inbox();
                    if !overflow.is_empty() {
                        return NextForwardBatch::Items(overflow);
                    }
                    return NextForwardBatch::Closed;
                };
                while let Ok(more) = rx.try_recv() {
                    pending_items.extend(more);
                }
                pending_items.extend(task.handle.take_overflow_inbox());
                return NextForwardBatch::Items(pending_items);
            }
        }
    }
}

async fn wait_for_previous_exit(previous_exit: Option<watch::Receiver<bool>>) {
    if let Some(mut exit_rx) = previous_exit {
        // Shutdown cannot let a successor inspect SQLite before the previous
        // worker has finished its final write and released the outbox.
        let _ = exit_rx.wait_for(|&exited| exited).await;
    }
}

impl ForwarderTask {
    fn drain_ctx<'a>(
        &'a self,
        stop_rx: &'a mut watch::Receiver<ForwarderStop>,
    ) -> ForwarderDrainContext<'a> {
        ForwarderDrainContext {
            target: &self.target,
            state: &self.state,
            runtime: &self.runtime,
            peer: &self.peer,
            clock: &self.clock,
            starter: &self.starter,
            handle: &self.handle,
            stop_rx,
        }
    }
}

async fn start_forwarding(
    outbox: &mut ForwardOutbox,
    map: &PartitionMap,
    ctx: &ForwarderDrainContext<'_>,
) -> Result<Vec<(u64, ForwardedLink)>, DrainStop> {
    outbox.recover_pending().await?;
    // A replacement must not create an empty outbox that a later worker
    // could mistake for proof of delivery.
    if outbox.prior == PriorOutbox::Missing
        && outbox.store.is_some()
        && matches!(next_settlement(ctx, None).1, PreviousBalance::Pending(_))
    {
        return Err(SpillFailure {
            reason: ForwardingIncompleteReason::OutboxSpillFailed,
            detail: "the previous forward outbox is missing".to_owned(),
            dropped_count: 0,
            dropped_domains: ReportDomains::new(outbox.policy.report_domain_bytes),
        }
        .into());
    }
    match stop_reason(ctx.starter, ctx.stop_rx) {
        ForwarderStop::Running => Ok(outbox
            .refill_from_spill(map, ctx.target.local_partition)
            .await?),
        ForwarderStop::Cancelled => Err(DrainStop::Cancelled("before delivery")),
        ForwarderStop::Replaced => Err(DrainStop::Replaced),
    }
}

async fn run_forwarder_task(
    task: ForwarderTask,
    rx: mpsc::Receiver<Vec<ForwardedItem>>,
    mut stop_rx: watch::Receiver<ForwarderStop>,
    previous_exit: Option<watch::Receiver<bool>>,
) {
    // Drop order: `rx` (and later `outbox`) are declared after `_exit_guard`,
    // so on any return or unwind `outbox` and `rx` close first and `_exit_guard`
    // then marks the handle closed, resets `queued_items = 0`, and signals
    // `exit_tx = true` so any replacement forwarder wakes only after SQLite
    // handoff is complete.
    let _exit_guard = ForwarderExitGuard {
        handle: Arc::clone(&task.handle),
    };
    let mut rx = rx;
    wait_for_previous_exit(previous_exit).await;
    WorkerFailure::retry(&task.drain_ctx(&mut stop_rx)).await;
    let mut outbox = ForwardOutbox::new(
        task.target.run_folder.as_deref(),
        task.target.durability,
        task.starter.blocking_threads(),
    );
    let initial_map = Arc::clone(&task.target.map.read());
    let recovered_local =
        match start_forwarding(&mut outbox, &initial_map, &task.drain_ctx(&mut stop_rx)).await {
            Ok(local) => local,
            Err(stop) => {
                let ctx = task.drain_ctx(&mut stop_rx);
                settle_forwarder(&mut outbox, &mut rx, stop, &ctx).await;
                return;
            }
        };
    let recovered_total = outbox.total_unacked_count() + recovered_local.len();
    task.handle.count_recovered(recovered_total);
    if recovered_total > 0 {
        let mut drain_ctx = task.drain_ctx(&mut stop_rx);
        if let Err(fatal) =
            handle_local_items(&mut outbox, recovered_local, &initial_map, &drain_ctx).await
        {
            settle_forwarder(&mut outbox, &mut rx, fatal, &drain_ctx).await;
            return;
        }
        if outbox.has_unacked()
            && drain_outbound_windows(&mut outbox, &mut rx, &mut drain_ctx).await
                != DrainOutcome::Drained
        {
            return;
        }
    }
    if outbox.prior == PriorOutbox::Counted {
        confirm_recovery(&task.drain_ctx(&mut stop_rx)).await;
    }
    task.handle.state.lock().recovering = false;
    loop {
        let pending_items = match recv_next_forward_batch(&task, &mut rx, &mut stop_rx).await {
            NextForwardBatch::Items(items) => items,
            NextForwardBatch::Replaced => {
                let drain_ctx = task.drain_ctx(&mut stop_rx);
                settle_forwarder(&mut outbox, &mut rx, DrainStop::Replaced, &drain_ctx).await;
                return;
            }
            NextForwardBatch::Cancelled => {
                let ctx = task.drain_ctx(&mut stop_rx);
                settle_forwarder(
                    &mut outbox,
                    &mut rx,
                    DrainStop::Cancelled("waiting for links"),
                    &ctx,
                )
                .await;
                return;
            }
            NextForwardBatch::Closed => return,
        };
        let map = Arc::clone(&task.target.map.read());
        let mut drain_ctx = task.drain_ctx(&mut stop_rx);
        let local_items = match outbox
            .enqueue(pending_items, &map, task.target.local_partition)
            .await
        {
            Ok(local) => local,
            Err(spill_err) => {
                settle_forwarder(&mut outbox, &mut rx, spill_err.into(), &drain_ctx).await;
                return;
            }
        };
        if let Err(fatal) = handle_local_items(&mut outbox, local_items, &map, &drain_ctx).await {
            settle_forwarder(&mut outbox, &mut rx, fatal, &drain_ctx).await;
            return;
        }
        if drain_outbound_windows(&mut outbox, &mut rx, &mut drain_ctx).await
            != DrainOutcome::Drained
        {
            return;
        }
    }
}

/// Prepared per-Partition forwarder ready to swap into `State::active_forwarders`
/// before spawning so a replacement task atomically receives the prior task's
/// exit barrier.
pub(super) struct PreparedForwarder {
    router: Arc<LivePartitionRouter>,
    handle: Arc<ForwarderHandle>,
    task: ForwarderTask,
    rx: mpsc::Receiver<Vec<ForwardedItem>>,
    stop_rx: watch::Receiver<ForwarderStop>,
}

impl PreparedForwarder {
    pub(super) fn router(&self) -> &Arc<LivePartitionRouter> {
        &self.router
    }

    pub(super) fn handle(&self) -> &Arc<ForwarderHandle> {
        &self.handle
    }

    pub(super) fn spawn(self, previous_exit: Option<watch::Receiver<bool>>) {
        let starter = self.task.starter.clone();
        starter.spawn(run_forwarder_task(
            self.task,
            self.rx,
            self.stop_rx,
            previous_exit,
        ));
    }
}

/// Prepares the per-Partition bounded credit-based at-least-once link forwarder
/// task for spawning on the engine's task owner.
pub(super) fn prepare_forwarder(
    target: ForwarderTarget,
    state: Arc<State>,
    peer: Arc<dyn GroupPeer>,
    starter: TaskStarter,
    clock: Clock,
) -> PreparedForwarder {
    let (tx, rx) = mpsc::channel::<Vec<ForwardedItem>>(FORWARDER_CHANNEL_CAPACITY);
    let (handle, stop_rx) = ForwarderHandle::for_target(
        target.crawl_id.clone(),
        target.local_partition,
        target.local_run_id.clone(),
        target.durability.report_domain_bytes,
        &state,
        &peer,
        starter.clone(),
    );
    // The coordinator publishes this handle before spawning its worker.
    handle.mark_recovering();
    let router = Arc::new(LivePartitionRouter {
        local_partition: target.local_partition,
        member_name: peer.member_name().to_owned(),
        map: Arc::clone(&target.map),
        domain_keys: Arc::clone(&target.domain_keys),
        outbound: tx,
        handle: Arc::clone(&handle),
        active_fetches: Mutex::new(BTreeMap::new()),
    });
    let task = ForwarderTask {
        target,
        runtime: state.runtime.clone(),
        state,
        peer,
        clock,
        starter,
        handle: Arc::clone(&handle),
    };
    PreparedForwarder {
        router,
        handle,
        task,
        rx,
        stop_rx,
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests use #[tokio::test] and paused Clocks to deterministically drive forwarder retries, spill, and deadlines"
)]
mod tests {
    use goodfetch_engine::CallError;
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::foxhound::frontier::HttpMethod;
    use goodfetch_protocol::run::RUN_NOT_FOUND;
    use goodfetch_protocol::run::durability::DURABILITY_FULL;
    use goodfetch_test_support::TestEnv;
    use serde_json::json;

    use super::*;
    use crate::coordinator::handoff_tests::{
        ScriptedPeer, deduplicating_owner, durable_links_with_refused_delete, idle_forwarder,
        inline_store, observing_owner,
    };
    use crate::rendezvous::PartitionSlot;

    fn slot(partition: u32, member: &str, run_id: &str) -> PartitionSlot {
        PartitionSlot {
            partition,
            member: member.to_owned(),
            run_id: RunId::parse(run_id).unwrap(),
            peer_address: format!("{member}:9671"),
        }
    }

    fn forwarded_items(count: usize, domain: &str, target_partition: u32) -> Vec<ForwardedItem> {
        (1..=count)
            .map(|i| ForwardedItem {
                url: format!("https://{domain}/page-{i}"),
                label: "page".to_owned(),
                payload: None,
                method: HttpMethod::get(),
                body: None,
                key: None,
                priority: 0,
                forefront: false,
                domain_key: domain.to_owned(),
                target_partition,
                map_epoch: 1,
            })
            .collect()
    }

    fn test_handle() -> (Arc<ForwarderHandle>, watch::Receiver<ForwarderStop>) {
        idle_forwarder(
            RunId::parse("test-forwarder-crawl").expect("invariant: valid test crawl id"),
            RunId::parse("test-forwarder-crawl-p0").expect("invariant: valid test run id"),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_abandoned_before_the_driver_is_spawned_does_not_block_a_restart() {
        let (handle, _stop) = test_handle();
        let clock = Clock::paused(std::time::UNIX_EPOCH);
        let old = StartTicket {
            sender: "lead".to_owned(),
            epoch: goodfetch_protocol::group::LeadEpoch::new(1),
            token: "old".to_owned(),
        };
        let fresh = StartTicket {
            token: "fresh".to_owned(),
            ..old.clone()
        };
        handle.hold_start(old.clone(), clock);
        assert!(handle.blocks_start(Some(&fresh), clock.now()));
        tokio::time::advance(PREPARED_TTL).await;
        assert!(!handle.blocks_start(Some(&fresh), clock.now()));
        assert!(!handle.release_start(&old, clock.now()));
    }

    /// A forwarder task on a fresh coordinator state and the system clock.
    fn test_task(
        target: ForwarderTarget,
        peer: Arc<dyn GroupPeer>,
        starter: TaskStarter,
        handle: Arc<ForwarderHandle>,
    ) -> ForwarderTask {
        ForwarderTask {
            target,
            state: Arc::new(State::new(CrawlRuntime::default())),
            runtime: CrawlRuntime::default(),
            peer,
            clock: Clock::system(),
            starter,
            handle,
        }
    }

    fn test_map(epoch: u64, slots: Vec<PartitionSlot>) -> PartitionMap {
        PartitionMap::new(epoch, slots)
    }

    struct DrainFixture<'a> {
        crawl_id: &'a str,
        local_run_id: &'a str,
        map: &'a PartitionMap,
        run_folder: &'a Path,
        durability: ForwardDurabilityPolicy,
    }

    async fn run_drain_fixture(
        fixture: DrainFixture<'_>,
        peer: Arc<dyn GroupPeer>,
        handle: Arc<ForwarderHandle>,
        mut stop_rx: watch::Receiver<ForwarderStop>,
        enqueue_items: Option<Vec<ForwardedItem>>,
    ) -> (DrainOutcome, ForwardOutbox) {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let map_handle = Arc::new(RwLock::new(Arc::new(fixture.map.clone())));
        let target = ForwarderTarget {
            crawl_id: RunId::parse(fixture.crawl_id).unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse(fixture.local_run_id).unwrap(),
            map: map_handle,
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(fixture.run_folder.to_path_buf()),
            durability: fixture.durability,
            delivery_deadline: Duration::from_secs(2),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            fixture.durability,
            owner.blocking_threads(),
        );
        outbox.recover_pending().await.unwrap();
        assert_eq!(outbox.refill_from_spill(fixture.map, 0).await.unwrap(), []);
        if let Some(items) = enqueue_items {
            assert!(handle.try_begin_enqueue(&items));
            let local = outbox.enqueue(items, fixture.map, 0).await.unwrap();
            assert_eq!(local.len(), 0);
        } else {
            handle.count_recovered(outbox.total_unacked_count());
            handle.state.lock().recovering = false;
        }
        let (_tx, mut rx) = mpsc::channel(8);
        let outcome = run_custom_drain(
            &target,
            (&mut outbox, &mut rx, &mut stop_rx),
            &peer,
            &Clock::system(),
            &owner,
            &handle,
        )
        .await;
        owner.stop().await;
        (outcome, outbox)
    }

    /// At 64 outstanding sends (`INITIAL_CREDITS = 64`), losing the first reply
    /// must requeue and deduplicate on retry so the 65th item progresses cleanly.
    #[tokio::test]
    async fn sixty_four_outstanding_lost_reply_requeues_and_sixty_fifth_progresses() {
        let env = TestEnv::new();
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-lost-reply-p0"),
                slot(1, "part-1", "fwd-lost-reply-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);

        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let dropped_once = Arc::new(Mutex::new(false));
        let dropped_once_peer = Arc::clone(&dropped_once);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |method, payload| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                {
                    let mut set = delivered_peer.lock();
                    for link in &req.links {
                        set.insert(link.url.clone());
                    }
                }
                let first = {
                    let mut flag = dropped_once_peer.lock();
                    let was = *flag;
                    *flag = true;
                    !was
                };
                if first {
                    assert_eq!(
                        req.links.len(),
                        64,
                        "first batch must saturate all 64 credits"
                    );
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "simulated lost reply after remote admit",
                    ));
                }
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 1,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let (handle, cancel_rx) = test_handle();
        let (outcome, _outbox) = run_drain_fixture(
            DrainFixture {
                crawl_id: "fwd-lost-reply",
                local_run_id: "fwd-lost-reply-p0",
                map: &map,
                run_folder: env.folder(),
                durability: ForwardDurabilityPolicy::default(),
            },
            peer,
            Arc::clone(&handle),
            cancel_rx,
            Some(forwarded_items(65, "beta.test", 1)),
        )
        .await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(
            delivered.lock().len(),
            65,
            "all 65 URLs including 65th must land"
        );
        assert_eq!(handle.pending_count(), 0);
        assert!(handle.status().incomplete.is_none());
    }

    /// After 3 consecutive `run_not_found` replies on 64 outstanding sends, the
    /// forwarder must NOT call `acknowledge(0)` or drop items: it refreshes
    /// ownership via `partition.resolve_owner`, re-routes all 65 items to the
    /// live owner, and the 65th item progresses.
    #[tokio::test]
    async fn three_missing_run_replies_refresh_ownership_and_deliver_all_sixty_five() {
        let env = TestEnv::new();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-ended-owner-p0"),
                slot(1, "part-1", "fwd-ended-owner-p1"),
                slot(2, "part-2", "fwd-ended-owner-p2"),
            ],
        );
        map_e1.domain_overrides.insert("beta.test".to_owned(), 1);
        let mut map_e2 = map_e1.clone();
        map_e2.map_epoch = 2;
        map_e2.domain_overrides.insert("beta.test".to_owned(), 2);
        let map_e2_for_peer = map_e2.clone();

        let not_found_calls = Arc::new(Mutex::new(0_u32));
        let not_found_calls_peer = Arc::clone(&not_found_calls);
        let delivered_to_p2 = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_to_p2_peer = Arc::clone(&delivered_to_p2);

        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |method, payload| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                if req.target_partition == 1 {
                    *not_found_calls_peer.lock() += 1;
                    return Err(CallError::new(
                        &RUN_NOT_FOUND,
                        "partition 1 ended",
                        &json!({}),
                    ));
                }
                assert_eq!(req.target_partition, 2);
                {
                    let mut set = delivered_to_p2_peer.lock();
                    for link in &req.links {
                        set.insert(link.url.clone());
                    }
                }
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 2,
                })
                .unwrap())
            },
            move |method, payload| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    let req: ResolveForwardOwnerRequest =
                        serde_json::from_value(payload.clone()).unwrap();
                    assert_eq!(req.ended_partition, 1);
                    assert_eq!(req.domain_key, "beta.test");
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: Some(map_e2_for_peer.clone()),
                        owner: map_e2_for_peer.slot(2).cloned(),
                        reason: None,
                    })
                    .unwrap());
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let (handle, cancel_rx) = test_handle();
        let (outcome, _outbox) = run_drain_fixture(
            DrainFixture {
                crawl_id: "fwd-ended-owner",
                local_run_id: "fwd-ended-owner-p0",
                map: &map_e1,
                run_folder: env.folder(),
                durability: ForwardDurabilityPolicy::default(),
            },
            peer,
            Arc::clone(&handle),
            cancel_rx,
            Some(forwarded_items(65, "beta.test", 1)),
        )
        .await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(*not_found_calls.lock(), 3);
        assert_eq!(
            delivered_to_p2.lock().len(),
            65,
            "all 65 items (including 65th) must progress to live Partition 2"
        );
        assert_eq!(handle.pending_count(), 0);
        assert!(handle.status().incomplete.is_none());
    }

    /// When no live Partition remains after 3 `run_not_found` replies on 64
    /// outstanding sends + 65th pending, all 65 receive an explicit structured
    /// terminal incomplete error (`partition_forward_incomplete`).
    #[tokio::test]
    async fn ended_owner_with_no_live_fallback_surfaces_structured_incomplete_for_all_sixty_five() {
        let env = TestEnv::new();
        let crawl_id = RunId::parse("fwd-no-live").unwrap();
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-no-live-p0"),
                slot(1, "part-1", "fwd-no-live-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let map_for_peer = map.clone();

        let reported = Arc::new(Mutex::new(Option::<ReportIncompleteForwardRequest>::None));
        let reported_peer = Arc::clone(&reported);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |_, _| {
                Err(CallError::new(
                    &RUN_NOT_FOUND,
                    "partition 1 ended",
                    &json!({}),
                ))
            },
            move |method, payload| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: Some(map_for_peer.clone()),
                        owner: None,
                        reason: Some(ResolveForwardOwnerReason::NoLiveOwner),
                    })
                    .unwrap());
                }
                if method == PEER_REPORT_INCOMPLETE_FORWARD {
                    let req: ReportIncompleteForwardRequest =
                        serde_json::from_value(payload.clone()).unwrap();
                    *reported_peer.lock() = Some(req);
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let (handle, cancel_rx) = test_handle();
        let (outcome, _outbox) = run_drain_fixture(
            DrainFixture {
                crawl_id: "fwd-no-live",
                local_run_id: "fwd-no-live-p0",
                map: &map,
                run_folder: env.folder(),
                durability: ForwardDurabilityPolicy::default(),
            },
            peer,
            Arc::clone(&handle),
            cancel_rx,
            Some(forwarded_items(65, "beta.test", 1)),
        )
        .await;
        assert_eq!(outcome, DrainOutcome::TerminalIncomplete);
        let err = handle
            .status()
            .incomplete
            .expect("terminal structured error");
        assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(err.reason, ForwardingIncompleteReason::NoLiveOwner);
        assert_eq!(err.undelivered_count, 65);
        assert_eq!(err.domains, vec!["beta.test".to_owned()]);
        let lead_rep = reported.lock().clone().expect("reported to Lead");
        assert_eq!(lead_rep.crawl_id, crawl_id);
        assert_eq!(lead_rep.record.undelivered_count, 65);
    }

    /// At 64 outstanding sends + 65th pending, cancellation must exit promptly,
    /// preserve all 65 links in the durable outbox, and surface a structured
    /// terminal outcome.
    #[tokio::test]
    async fn cancel_at_sixty_four_outstanding_preserves_outbox_and_reports_terminal_outcome() {
        let env = TestEnv::new();
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-cancel-p0"),
                slot(1, "part-1", "fwd-cancel-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);

        let (handle, cancel_rx) = test_handle();
        let handle_for_peer = Arc::clone(&handle);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |_, _| {
                handle_for_peer.cancel();
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "transient error during cancel",
                ))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let (outcome, outbox) = run_drain_fixture(
            DrainFixture {
                crawl_id: "fwd-cancel",
                local_run_id: "fwd-cancel-p0",
                map: &map,
                run_folder: env.folder(),
                durability: ForwardDurabilityPolicy::default(),
            },
            peer,
            Arc::clone(&handle),
            cancel_rx,
            Some(forwarded_items(65, "beta.test", 1)),
        )
        .await;
        assert_eq!(outcome, DrainOutcome::Cancelled);
        let err = handle.status().incomplete.expect("terminal cancel error");
        assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(err.reason, ForwardingIncompleteReason::Cancelled);
        assert_eq!(err.undelivered_count, 65);
        drop(outbox);

        // Verify recovery from durable outbox recovers all 65 links intact.
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut recovered = ForwardOutbox::new(
            Some(env.folder()),
            ForwardDurabilityPolicy::default(),
            owner.blocking_threads(),
        );
        recovered.recover_pending().await.unwrap();
        assert_eq!(recovered.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(recovered.total_unacked_count(), 65);
        owner.stop().await;
    }

    /// Memory vs spill recovery: at `memory_budget_bytes == 0` (spill mode) and
    /// small memory budget, excess links spill to SQLite, stay within budget,
    /// survive restart, re-route on handoff (map epoch bump), and deliver all 65
    /// items including the 65th.
    #[tokio::test]
    async fn memory_and_spill_recovery_with_handoff_delivers_all_sixty_five() {
        let env = TestEnv::new();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-spill-p0"),
                slot(1, "part-1", "fwd-spill-p1"),
                slot(2, "part-2", "fwd-spill-p2"),
            ],
        );
        map_e1.domain_overrides.insert("beta.test".to_owned(), 1);
        let mut map_e2 = map_e1.clone();
        map_e2.map_epoch = 2;
        map_e2.domain_overrides.insert("beta.test".to_owned(), 2);

        // 1. Enqueue 65 items under `memory_budget_bytes = 0` (pure spill mode).
        let spill_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let spill_policy = ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0);
        {
            let mut outbox = ForwardOutbox::new(
                Some(env.folder()),
                spill_policy,
                spill_owner.blocking_threads(),
            );
            let _ = outbox
                .enqueue(forwarded_items(65, "beta.test", 1), &map_e1, 0)
                .await
                .unwrap();
            assert_eq!(
                outbox.in_memory_bytes, 0,
                "zero budget must spill all items to SQLite"
            );
            assert_eq!(outbox.spilled_count, 65);
            assert_eq!(outbox.total_unacked_count(), 65);
        }

        // 2. Restart/recover after a handoff bumped `map_epoch` 1 -> 2 (beta.test -> Partition 2).
        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |_, payload| {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                assert_eq!(
                    req.target_partition, 2,
                    "spilled items must route to new handoff owner"
                );
                {
                    let mut set = delivered_peer.lock();
                    for link in &req.links {
                        set.insert(link.url.clone());
                    }
                }
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 2,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let (handle, cancel_rx) = test_handle();
        let (outcome, outbox) = run_drain_fixture(
            DrainFixture {
                crawl_id: "fwd-spill",
                local_run_id: "fwd-spill-p0",
                map: &map_e2,
                run_folder: env.folder(),
                durability: spill_policy,
            },
            peer,
            Arc::clone(&handle),
            cancel_rx,
            None,
        )
        .await;
        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(
            delivered.lock().len(),
            65,
            "all 65 spilled items must deliver after restart + handoff"
        );
        assert_eq!(outbox.total_unacked_count(), 0);
        assert_eq!(handle.pending_count(), 0);

        // 3. Re-opening after drain must see zero leftover rows in SQLite.
        let mut reopened = ForwardOutbox::new(
            Some(env.folder()),
            spill_policy,
            spill_owner.blocking_threads(),
        );
        reopened.recover_pending().await.unwrap();
        assert_eq!(reopened.refill_from_spill(&map_e2, 0).await.unwrap(), []);
        assert_eq!(reopened.total_unacked_count(), 0);
        spill_owner.stop().await;
    }

    #[tokio::test]
    async fn partial_spill_budget_memory_recovery_and_durability_off_policy() {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = test_map(
            2,
            vec![
                slot(0, "part-0", "fwd-budget-p0"),
                slot(2, "part-2", "fwd-budget-p2"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 2);

        // 1. Partial-spill budget bounds in-memory bytes and spills excess to SQLite.
        let env_partial = TestEnv::new();
        let partial_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_BATCH, 2048);
        {
            let mut outbox_p = ForwardOutbox::new(
                Some(env_partial.folder()),
                partial_policy,
                owner.blocking_threads(),
            );
            let _ = outbox_p
                .enqueue(forwarded_items(65, "beta.test", 2), &map, 0)
                .await
                .unwrap();
            assert!(outbox_p.in_memory_bytes <= 2048);
            assert!(outbox_p.spilled_count > 0);
            assert_eq!(outbox_p.total_unacked_count(), 65);
        }
        // 2. Restart recovery under memory budget reloads all 65 into memory.
        let mem_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_BATCH, MEMORY_BUDGET);
        let mut recovered_mem = ForwardOutbox::new(
            Some(env_partial.folder()),
            mem_policy,
            owner.blocking_threads(),
        );
        recovered_mem.recover_pending().await.unwrap();
        assert_eq!(recovered_mem.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(recovered_mem.total_unacked_count(), 65);
        assert_eq!(recovered_mem.spilled_count, 0);

        // 3. `durability: off` within memory budget does not write SQLite.
        let env_off = TestEnv::new();
        let off_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_OFF, MEMORY_BUDGET);
        let mut outbox_off =
            ForwardOutbox::new(Some(env_off.folder()), off_policy, owner.blocking_threads());
        let _ = outbox_off
            .enqueue(forwarded_items(10, "beta.test", 2), &map, 0)
            .await
            .unwrap();
        assert_eq!(outbox_off.spilled_count, 0);
        assert!(!env_off.folder().join(FORWARD_OUTBOX_FILE).exists());
        owner.stop().await;
    }

    fn locked_outbox(env: &TestEnv) -> Connection {
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let other = Connection::open(&path).unwrap();
        other.execute_batch(FORWARD_OUTBOX_SCHEMA).unwrap();
        let initial_mode: String = other
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(initial_mode.to_ascii_lowercase(), "delete");
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        // Confirm that the pending writer blocks a WAL switch before
        // handing its still-open transaction to the release thread.
        let probe = Connection::open(&path).unwrap();
        probe.busy_timeout(Duration::ZERO).unwrap();
        let busy = goodfetch_engine::sqlite_wal::enter(&probe, Duration::ZERO).unwrap_err();
        assert_eq!(
            busy.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy)
        );
        other
    }

    #[tokio::test]
    async fn forward_outbox_switches_to_wal_beside_concurrent_write_lock() {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let env = TestEnv::new();
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let other = locked_outbox(&env);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            other.execute_batch("COMMIT").unwrap();
        });

        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-wal-p0"),
                slot(1, "part-1", "fwd-wal-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let policy = ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0);
        let mut outbox = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        let _ = outbox
            .enqueue(forwarded_items(2, "beta.test", 1), &map, 0)
            .await
            .unwrap();
        release.join().unwrap();
        drop(outbox);

        let verify = Connection::open(&path).unwrap();
        let mode: String = verify
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        let mut recovered =
            ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        recovered.recover_pending().await.unwrap();
        assert_eq!(recovered.refill_from_spill(&map, 0).await.unwrap(), []);
        assert_eq!(recovered.total_unacked_count(), 2);
        owner.stop().await;
    }

    /// Covers: error:partition_forward_incomplete
    #[expect(
        clippy::doc_markdown,
        reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
    )]
    #[tokio::test]
    async fn overflow_inbox_cap_fails_closed_with_partition_forward_incomplete() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());

        // Fill the channel and then the overflow inbox to its exact cap.
        for _ in 0..128 {
            router.forward(forwarded_items(1, "alpha.test", 1));
        }
        router.forward(forwarded_items(4096, "beta.test", 1));
        assert!(handle.status().incomplete.is_none());
        assert_eq!(handle.pending_count(), 4224);
        router.forward(forwarded_items(1, "beta.test", 1));
        let reason = ForwardingIncompleteReason::OverflowInboxFull;
        let immediate = handle.status().incomplete.unwrap();
        assert_eq!(immediate.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(immediate.reason, reason);
        assert_eq!(immediate.undelivered_count, 4225);
        assert!(immediate.domains.contains(&"beta.test".to_owned()));
        assert_eq!(handle.pending_count(), 4225);

        fixture.prepared.spawn(None);
        owner.wait().await;
        fixture.store_owner.stop().await;
        assert_eq!(handle.pending_count(), 0);
        let failure = handle.status().incomplete.unwrap();
        assert_eq!(failure.reason, reason);
        assert_eq!(failure.undelivered_count, 4225);
        assert_eq!(failure.domains, ["alpha.test", "beta.test"]);
        let reports = fixture.reports.lock();
        assert_eq!(reports.len(), 1);
        let report: ReportIncompleteForwardRequest =
            serde_json::from_value(reports[0].clone()).unwrap();
        assert_eq!(report.record, failure);
    }

    #[rstest::rstest]
    #[case::runtime_sender(true)]
    #[case::blocking_sender(false)]
    fn closed_forwarder_rejects_batches_without_adding_pending_work(#[case] on_runtime: bool) {
        let runtime = goodfetch_test_support::runtime();
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = runtime.block_on(stopping_forwarder(&env, &owner));
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());
        // Dropping a preparation closes the channel before a worker can mark
        // the handle finished. Both sender paths must catch that first refusal.
        drop(fixture.prepared);

        {
            let _context = on_runtime.then(|| runtime.enter());
            router.forward(forwarded_items(3, "beta.test", 1));
        }
        let reason = ForwardingIncompleteReason::ForwarderClosed;
        assert_eq!(handle.pending_count(), 0);
        assert_incomplete(
            &handle.status().incomplete.unwrap(),
            reason,
            3,
            &["beta.test"],
        );
        router.forward(forwarded_items(2, "later.test", 1));
        runtime.block_on(async {
            owner.wait().await;
            assert_eq!(handle.pending_count(), 0);
            let domains = ["beta.test", "later.test"];
            assert_incomplete(&handle.status().incomplete.unwrap(), reason, 5, &domains);
            assert_single_report(&fixture.reports, reason, 5, &domains);
            fixture.store_owner.stop().await;
        });
    }

    struct StoppingForwarder {
        prepared: PreparedForwarder,
        state: Arc<State>,
        peer: Arc<dyn GroupPeer>,
        reports: Arc<Mutex<Vec<Value>>>,
        replacing: Arc<Notify>,
        store_owner: Arc<TaskOwner>,
        store: goodfetch_engine::user_store::UserStore,
        original: crate::store::PartitionedCrawlRecord,
    }

    fn stopping_target(env: &TestEnv) -> ForwarderTarget {
        let mut map = test_map(
            1,
            vec![slot(0, "part-0", "stop-p0"), slot(1, "part-1", "stop-p1")],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        ForwarderTarget {
            crawl_id: RunId::parse("stop").unwrap(),
            local_partition: 0,
            local_run_id: map.slots[0].run_id.clone(),
            map: Arc::new(RwLock::new(Arc::new(map))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: ForwardDurabilityPolicy::from_durability_and_budget(
                DURABILITY_OFF,
                MEMORY_BUDGET,
            ),
            delivery_deadline: DEFAULT_FORWARD_DELIVERY_DEADLINE,
        }
    }

    async fn register_stopping_crawl(
        target: &ForwarderTarget,
        store: &goodfetch_engine::user_store::UserStore,
        state: &Arc<State>,
    ) -> crate::store::PartitionedCrawlRecord {
        use crate::store::{PartitionedCrawlRecord, save_record};

        let original = PartitionedCrawlRecord {
            crawl_id: target.crawl_id.clone(),
            map: (**target.map.read()).clone(),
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
        };
        save_record(store, original.clone()).await.unwrap();
        state.bind_store(store.clone());
        state.hydrate().await.unwrap();
        original
    }

    async fn stopping_forwarder(env: &TestEnv, owner: &TaskStarter) -> StoppingForwarder {
        stopping_forwarder_with_target(env, owner, stopping_target(env)).await
    }

    async fn stopping_forwarder_with_target(
        env: &TestEnv,
        owner: &TaskStarter,
        target: ForwarderTarget,
    ) -> StoppingForwarder {
        let (store_owner, store) = inline_store(env);
        let state = Arc::new(State::new(CrawlRuntime::default()));
        let original = register_stopping_crawl(&target, &store, &state).await;
        let reports = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&reports);
        let replacing = Arc::new(Notify::new());
        let signal = Arc::clone(&replacing);
        let source = Arc::new(Mutex::new(None::<Arc<ForwarderHandle>>));
        let first = Arc::clone(&source);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |method, _| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                let handle = first.lock().take().unwrap();
                let _exit = handle.cancel_for_replacement();
                signal.notify_one();
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "target offline",
                ))
            },
            move |method, payload| {
                assert_eq!(method, PEER_REPORT_INCOMPLETE_FORWARD);
                received.lock().push(payload.clone());
                Ok(json!({ "ok": true }))
            },
            |_, _| unreachable!("stopping the forwarder uses only peer extensions"),
        ));
        let prepared = prepare_forwarder(
            target,
            Arc::clone(&state),
            Arc::clone(&peer),
            owner.clone(),
            Clock::system(),
        );
        *source.lock() = Some(Arc::clone(prepared.handle()));
        StoppingForwarder {
            prepared,
            state,
            peer,
            reports,
            replacing,
            store_owner,
            store,
            original,
        }
    }

    fn assert_incomplete(
        actual: &ForwardingIncompleteRecord,
        reason: ForwardingIncompleteReason,
        count: u64,
        domains: &[&str],
    ) {
        assert_eq!(actual.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(actual.reason, reason);
        assert_eq!(actual.source_partition, 0);
        assert_eq!(actual.source_run_id.as_str(), "stop-p0");
        assert_eq!(actual.undelivered_count, count);
        assert_eq!(actual.domains, domains);
    }

    /// Every record the Lead received, in order.
    fn reported(reports: &Mutex<Vec<Value>>) -> Vec<ForwardingIncompleteRecord> {
        let reports = reports.lock();
        reports
            .iter()
            .map(|report| {
                let report: ReportIncompleteForwardRequest =
                    serde_json::from_value(report.clone()).unwrap();
                assert_eq!(report.crawl_id.as_str(), "stop");
                report.record
            })
            .collect()
    }

    fn assert_single_report(
        reports: &Mutex<Vec<Value>>,
        reason: ForwardingIncompleteReason,
        count: u64,
        domains: &[&str],
    ) {
        let [report] = reported(reports).try_into().unwrap();
        assert_incomplete(&report, reason, count, domains);
    }

    fn assert_warned(log: &[u8], text: &str) {
        let log = String::from_utf8_lossy(log);
        assert!(
            log.lines()
                .any(|line| line.contains(" WARN ") && line.contains(text)),
            "no warning holds `{text}`:\n{log}"
        );
    }

    #[rstest::rstest]
    #[case::committed_locally(false, 1)]
    #[case::refused_locally(true, 0)]
    fn incomplete_forward_after_exit_reports_once_from_outside_tokio(
        #[case] refuse: bool,
        #[case] stored_reports: usize,
    ) {
        use crate::store::load_record;

        let env = TestEnv::new();
        let runtime = goodfetch_test_support::runtime();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = runtime.block_on(stopping_forwarder(&env, &owner));
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());
        runtime.block_on(async {
            if refuse {
                fixture
                    .store
                    .write(|db| {
                        db.execute_batch(
                            "CREATE TRIGGER refuse_late BEFORE INSERT ON partitioned_crawls
                         BEGIN SELECT RAISE(ABORT, 'late report refused'); END;",
                        )
                    })
                    .await
                    .unwrap();
            }
            handle.cancel();
            let mut exited = handle.cancel_for_replacement();
            fixture.prepared.spawn(None);
            exited.wait_for(|&done| done).await.unwrap();
        });
        assert!(handle.status().incomplete.is_none());

        // The original runtime is alive but this synchronous producer has not entered it.
        router.forward(forwarded_items(2, "beta.test", 1));
        router.forward(forwarded_items(4, "gamma.test", 1));
        let reason = ForwardingIncompleteReason::ForwarderClosed;
        let domains = ["beta.test", "gamma.test"];
        assert_incomplete(&handle.status().incomplete.unwrap(), reason, 6, &domains);
        assert_eq!(handle.pending_count(), 0);
        runtime.block_on(async {
            owner.wait().await;
            let crawl = &fixture.original.crawl_id;
            let persisted = load_record(&fixture.store, crawl).await.unwrap().unwrap();
            let cached = fixture.state.get_known(crawl).unwrap();
            for mut actual in [persisted, cached] {
                let failures = std::mem::take(&mut actual.incomplete_forwards);
                assert_eq!(actual, fixture.original);
                assert_eq!(failures.len(), stored_reports);
                for failure in failures {
                    assert_incomplete(&failure, reason, 6, &domains);
                }
            }
            assert_single_report(&fixture.reports, reason, 6, &domains);
            fixture.store_owner.stop().await;
        });
        drop(fixture.peer);
    }

    #[tokio::test]
    async fn replacement_observes_an_exit_that_had_no_watchers() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());
        handle.cancel();
        fixture.prepared.spawn(None);
        owner.wait().await;
        let exited = handle.cancel_for_replacement();
        assert!(
            *exited.borrow(),
            "a late replacement must see the completed exit"
        );
        drop(router);
        fixture.store_owner.stop().await;
    }

    async fn assert_recovered_links(env: &TestEnv, owner: &TaskStarter, count: usize) {
        let target = stopping_target(env);
        let map = Arc::clone(&target.map.read());
        let mut recovered = ForwardOutbox::new(
            target.run_folder.as_deref(),
            target.durability,
            owner.blocking_threads(),
        );
        recovered.recover_pending().await.unwrap();
        let local = recovered.refill_from_spill(&map, 0).await.unwrap();
        assert_eq!(local.len(), 0);
        assert_eq!(recovered.total_unacked_count(), count);
        let domains = recovered
            .collect_unacked_domains(ReportDomains::new(DEFAULT_REPORT_DOMAIN_BYTES))
            .await;
        assert_eq!(domains.keys, BTreeSet::from(["beta.test".to_owned()]));
    }

    #[test]
    fn replacement_reports_late_sends_during_the_final_write_once() {
        use tokio::sync::oneshot;

        let runtime = goodfetch_test_support::runtime_with_one_blocking_thread();
        runtime.block_on(async {
            let env = TestEnv::new();
            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let fixture = stopping_forwarder(&env, &owner).await;
            let handle = Arc::clone(fixture.prepared.handle());
            let router = Arc::clone(fixture.prepared.router());
            fixture.prepared.spawn(None);
            // The empty batch releases its permit only when the worker
            // reaches its mailbox after opening the empty outbox.
            router.outbound.send(Vec::new()).await.unwrap();
            let permits = router.outbound.reserve_many(FORWARDER_CHANNEL_CAPACITY);
            drop(
                tokio::time::timeout(Duration::from_secs(3), permits)
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(handle.pending_count(), 0);

            // The late producer owns the only blocking thread until it sends.
            // Replacement has to queue its final SQLite write behind that producer.
            let (ready, waiting) = oneshot::channel();
            let (send, admission_closed) = oneshot::channel();
            let blocking = owner.blocking_threads();
            let stale = Arc::clone(&router);
            owner.spawn(async move {
                blocking
                    .run(move || {
                        ready.send(()).unwrap();
                        admission_closed.blocking_recv().unwrap();
                        stale.forward(forwarded_items(2, "late.test", 1));
                        stale.forward(forwarded_items(3, "later.test", 1));
                    })
                    .await;
            });
            waiting.await.unwrap();
            // The peer requests replacement in the worker's own poll. On this
            // single-threaded runtime the test resumes only once the worker
            // yields to its blocked final write.
            router.forward(forwarded_items(1, "beta.test", 1));
            fixture.replacing.notified().await;
            let mut exited = handle.cancel_for_replacement();
            assert!(!handle.is_finished());
            let during_write = (handle.pending_count(), handle.status().incomplete);
            send.send(()).unwrap();
            exited.wait_for(|&done| done).await.unwrap();
            owner.wait().await;
            assert_eq!(during_write, (1, None));
            assert_recovered_links(&env, &fixture.store_owner, 1).await;
            let reason = ForwardingIncompleteReason::ForwarderClosed;
            let refused = handle.status().incomplete.unwrap();
            assert_incomplete(&refused, reason, 5, &["late.test", "later.test"]);
            // The producer runs on its own thread, so the first report may
            // leave before its second batch. The last one has the total.
            assert_eq!(reported(&fixture.reports).last(), Some(&refused));
            fixture.store_owner.stop().await;
        });
    }

    #[tokio::test]
    async fn replacement_before_open_recovers_the_admitted_batch() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let handle = Arc::clone(fixture.prepared.handle());
        // The coordinator can publish the handle before spawning the worker.
        assert_eq!(handle.pending_count(), 1);
        fixture
            .prepared
            .router()
            .forward(forwarded_items(2, "beta.test", 1));
        assert_eq!(handle.pending_count(), 2);
        let mut exited = handle.cancel_for_replacement();
        fixture.prepared.spawn(None);
        exited.wait_for(|&done| done).await.unwrap();
        owner.wait().await;
        assert_recovered_links(&env, &fixture.store_owner, 2).await;
        assert!(handle.status().incomplete.is_none());
        assert_eq!(fixture.reports.lock().len(), 0);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn cancellation_refuses_an_unreadable_predecessor_outbox() {
        let details = assert_outbox_refusal(|path| {
            Connection::open(path)
                .unwrap()
                .execute_batch("CREATE TABLE pending_forwards (link_json TEXT)")
                .unwrap();
            Some("ALTER TABLE pending_forwards ADD COLUMN seq INTEGER")
        })
        .await;
        assert_eq!(details["undelivered_count"], 0);
        assert!(details.get("undelivered_count_unknown").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_fails_closed_when_the_outbox_cannot_be_inspected() {
        let details = assert_outbox_refusal(|path| {
            std::os::unix::fs::symlink(path, path).unwrap();
            None
        })
        .await;
        assert_eq!(details["undelivered_count"], 0);
        assert_eq!(details["undelivered_count_unknown"], true);
    }

    async fn assert_outbox_refusal(arrange: fn(&Path) -> Option<&'static str>) -> Value {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let repair = owner.blocking_threads().run(move || arrange(&path)).await;
        let handle = Arc::clone(fixture.prepared.handle());

        handle.cancel();
        fixture.prepared.spawn(None);
        owner.wait().await;

        let failure = handle.status().incomplete.unwrap();
        assert_eq!(failure.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(
            failure.reason,
            ForwardingIncompleteReason::OutboxSpillFailed
        );
        assert_eq!(failure.undelivered_count, 0);
        assert!(failure.domains_truncated);
        assert_eq!(fixture.reports.lock().len(), 1);
        let record = fixture.state.get_known(&fixture.original.crawl_id).unwrap();
        if let Some(sql) = repair {
            // Once the sequence column is readable a successful inspection
            // of the empty table is enough to settle this failure.
            edit_outbox(&env, &owner, sql).await;
            let peer = deduplicating_owner("part-0", Arc::default(), Arc::clone(&fixture.reports));
            run_successor(
                &env,
                &owner,
                &fixture.state,
                &peer,
                handle.cancel_for_replacement(),
            )
            .await;
            let after = crate::store::load_record(&fixture.store, &record.crawl_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after.incomplete_forwards, []);
        }
        fixture.store_owner.stop().await;
        let reply = crate::coordinator::handoff_tests::report_from_store(
            &env,
            &record,
            || Ok(json!({"pending":0})),
            None,
        )
        .await;
        assert_eq!(reply["result"]["completeness"], "incomplete", "{reply}");
        reply["result"]["error"]["details"].clone()
    }

    #[tokio::test]
    async fn a_missing_link_column_prevents_an_empty_outbox_from_certifying_recovery() {
        let details = assert_outbox_refusal(|path| {
            Connection::open(path)
                .unwrap()
                .execute_batch("CREATE TABLE pending_forwards (seq INTEGER PRIMARY KEY)")
                .unwrap();
            Some("ALTER TABLE pending_forwards ADD COLUMN link_json TEXT")
        })
        .await;
        assert_eq!(details["undelivered_count"], 0);
        assert!(details.get("undelivered_count_unknown").is_none());
    }

    #[tokio::test]
    async fn a_missing_outbox_table_stays_missing_until_the_original_is_restored() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let state = &fixture.state;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let peer = deduplicating_owner(
            "part-0",
            Arc::clone(&exchanges),
            Arc::clone(&fixture.reports),
        );
        fixture
            .prepared
            .router()
            .forward(forwarded_items(3, "beta.test", 1));
        let exit = fixture.prepared.handle().cancel_for_replacement();
        fixture.prepared.spawn(None);
        owner.wait().await;
        assert_recovered_links(&env, &owner, 3).await;
        edit_outbox(
            &env,
            &owner,
            "ALTER TABLE pending_forwards RENAME TO displaced",
        )
        .await;

        let stopped = run_successor(&env, &owner, state, &peer, exit).await;
        let status = terminal_status(state, Arc::clone(&stopped)).await;
        assert_eq!(
            status["incomplete"]["reason"], "outbox_spill_failed",
            "{status}"
        );
        assert_eq!(status["settlement"]["count_unknown"], true);
        assert!(exchanges.lock().is_empty());
        edit_outbox(
            &env,
            &owner,
            "ALTER TABLE displaced RENAME TO pending_forwards",
        )
        .await;
        let drained =
            run_successor(&env, &owner, state, &peer, stopped.cancel_for_replacement()).await;
        assert_eq!(*exchanges.lock(), [(3, 3)]);
        assert_eq!(
            terminal_status(state, drained).await["settlement"]["recovered"],
            true
        );
        assert_eq!(recoverable_links(&env, &owner).await, 0);
        fixture.store_owner.stop().await;
    }

    #[rstest::rstest]
    #[case::one_pending(false, 1, 4, 5)]
    #[case::unknown(true, 0, 3, 4)]
    #[tokio::test]
    async fn a_missing_predecessor_outbox_keeps_its_balance_until_restored(
        #[case] uncounted: bool,
        #[case] original: u64,
        #[case] cancelled: u64,
        #[case] replaced: u64,
    ) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let state = &fixture.state;
        let prior = prepare_successor(&env, &owner, state, &fixture.peer);
        prior.router().forward(forwarded_items(1, "beta.test", 1));
        let exit = prior.handle().cancel_for_replacement();
        prior.spawn(None);
        if uncounted {
            owner.wait().await;
            edit_outbox(
                &env,
                &owner,
                "ALTER TABLE pending_forwards RENAME TO displaced",
            )
            .await;
        }
        let old = Arc::clone(fixture.prepared.handle());
        old.cancel();
        fixture.prepared.spawn(Some(exit));
        owner.wait().await;
        assert_eq!(old.status().incomplete.unwrap().undelivered_count, original);
        if uncounted {
            edit_outbox(
                &env,
                &owner,
                "ALTER TABLE displaced RENAME TO pending_forwards",
            )
            .await;
        }
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        let displaced = env.folder().join("displaced.sqlite");
        let (path, displaced) = owner
            .blocking_threads()
            .run(move || {
                std::fs::rename(&path, &displaced).unwrap();
                (path, displaced)
            })
            .await;

        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let peer = deduplicating_owner(
            "part-0",
            Arc::clone(&exchanges),
            Arc::clone(&fixture.reports),
        );
        let worker = prepare_successor(&env, &owner, state, &peer);
        worker.router().forward(forwarded_items(3, "gamma.test", 1));
        let stopped = Arc::clone(worker.handle());
        stopped.cancel();
        worker.spawn(Some(old.cancel_for_replacement()));
        owner.wait().await;
        let status = terminal_status(state, Arc::clone(&stopped)).await;
        assert_eq!(
            status["incomplete"]["undelivered_count"], cancelled,
            "{status}"
        );
        assert_eq!(status["incomplete"]["reason"], "outbox_spill_failed");
        assert_eq!(status["incomplete"]["domains_truncated"], true);
        assert_eq!(status["settlement"]["count_unknown"], true);
        assert_eq!(status["settlement"]["lost"]["outbox_spill_failed"], 3);

        let retry = prepare_successor(&env, &owner, state, &peer);
        retry.router().forward(forwarded_items(1, "delta.test", 1));
        let exit = retry.handle().cancel_for_replacement();
        retry.spawn(Some(stopped.cancel_for_replacement()));
        owner.wait().await;
        let idle = run_successor(&env, &owner, state, &peer, exit).await;
        let status = terminal_status(state, Arc::clone(&idle)).await;
        assert_eq!(
            status["incomplete"]["undelivered_count"], replaced,
            "{status}"
        );
        assert_eq!(status["settlement"]["count_unknown"], true);
        assert!(exchanges.lock().is_empty());
        owner
            .blocking_threads()
            .run(move || {
                assert!(!path.try_exists().unwrap());
                std::fs::rename(displaced, path).unwrap();
            })
            .await;
        let restored =
            run_successor(&env, &owner, state, &peer, idle.cancel_for_replacement()).await;
        let status = terminal_status(state, restored).await;
        assert_eq!(*exchanges.lock(), [(1, 1)]);
        assert_eq!(status["incomplete"]["undelivered_count"], 4, "{status}");
        assert!(status["settlement"].get("count_unknown").is_none());
        assert_eq!(recoverable_links(&env, &owner).await, 0);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn malformed_outbox_schema_preserves_the_count_and_discloses_hidden_domains() {
        assert_unreadable_sequences(
            "ALTER TABLE pending_forwards RENAME COLUMN seq TO broken",
            "ALTER TABLE pending_forwards RENAME COLUMN broken TO seq",
        )
        .await;
    }

    #[tokio::test]
    async fn rows_with_null_sequences_cannot_disappear_from_the_outbox_scan() {
        assert_unreadable_sequences(
            "ALTER TABLE pending_forwards RENAME COLUMN seq TO broken;
             ALTER TABLE pending_forwards ADD COLUMN seq INTEGER",
            "ALTER TABLE pending_forwards RENAME COLUMN seq TO missing;
             ALTER TABLE pending_forwards RENAME COLUMN broken TO seq",
        )
        .await;
    }

    async fn assert_unreadable_sequences(damage: &'static str, repair: &'static str) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let worker = prepare_successor(&env, &owner, &fixture.state, &fixture.peer);
        worker.router().forward(forwarded_items(4, "gamma.test", 1));
        let mut exited = worker.handle().cancel_for_replacement();
        worker.spawn(None);
        exited.wait_for(|&done| done).await.unwrap();
        edit_outbox(&env, &owner, damage).await;

        fixture
            .prepared
            .router()
            .forward(forwarded_items(2, "beta.test", 1));
        fixture.prepared.handle().cancel();
        fixture.prepared.spawn(Some(exited));
        owner.wait().await;

        let [failure] = reported(&fixture.reports).try_into().unwrap();
        assert!(failure.domains_truncated, "{failure:?}");
        assert_incomplete(
            &failure,
            ForwardingIncompleteReason::OutboxSpillFailed,
            6,
            &["beta.test"],
        );
        edit_outbox(&env, &owner, repair).await;
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 4);
        fixture.store_owner.stop().await;
    }

    #[rstest::rstest]
    #[case::none(0, &[], true)]
    #[case::escaped_key_too_large(13, &["beta.test"], true)]
    #[case::exact_fit(24, &["beta.test", "é\u{1}"], false)]
    #[tokio::test]
    async fn cancelled_forwarding_budgets_buffered_and_spilled_names_together(
        #[case] bytes: u64,
        #[case] keys: &[&str],
        #[case] truncated: bool,
    ) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let mut target = stopping_target(&env);
        target.durability.report_domain_bytes = bytes;
        let mut predecessor = ForwardOutbox::new(
            target.run_folder.as_deref(),
            target.durability,
            owner.blocking_threads(),
        );
        predecessor
            .flush_for_replacement(forwarded_items(4, "é\u{1}", 1))
            .await
            .unwrap();
        drop(predecessor);
        let fixture = stopping_forwarder_with_target(&env, &owner, target).await;
        let handle = Arc::clone(fixture.prepared.handle());
        fixture
            .prepared
            .router()
            .forward(forwarded_items(2, "beta.test", 1));
        handle.cancel();
        fixture.prepared.spawn(None);
        owner.wait().await;
        let error = handle.status().incomplete.unwrap();
        assert_incomplete(&error, ForwardingIncompleteReason::Cancelled, 6, keys);
        assert_eq!(error.domains_truncated, truncated);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn cancellation_before_recovery_reports_predecessor_and_queued_links() {
        use crate::store::load_record;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        fixture
            .prepared
            .router()
            .forward(forwarded_items(2, "beta.test", 1));
        let replaced = fixture.prepared.handle().cancel_for_replacement();
        fixture.prepared.spawn(None);
        let successor = prepare_forwarder(
            stopping_target(&env),
            Arc::clone(&fixture.state),
            Arc::clone(&fixture.peer),
            (*owner).clone(),
            Clock::system(),
        );
        successor
            .router()
            .forward(forwarded_items(1, "gamma.test", 1));
        let handle = Arc::clone(successor.handle());

        handle.cancel();
        successor.spawn(Some(replaced));
        owner.wait().await;

        let persisted = load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        fixture.store_owner.stop().await;
        let failure = handle.status().incomplete.unwrap();
        assert_eq!(failure.reason, ForwardingIncompleteReason::Cancelled);
        assert_eq!(failure.undelivered_count, 3);
        assert_eq!(failure.domains, ["beta.test", "gamma.test"]);
        assert_eq!(persisted.incomplete_forwards, [failure]);
    }

    #[rstest::rstest]
    #[case::only_pending(13, &["beta.test"], &[], true)]
    #[case::shared(26, &["beta.test", "gamma.test"], &["gamma.test"], true)]
    #[case::all(38, &["beta.test", "gamma.test", "zeta.test"], &["gamma.test", "zeta.test"], false)]
    #[tokio::test]
    async fn recovery_keeps_only_retained_domains_with_permanent_losses(
        #[case] bytes: u64,
        #[case] before: &[&str],
        #[case] after: &[&str],
        #[case] truncated: bool,
    ) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let prior = prepare_successor(&env, &owner, &fixture.state, &fixture.peer);
        for key in ["beta.test", "gamma.test"] {
            prior.router().forward(forwarded_items(1, key, 1));
        }
        let exited = prior.handle().cancel_for_replacement();
        prior.spawn(None);
        let cancelled = Arc::clone(fixture.prepared.handle());
        for key in ["gamma.test", "zeta.test"] {
            fixture
                .prepared
                .router()
                .forward(forwarded_items(1, key, 1));
        }
        cancelled.cancel();
        fixture.prepared.spawn(Some(exited));
        owner.wait().await;
        let id = &fixture.original.crawl_id;
        fixture
            .state
            .commit_report_budget(id, bytes, None)
            .await
            .unwrap();
        let restarted = Arc::new(State::new(CrawlRuntime::default()));
        restarted.bind_store(fixture.store.clone());
        restarted.hydrate().await.unwrap();
        let stored = restarted.get_known(id).unwrap();
        let reason = ForwardingIncompleteReason::Cancelled;
        assert_incomplete(&stored.incomplete_forwards[0], reason, 4, before);
        assert_eq!(stored.incomplete_forwards[0].domains_truncated, truncated);

        let peer = deduplicating_owner("part-0", Arc::default(), Arc::clone(&fixture.reports));
        run_successor(
            &env,
            &owner,
            &restarted,
            &peer,
            cancelled.cancel_for_replacement(),
        )
        .await;
        let recovered = crate::store::load_record(&fixture.store, id)
            .await
            .unwrap()
            .unwrap();
        assert_incomplete(&recovered.incomplete_forwards[0], reason, 2, after);
        assert_eq!(
            recovered.incomplete_forwards[0].domains_truncated,
            truncated
        );
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn failed_replacement_reports_recovered_and_in_memory_links() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let predecessor = prepare_forwarder(
            stopping_target(&env),
            Arc::clone(&fixture.state),
            Arc::clone(&fixture.peer),
            (*owner).clone(),
            Clock::system(),
        );
        let mut links = forwarded_items(3, "beta.test", 1);
        let fresh = links.split_off(2);
        predecessor.router().forward(links);
        let mut exited = predecessor.handle().cancel_for_replacement();
        predecessor.spawn(None);
        exited.wait_for(|&done| done).await.unwrap();

        // The successor can read both rows. Only its final write will fail.
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        owner
            .blocking_threads()
            .run(move || {
                Connection::open(path)
                    .unwrap()
                    .execute_batch(
                        "CREATE TRIGGER refuse_replacement BEFORE INSERT ON pending_forwards
                         BEGIN SELECT RAISE(ABORT, 'outbox write refused'); END;",
                    )
                    .unwrap();
            })
            .await;
        let handle = Arc::clone(fixture.prepared.handle());
        fixture.prepared.router().forward(fresh);
        fixture.prepared.spawn(Some(exited));
        owner.wait().await;

        assert_recovered_links(&env, &fixture.store_owner, 2).await;
        let reason = ForwardingIncompleteReason::OutboxSpillFailed;
        assert_incomplete(
            &handle.status().incomplete.unwrap(),
            reason,
            3,
            &["beta.test"],
        );
        assert_single_report(&fixture.reports, reason, 3, &["beta.test"]);

        let restarted = Arc::new(State::new(CrawlRuntime::default()));
        restarted.bind_store(fixture.store.clone());
        restarted.hydrate().await.unwrap();
        edit_outbox(&env, &owner, "DROP TRIGGER refuse_replacement").await;
        let worker = prepare_successor(&env, &owner, &restarted, &fixture.peer);
        worker.router().forward(forwarded_items(1, "delta.test", 1));
        let stopped = Arc::clone(worker.handle());
        stopped.cancel();
        worker.spawn(None);
        owner.wait().await;
        let id = &fixture.original.crawl_id;
        let cancelled = crate::store::load_record(&fixture.store, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            cancelled
                .incomplete_forwards
                .iter()
                .map(|report| report.undelivered_count)
                .sum::<u64>(),
            4,
            "one failed insert plus two durable links and one fresh cancellation"
        );
        let peer = deduplicating_owner("part-0", Arc::default(), Arc::clone(&fixture.reports));
        run_successor(
            &env,
            &owner,
            &restarted,
            &peer,
            stopped.cancel_for_replacement(),
        )
        .await;
        let recovered = crate::store::load_record(&fixture.store, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            recovered
                .incomplete_forwards
                .iter()
                .map(|report| report.undelivered_count)
                .sum::<u64>(),
            2,
            "only the two durable links could be recovered"
        );
        let notices = fixture.reports.lock().clone();
        assert_eq!(notices.len(), 3);
        assert_lead_recovery(&fixture.original, &notices, &recovered).await;
        assert_eq!(recoverable_links(&env, &owner).await, 0);
        fixture.store_owner.stop().await;
    }

    /// A successor keeps every link on disk and loads one batch at a time, so
    /// a link behind the first batch is still spilled when the owner
    /// acknowledges that batch.
    fn prepare_successor(
        env: &TestEnv,
        owner: &TaskStarter,
        state: &Arc<State>,
        peer: &Arc<dyn GroupPeer>,
    ) -> PreparedForwarder {
        let target = stopping_target(env);
        let mut map = (**target.map.read()).clone();
        for domain in ["gamma.test", "delta.test", "epsilon.test", "zeta.test"] {
            map.domain_overrides.insert(domain.to_owned(), 1);
        }
        prepare_forwarder(
            ForwarderTarget {
                map: Arc::new(RwLock::new(Arc::new(map))),
                durability: ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0),
                ..target
            },
            Arc::clone(state),
            Arc::clone(peer),
            owner.clone(),
            Clock::system(),
        )
    }

    /// Runs a successor to its exit.
    async fn run_successor(
        env: &TestEnv,
        owner: &TaskOwner,
        state: &Arc<State>,
        peer: &Arc<dyn GroupPeer>,
        previous_exit: watch::Receiver<bool>,
    ) -> Arc<ForwarderHandle> {
        let successor = prepare_successor(env, owner, state, peer);
        let handle = Arc::clone(successor.handle());
        successor.spawn(Some(previous_exit));
        owner.wait().await;
        handle
    }

    async fn edit_outbox(env: &TestEnv, owner: &TaskStarter, sql: &'static str) {
        let path = env.folder().join(FORWARD_OUTBOX_FILE);
        owner
            .blocking_threads()
            .run(move || Connection::open(path).unwrap().execute_batch(sql).unwrap())
            .await;
    }

    /// Links a successor would load from the outbox, whether or not their
    /// owner already accepted them.
    async fn recoverable_links(env: &TestEnv, owner: &TaskStarter) -> usize {
        let target = stopping_target(env);
        let mut successor = ForwardOutbox::new(
            target.run_folder.as_deref(),
            target.durability,
            owner.blocking_threads(),
        );
        successor.recover_pending().await.unwrap();
        successor.total_unacked_count()
    }

    #[tokio::test]
    async fn failed_outbox_delete_after_peer_ack_reports_only_the_link_still_pending() {
        use crate::store::load_record;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let mut links = forwarded_items(64, "beta.test", 1);
        links.extend(forwarded_items(1, "gamma.test", 1));
        let folder = env.folder();
        let exited =
            durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::clone(&fixture.reports);
        let peer = deduplicating_owner("part-0", Arc::clone(&exchanges), reports);

        let handle = run_successor(&env, &owner, &fixture.state, &peer, exited).await;

        // The owner holds the 64 acknowledged links: they are offered once,
        // stay durable as a whole and are not reported. Only the spilled
        // link of another domain is undelivered.
        assert_eq!(*exchanges.lock(), [(64, 64)]);
        let failure = handle
            .status()
            .incomplete
            .expect("forwarding ended incomplete");
        let reason = ForwardingIncompleteReason::OutboxSpillFailed;
        assert_incomplete(&failure, reason, 1, &["gamma.test"]);
        assert_single_report(&fixture.reports, reason, 1, &["gamma.test"]);
        let persisted = load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.incomplete_forwards, [failure]);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 65);

        // A successor with no Run folder has no evidence about the rows.
        // Its empty in-memory queue cannot retire the committed error.
        let successor = prepare_forwarder(
            ForwarderTarget {
                run_folder: None,
                ..stopping_target(&env)
            },
            Arc::clone(&fixture.state),
            Arc::clone(&peer),
            (*owner).clone(),
            Clock::system(),
        );
        successor.spawn(Some(handle.cancel_for_replacement()));
        owner.wait().await;
        assert_eq!(
            load_record(&fixture.store, &fixture.original.crawl_id)
                .await
                .unwrap(),
            Some(persisted),
        );
        assert_eq!(fixture.reports.lock().len(), 1);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn failed_outbox_delete_after_peer_ack_of_every_link_reports_nothing_undelivered() {
        use crate::store::load_record;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let links = forwarded_items(64, "beta.test", 1);
        let folder = env.folder();
        let exited =
            durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::clone(&fixture.reports);
        let peer = deduplicating_owner("part-0", Arc::clone(&exchanges), reports);

        let handle = run_successor(&env, &owner, &fixture.state, &peer, exited).await;

        // Rows a successor can load are not undelivered links: the owner
        // holds all 64, so nothing makes the crawl incomplete.
        assert_eq!(*exchanges.lock(), [(64, 64)]);
        assert_eq!(handle.status().incomplete, None);
        assert_eq!(fixture.reports.lock().len(), 0);
        let persisted = load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.incomplete_forwards, []);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 64);
        fixture.store_owner.stop().await;
    }

    #[rstest::rstest]
    #[case::failed_write(true)]
    #[case::earlier_peer(false)]
    #[tokio::test]
    async fn unproven_recovery_leaves_the_prior_failure_visible(#[case] failed_write: bool) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let id = &fixture.original.crawl_id;
        let mut links = forwarded_items(64, "beta.test", 1);
        links.extend(forwarded_items(1, "gamma.test", 1));
        let exit =
            durable_links_with_refused_delete(env.folder(), &owner, fixture.prepared, links).await;
        let peer = deduplicating_owner("part-0", Arc::default(), Arc::clone(&fixture.reports));
        let stopped = run_successor(&env, &owner, &fixture.state, &peer, exit).await;
        edit_outbox(&env, &owner, "DROP TRIGGER refuse_delete").await;
        let previous = crate::store::load_record(&fixture.store, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(previous.incomplete_forwards[0].undelivered_count, 1);
        if failed_write {
            crate::coordinator::handoff_tests::refuse_forwarding_commit(&fixture.store).await;
        } else {
            let mut older = previous;
            older.forwarding_settlements.clear();
            crate::store::save_record(&fixture.store, older)
                .await
                .unwrap();
        }
        let restarted = Arc::new(State::new(CrawlRuntime::default()));
        restarted.bind_store(fixture.store.clone());
        restarted.hydrate().await.unwrap();
        let handle = run_successor(
            &env,
            &owner,
            &restarted,
            &peer,
            stopped.cancel_for_replacement(),
        )
        .await;
        assert_eq!(recoverable_links(&env, &owner).await, 0);
        assert!(
            handle
                .status()
                .settlement
                .is_none_or(|entry| !entry.recovered)
        );
        assert_eq!(fixture.reports.lock().len(), 1);
        let saved = restarted
            .forwarder_status(&fixture.original.map.slots[0].run_id)
            .unwrap();
        assert_eq!(saved.incomplete.unwrap().undelivered_count, 1);
        fixture.store_owner.stop().await;
        let (reader, store) = inline_store(&env);
        let stored = crate::store::load_record(&store, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.incomplete_forwards[0].undelivered_count, 1);
        reader.stop().await;
    }

    #[tokio::test]
    async fn rows_kept_by_a_failed_outbox_delete_after_peer_ack_are_offered_again_then_forgotten() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let mut links = forwarded_items(64, "beta.test", 1);
        links.extend(forwarded_items(1, "gamma.test", 1));
        let folder = env.folder();
        let exited =
            durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::clone(&fixture.reports);
        let peer = deduplicating_owner("part-0", Arc::clone(&exchanges), reports);
        let stopped = run_successor(&env, &owner, &fixture.state, &peer, exited).await;
        edit_outbox(&env, &owner, "DROP TRIGGER refuse_delete").await;

        let exited = stopped.cancel_for_replacement();
        let handle = run_successor(&env, &owner, &fixture.state, &peer, exited).await;

        // Delivery is at least once: the owner sees the kept batch again and
        // accepts none of it. That acknowledgement is enough to forget it.
        assert_eq!(*exchanges.lock(), [(64, 64), (64, 0), (1, 1)]);
        assert_eq!(handle.status().incomplete, None);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 0);
        let recovered = crate::store::load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.incomplete_forwards, []);
        let notices = fixture.reports.lock().clone();
        assert_eq!(notices.len(), 2);
        assert_lead_recovery(&fixture.original, &notices, &recovered).await;
        fixture.store_owner.stop().await;
    }

    async fn assert_lead_recovery(
        original: &crate::store::PartitionedCrawlRecord,
        notices: &[Value],
        expected: &crate::store::PartitionedCrawlRecord,
    ) {
        use crate::coordinator::handoff::ReportIncompleteForwardHandler;
        use goodfetch_engine::PeerExtensionHandler;
        use goodfetch_protocol::group::LeadEpoch;

        let env = TestEnv::new();
        let (owner, store) = inline_store(&env);
        let lead = Arc::new(State::new(CrawlRuntime::default()));
        crate::store::save_record(&store, original.clone())
            .await
            .unwrap();
        lead.bind_store(store.clone());
        let deliver = |notice: &Value| {
            let member = "part-0".to_owned();
            let epoch = LeadEpoch::new(1);
            if notice.get("record").is_some() {
                ReportIncompleteForwardHandler(Arc::clone(&lead)).handle(
                    member,
                    epoch,
                    notice.clone(),
                )
            } else {
                crate::coordinator::handoff::ForwardRecoveredHandler(Arc::clone(&lead)).handle(
                    member,
                    epoch,
                    notice.clone(),
                )
            }
        };
        deliver(&notices[0]).await.unwrap();
        let before = lead.get_known(&original.crawl_id).unwrap();
        assert_eq!(before.incomplete_forwards.len(), 1);
        for notice in notices.iter().rev() {
            deliver(notice).await.unwrap();
        }
        assert_eq!(&lead.cache_record(before), expected);
        owner.stop().await;
        let (owner, reopened) = inline_store(&env);
        let after = crate::store::load_record(&reopened, &original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&after, expected);
        let reply = crate::coordinator::handoff_tests::report_from_store(
            &env,
            &after,
            || Ok(json!({"pending":0})),
            None,
        )
        .await;
        if expected.incomplete_forwards.is_empty() {
            assert_eq!(reply["result"]["completeness"], "complete", "{reply}");
            assert!(reply["result"]["error"].is_null());
        } else {
            let details = &reply["result"]["error"]["details"];
            assert_eq!(details["undelivered_count"], 2, "{reply}");
            let causes = details["causes"].as_array().unwrap();
            assert_eq!(causes.len(), 2);
            for reason in ["outbox_spill_failed", "cancelled"] {
                assert!(
                    causes
                        .iter()
                        .any(|cause| cause["reason"] == reason && cause["undelivered_count"] == 1)
                );
            }
        }
        owner.stop().await;
    }

    async fn refuse_second_delete_in_each_window(env: &TestEnv, owner: &TaskStarter) {
        edit_outbox(
            env,
            owner,
            "DROP TRIGGER IF EXISTS refuse_delete;
             CREATE TRIGGER refuse_delete BEFORE DELETE ON pending_forwards
             WHEN OLD.seq % 64 = 2 BEGIN SELECT RAISE(ABORT, 'delete refused'); END;",
        )
        .await;
    }

    // Neither a refill nor a domain scan should fetch an accepted row.
    // Prefix it with an invalid UTF-8 byte so a TEXT read would fail.
    async fn make_first_row_unreadable(env: &TestEnv, owner: &TaskStarter) {
        edit_outbox(
            env,
            owner,
            "UPDATE pending_forwards SET link_json = CAST(x'ff' AS TEXT) || link_json WHERE seq = 1",
        )
        .await;
    }

    #[tokio::test]
    async fn repeated_failed_deletes_leave_accepted_rows_unread_until_replacement() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let first = forwarded_items(64, "beta.test", 1);
        let exited =
            durable_links_with_refused_delete(env.folder(), &owner, fixture.prepared, first).await;
        refuse_second_delete_in_each_window(&env, &owner).await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let (peer, mut acknowledgements) = observing_owner(
            "part-0",
            Arc::clone(&exchanges),
            Arc::clone(&fixture.reports),
        );
        let worker = prepare_successor(&env, &owner, &fixture.state, &peer);
        let handle = Arc::clone(worker.handle());
        let router = Arc::clone(worker.router());
        worker.spawn(Some(exited));
        let mut pages = forwarded_items(960, "gamma.test", 1).into_iter();
        for window in 1..16 {
            await_window(&mut acknowledgements, window, &handle).await;
            router.forward(pages.by_ref().take(64).collect());
        }
        await_window(&mut acknowledgements, 16, &handle).await;
        assert_eq!(*exchanges.lock(), [(64, 64); 16]);
        assert_eq!(recoverable_links(&env, &owner).await, 1024);

        make_first_row_unreadable(&env, &owner).await;
        let mut links = forwarded_items(64, "delta.test", 1);
        links.extend(forwarded_items(1, "zeta.test", 1));
        router.forward(links);
        drop(router);
        owner.wait().await;

        assert_eq!(*exchanges.lock(), [(64, 64); 17]);
        let reason = ForwardingIncompleteReason::OutboxSpillFailed;
        assert_single_report(&fixture.reports, reason, 1, &["zeta.test"]);
        edit_outbox(
            &env,
            &owner,
            "DROP TRIGGER refuse_delete;
             UPDATE pending_forwards SET link_json = CAST(substr(CAST(link_json AS BLOB), 2) AS TEXT)
             WHERE seq = 1",
        )
        .await;
        let exited = handle.cancel_for_replacement();
        let successor = run_successor(&env, &owner, &fixture.state, &peer, exited).await;
        assert_eq!(successor.status().incomplete, None);
        let replay = exchanges.lock().split_off(17);
        assert_eq!(replay[..17], [(64, 0); 17]);
        assert_eq!(replay[17..], [(1, 1)]);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 0);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn failed_local_delete_keeps_the_spilled_links_between_admissions() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let mut map = (**stopping_target(&env).map.read()).clone();
        map.domain_overrides.insert("local.test".to_owned(), 0);
        map.domain_overrides.insert("gamma.test".to_owned(), 1);
        let policy = ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0);
        let mut outbox = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        let mut local = forwarded_items(129, "local.test", 0).into_iter();
        let first = outbox
            .enqueue(local.by_ref().take(64).collect(), &map, 0)
            .await
            .unwrap();
        refuse_second_delete_in_each_window(&env, &owner).await;
        let admitted: Vec<_> = first.into_iter().map(|(seq, _)| seq).collect();
        outbox.mark_local_admitted(&admitted).await.unwrap();
        make_first_row_unreadable(&env, &owner).await;

        // A single local admission can combine more than one batch. The two
        // remote links remain spilled on opposite sides of the second batch.
        let mut batch = local.by_ref().take(2).collect::<Vec<_>>();
        batch.extend(forwarded_items(1, "beta.test", 1));
        let mut pending = outbox.enqueue(batch, &map, 0).await.unwrap();
        let mut batch = local.collect::<Vec<_>>();
        batch.extend(forwarded_items(1, "gamma.test", 1));
        pending.extend(outbox.enqueue(batch, &map, 0).await.unwrap());
        let admitted: Vec<_> = pending.into_iter().map(|(seq, _)| seq).collect();
        assert_eq!(admitted.len(), 65);

        outbox.mark_local_admitted(&admitted).await.unwrap_err();

        assert_eq!(outbox.total_unacked_count(), 2);
        assert_eq!(
            outbox.domains_for_target(1, &map).await.unwrap(),
            ["beta.test", "gamma.test"]
        );
        let domains = outbox
            .collect_unacked_domains(ReportDomains::new(DEFAULT_REPORT_DOMAIN_BYTES))
            .await;
        assert_eq!(
            domains.keys.into_iter().collect::<Vec<_>>(),
            ["beta.test", "gamma.test"]
        );
        owner.stop().await;
    }

    #[tokio::test]
    async fn a_negative_sequence_invalidates_the_spill_even_with_readable_links_after_it() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let map = Arc::clone(&stopping_target(&env).map.read());
        let policy = ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0);
        let mut outbox = ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
        let remote = forwarded_items(2, "beta.test", 1);
        assert_eq!(outbox.enqueue(remote, &map, 0).await.unwrap(), []);
        edit_outbox(
            &env,
            &owner,
            "UPDATE pending_forwards SET seq = -1 WHERE seq = 1",
        )
        .await;

        let failure = outbox.refill_from_spill(&map, 0).await.unwrap_err();

        assert_eq!(
            failure.reason,
            ForwardingIncompleteReason::OutboxSpillFailed
        );
        assert!(outbox.domains_for_target(1, &map).await.is_err());
        assert_eq!(outbox.total_unacked_count(), 2);
        owner.stop().await;
    }

    // On these single-threaded inline workers the reply and SQLite delete
    // run in the same poll, before the next window can arrive.
    async fn await_window(
        replies: &mut watch::Receiver<usize>,
        window: usize,
        handle: &ForwarderHandle,
    ) {
        tokio::time::timeout(
            Duration::from_secs(3),
            replies.wait_for(|count| *count >= window),
        )
        .await
        .expect("owner must acknowledge the window")
        .unwrap();
        assert_eq!(handle.pending_count(), 0);
    }

    #[tokio::test]
    async fn links_found_after_a_failed_outbox_delete_are_still_delivered() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let links = forwarded_items(64, "beta.test", 1);
        let folder = env.folder();
        let exited =
            durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::clone(&fixture.reports);
        let (peer, mut acknowledgements) =
            observing_owner("part-0", Arc::clone(&exchanges), reports);
        let successor = prepare_successor(&env, &owner, &fixture.state, &peer);
        let router = Arc::clone(successor.router());
        let handle = Arc::clone(successor.handle());
        successor.spawn(Some(exited));
        await_window(&mut acknowledgements, 1, &handle).await;
        assert_eq!(*exchanges.lock(), [(64, 64)]);
        edit_outbox(&env, &owner, "DROP TRIGGER refuse_delete").await;

        for (count, domain) in [(2, "delta.test"), (3, "epsilon.test"), (4, "zeta.test")] {
            router.forward(forwarded_items(count, domain, 1));
        }
        drop(router);
        owner.wait().await;

        // Nothing was undelivered when the delete failed, so it costs the
        // later links nothing, and the 64 kept rows are not offered again.
        let later = exchanges.lock().split_off(1);
        let offered: usize = later.iter().map(|&(offered, _)| offered).sum();
        let accepted: usize = later.iter().map(|&(_, accepted)| accepted).sum();
        let undelivered = handle
            .status()
            .incomplete
            .map_or(0, |failure| failure.undelivered_count);
        assert_eq!((offered, accepted, undelivered), (9, 9, 0));
        assert_eq!(fixture.reports.lock().len(), 0);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 64);
        fixture.store_owner.stop().await;
    }

    /// What happens while a caller waits for the peer's first answer, set
    /// once the forwarder it acts on exists.
    type Interruption = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

    fn interrupt(interruption: &Interruption) {
        let act = interruption.lock().take();
        if let Some(act) = act {
            act();
        }
    }

    /// Accepts every link it is offered and every report.
    fn interrupted_peer(
        interruption: &Interruption,
        reports: &Arc<Mutex<Vec<Value>>>,
    ) -> Arc<dyn GroupPeer> {
        let (delivering, reporting) = (Arc::clone(interruption), Arc::clone(interruption));
        let reports = Arc::clone(reports);
        Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |method, payload| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                interrupt(&delivering);
                let request: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: request.links.len(),
                    rerouted: 0,
                    credits_granted: request.credits_requested,
                    current_map_epoch: request.partition_map_epoch,
                })
                .unwrap())
            },
            move |method, payload| {
                assert_eq!(method, PEER_REPORT_INCOMPLETE_FORWARD);
                interrupt(&reporting);
                reports.lock().push(payload.clone());
                Ok(json!({ "ok": true }))
            },
            |_, _| unreachable!("forwarding uses only peer extensions"),
        ))
    }

    #[tokio::test]
    async fn successive_forwarders_report_all_links_refused_for_the_same_run() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let first = Arc::clone(fixture.prepared.router());
        let exit = fixture.prepared.handle().cancel_for_replacement();
        fixture.prepared.spawn(None);
        let interruption = Interruption::default();
        let peer = interrupted_peer(&interruption, &fixture.reports);
        let successor = prepare_successor(&env, &owner, &fixture.state, &peer);
        let second = Arc::clone(successor.router());
        successor.handle().cancel();
        successor.spawn(Some(exit));
        owner.wait().await;

        // A producer can retain the old router past the replacement's exit.
        first.forward(forwarded_items(5, "beta.test", 1));
        owner.wait().await;
        // The old router refuses another batch while the new one reports.
        *interruption.lock() = Some(Box::new(move || {
            first.forward(forwarded_items(2, "beta.test", 1));
        }));
        second.forward(forwarded_items(3, "gamma.test", 1));
        owner.wait().await;

        let [earlier, later, total] = reported(&fixture.reports).try_into().unwrap();
        let reason = ForwardingIncompleteReason::ForwarderClosed;
        assert_incomplete(&earlier, reason, 5, &["beta.test"]);
        assert_incomplete(&later, reason, 8, &["beta.test", "gamma.test"]);
        assert_incomplete(&total, reason, 10, &["beta.test", "gamma.test"]);
        let persisted = crate::store::load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.incomplete_forwards, [total]);
        fixture.store_owner.stop().await;
    }

    /// Covers: `setting:crawl.forwarding.max_report_domain_bytes`
    #[tokio::test]
    async fn refused_domains_stay_bounded_across_restart_and_delayed_delivery() {
        use goodfetch_engine::PeerExtensionHandler;
        use goodfetch_protocol::group::LeadEpoch;

        use crate::coordinator::handoff::ReportIncompleteForwardHandler;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let mut target = stopping_target(&env);
        let settings = json!({
            "run_state": {"memory": {"budget": 0}},
            "crawl": {"forwarding": {"max_report_domain_bytes": 13}}
        });
        target.durability =
            ForwardDurabilityPolicy::from_settings_map(settings.as_object().unwrap());
        let fixture = stopping_forwarder_with_target(&env, &owner, target).await;
        let first = Arc::clone(fixture.prepared.router());
        drop(fixture.prepared);
        first.forward(forwarded_items(2, "beta.test", 1));
        owner.wait().await;
        let earlier = fixture.reports.lock()[0].clone();
        assert_eq!(earlier["record"]["domains"], json!(["beta.test"]));
        assert!(earlier["record"].get("domains_truncated").is_none());
        for i in 0..1024 {
            first.forward(forwarded_items(2, &format!("remote-{i}.test"), 1));
        }
        owner.wait().await;
        let last = fixture.reports.lock().last().unwrap().clone();
        assert_eq!(last["record"]["undelivered_count"], 2050);
        assert_eq!(last["record"]["domains"].as_array().unwrap().len(), 1);
        assert_eq!(last["record"]["domains_truncated"], true);
        drop(first);
        drop(fixture.state);

        let after = Arc::new(State::new(CrawlRuntime::default()));
        after.bind_store(fixture.store.clone());
        after.hydrate().await.unwrap();
        // A successor with a larger budget still cannot restore the omitted names.
        let successor = prepare_successor(&env, &owner, &after, &fixture.peer);
        let router = Arc::clone(successor.router());
        drop(successor);
        router.forward(forwarded_items(3, "gamma.test", 1));
        owner.wait().await;
        ReportIncompleteForwardHandler(after)
            .handle("part-0".to_owned(), LeadEpoch::new(1), earlier)
            .await
            .unwrap();
        let persisted = crate::store::load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        let [total] = persisted.incomplete_forwards.as_slice() else {
            panic!("one source")
        };
        assert_incomplete(
            total,
            ForwardingIncompleteReason::ForwarderClosed,
            2053,
            &["beta.test", "gamma.test"],
        );
        assert_eq!(
            serde_json::to_value(total).unwrap()["domains_truncated"],
            true
        );
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn narrowing_masks_queued_refusals_even_when_the_commit_fails() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let id = &fixture.original.crawl_id;
        let run = &fixture.original.map.slots[0].run_id;
        let router = Arc::clone(fixture.prepared.router());
        fixture
            .state
            .active_forwarders
            .lock()
            .insert(run.clone(), Arc::clone(fixture.prepared.handle()));
        drop(fixture.prepared);
        fixture
            .state
            .commit_report_budget(id, 17, None)
            .await
            .unwrap();
        crate::coordinator::handoff_tests::refuse_forwarding_commit(&fixture.store).await;
        router.forward(forwarded_items(3, "beta.test", 1));
        let error = fixture
            .state
            .commit_report_budget(id, 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code(), ProtocolFailure::InternalError.name());
        owner.wait().await;
        let status = fixture
            .state
            .forwarder_status(run)
            .unwrap()
            .incomplete
            .unwrap();
        let reason = ForwardingIncompleteReason::ForwarderClosed;
        assert_incomplete(&status, reason, 3, &[]);
        assert!(status.domains_truncated);
        assert_single_report(&fixture.reports, reason, 3, &[]);
        fixture.store_owner.stop().await;
        let (reader, store) = inline_store(&env);
        let stored = crate::store::load_record(&store, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.report_domain_bytes, Some(17));
        reader.stop().await;
    }

    #[tokio::test]
    async fn a_restarted_forwarder_keeps_the_committed_refusals_of_its_run() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let first = Arc::clone(fixture.prepared.router());
        drop(fixture.prepared);
        first.forward(forwarded_items(5, "beta.test", 1));
        owner.wait().await;
        drop(first);
        drop(fixture.state);

        let restarted = Arc::new(State::new(CrawlRuntime::default()));
        restarted.bind_store(fixture.store.clone());
        restarted.hydrate().await.unwrap();
        let successor = prepare_successor(&env, &owner, &restarted, &fixture.peer);
        let router = Arc::clone(successor.router());
        drop(successor);
        router.forward(forwarded_items(1, "beta.test", 1));
        router.forward(forwarded_items(2, "gamma.test", 1));
        owner.wait().await;

        let reason = ForwardingIncompleteReason::ForwarderClosed;
        let [_, total] = reported(&fixture.reports).try_into().unwrap();
        assert_incomplete(&total, reason, 8, &["beta.test", "gamma.test"]);
        fixture.store_owner.stop().await;
    }

    async fn fail_first_publication(
        env: &TestEnv,
        fixture: &StoppingForwarder,
    ) -> Arc<dyn GroupPeer> {
        let path = env.folder().join(crate::store::STORE.file());
        fixture
            .store
            .write(|db| {
                db.execute_batch(
                    "CREATE TRIGGER refuse_first BEFORE INSERT ON partitioned_crawls
                 BEGIN SELECT RAISE(ABORT, 'first commit refused'); END;",
                )
            })
            .await
            .unwrap();
        let reports = Arc::clone(&fixture.reports);
        Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |_, _| unreachable!("the worker has exited"),
            move |method, payload| {
                assert_eq!(method, PEER_REPORT_INCOMPLETE_FORWARD);
                let mut received = reports.lock();
                received.push(payload.clone());
                if received.len() == 1 {
                    // The local commit failed before the Lead saw this report.
                    Connection::open(&path)
                        .unwrap()
                        .execute_batch("DROP TRIGGER refuse_first")
                        .unwrap();
                    return Err(CallError::protocol(
                        ProtocolFailure::InternalError,
                        "lost reply",
                    ));
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| unreachable!("a report uses the peer extension"),
        ))
    }

    #[rstest::rstest]
    #[case::retry(false, 1, 3)]
    #[case::already_superseded(true, 2, 4)]
    #[tokio::test]
    async fn replacements_preserve_the_latest_loss_after_both_writes_fail(
        #[case] superseded: bool,
        #[case] revision: u64,
        #[case] count: u64,
    ) {
        use crate::coordinator::handoff_tests::{refuse_forwarding_commit, report_from_store};

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let state = &fixture.state;
        let id = &fixture.original.crawl_id;
        refuse_forwarding_commit(&fixture.store).await;
        let reports = Arc::clone(&fixture.reports);
        let offline: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |method, _| panic!("unexpected delivery {method}"),
            move |method, payload| {
                assert_eq!(method, PEER_REPORT_INCOMPLETE_FORWARD);
                reports.lock().push(payload.clone());
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "offline",
                ))
            },
            |method, _| panic!("unexpected RPC {method}"),
        ));
        let worker = prepare_successor(&env, &owner, state, &offline);
        let old = Arc::clone(worker.handle());
        worker.router().forward(forwarded_items(3, "beta.test", 1));
        old.cancel();
        worker.spawn(None);
        owner.wait().await;
        let before = terminal_status(state, Arc::clone(&old)).await;
        assert_eq!(before["settlement"]["lost"]["cancelled"], 3);
        assert_eq!(fixture.reports.lock().len(), 2);

        let first =
            run_successor(&env, &owner, state, &offline, old.cancel_for_replacement()).await;
        let retry = terminal_status(state, Arc::clone(&first)).await;
        assert_eq!(retry, before);
        assert_eq!(fixture.reports.lock().len(), 4);
        assert_eq!(
            crate::store::load_record(&fixture.store, id)
                .await
                .unwrap()
                .as_ref(),
            Some(&fixture.original)
        );
        fixture
            .store
            .write(|db| db.execute_batch("DROP TRIGGER refuse_report"))
            .await
            .unwrap();
        state.commit_report_budget(id, 0, None).await.unwrap();
        if superseded {
            use goodfetch_engine::PeerExtensionHandler;
            use goodfetch_protocol::group::LeadEpoch;

            let mut notice = fixture.reports.lock()[0].clone();
            notice["settlement"]["revision"] = json!(2);
            notice["settlement"]["lost"]["cancelled"] = json!(4);
            notice["record"]["undelivered_count"] = json!(4);
            crate::coordinator::handoff::ReportIncompleteForwardHandler(Arc::clone(state))
                .handle("part-0".to_owned(), LeadEpoch::new(1), notice)
                .await
                .unwrap();
        }

        let second = run_successor(
            &env,
            &owner,
            state,
            &fixture.peer,
            first.cancel_for_replacement(),
        )
        .await;
        let after = terminal_status(state, second).await;
        assert_eq!(after["settlement"]["revision"], revision);
        assert_eq!(after["settlement"]["lost"]["cancelled"], count);
        let notices = fixture.reports.lock().clone();
        assert_eq!(notices.len(), 5);
        assert!(!notices[4].to_string().contains("beta.test"));
        fixture.store_owner.stop().await;
        let (reader, store) = inline_store(&env);
        let saved = crate::store::load_record(&store, id)
            .await
            .unwrap()
            .unwrap();
        reader.stop().await;
        assert_eq!(saved.incomplete_forwards[0].undelivered_count, count);
        assert_eq!(saved.incomplete_forwards[0].domains, Vec::<String>::new());
        assert!(saved.incomplete_forwards[0].domains_truncated);
        let replies = Mutex::new([after, json!({"pending":0})].into_iter().cycle());
        let reply = report_from_store(
            &env,
            &saved,
            move || Ok(replies.lock().next().unwrap()),
            None,
        )
        .await;
        assert_eq!(
            reply["result"]["error"]["details"]["undelivered_count"], count,
            "{reply}"
        );
    }

    #[tokio::test]
    async fn a_failed_publication_cannot_reuse_the_worker_revision_after_restart() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let peer = fail_first_publication(&env, &fixture).await;
        let worker = prepare_successor(&env, &owner, &fixture.state, &peer);
        worker.router().forward(forwarded_items(3, "beta.test", 1));
        worker.handle().cancel();
        worker.spawn(None);
        owner.wait().await;
        let restarted = Arc::new(State::new(CrawlRuntime::default()));
        restarted.bind_store(fixture.store.clone());
        restarted.hydrate().await.unwrap();
        let worker = prepare_successor(&env, &owner, &restarted, &peer);
        worker.router().forward(forwarded_items(1, "delta.test", 1));
        worker.handle().cancel();
        worker.spawn(None);
        owner.wait().await;
        let notices = fixture.reports.lock().clone();
        assert_eq!(notices.len(), 3);
        assert_eq!(notices[0], notices[1]);
        assert_eq!(notices[2]["record"]["undelivered_count"], 4);
        assert_eq!(notices[2]["settlement"]["revision"], 2);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn a_final_refusal_total_is_retried_after_a_failed_commit_and_lost_reply() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let peer = fail_first_publication(&env, &fixture).await;
        let closed = prepare_successor(&env, &owner, &fixture.state, &peer);
        let router = Arc::clone(closed.router());
        drop(closed);

        router.forward(forwarded_items(3, "beta.test", 1));
        owner.wait().await;

        let [first, retry] = reported(&fixture.reports).try_into().unwrap();
        assert_eq!(first, retry);
        assert_incomplete(
            &retry,
            ForwardingIncompleteReason::ForwarderClosed,
            3,
            &["beta.test"],
        );
        let persisted = crate::store::load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.incomplete_forwards, [retry]);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn links_refused_while_a_report_is_sent_raise_the_reported_total() {
        use crate::store::load_record;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let interruption = Interruption::default();
        let peer = interrupted_peer(&interruption, &fixture.reports);
        let closed = prepare_successor(&env, &owner, &fixture.state, &peer);
        let router = Arc::clone(closed.router());
        let late = Arc::clone(&router);
        *interruption.lock() = Some(Box::new(move || {
            late.forward(forwarded_items(2, "gamma.test", 1));
        }));
        drop(closed);

        router.forward(forwarded_items(3, "beta.test", 1));
        owner.wait().await;

        // The Lead replaces its record of the same reason, so the second
        // report has to cover the links of the first.
        let reason = ForwardingIncompleteReason::ForwarderClosed;
        let [first, second] = reported(&fixture.reports).try_into().unwrap();
        assert_incomplete(&first, reason, 3, &["beta.test"]);
        assert_incomplete(&second, reason, 5, &["beta.test", "gamma.test"]);
        let persisted = load_record(&fixture.store, &fixture.original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.incomplete_forwards, [second]);
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn replacement_during_a_failed_outbox_delete_hands_over_every_pending_link() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let mut links = forwarded_items(64, "beta.test", 1);
        links.extend(forwarded_items(1, "gamma.test", 1));
        let folder = env.folder();
        let exited =
            durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
        let interruption = Interruption::default();
        let peer = interrupted_peer(&interruption, &fixture.reports);
        let replaced = prepare_successor(&env, &owner, &fixture.state, &peer);
        let handle = Arc::clone(replaced.handle());
        let (router, stopping) = (Arc::clone(replaced.router()), Arc::clone(&handle));
        *interruption.lock() = Some(Box::new(move || {
            router.forward(forwarded_items(2, "delta.test", 1));
            let _exit = stopping.cancel_for_replacement();
        }));
        replaced.spawn(Some(exited));
        owner.wait().await;

        // One link was still spilled and two were buffered. None is lost:
        // the successor finds them beside the 64 rows the delete kept.
        assert_eq!(handle.status().incomplete, None);
        assert_eq!(fixture.reports.lock().len(), 0);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 67);

        edit_outbox(&env, &owner, "DROP TRIGGER refuse_delete").await;
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let reports = Arc::clone(&fixture.reports);
        let peer = deduplicating_owner("part-0", Arc::clone(&exchanges), reports);
        let exited = handle.cancel_for_replacement();
        let handle = run_successor(&env, &owner, &fixture.state, &peer, exited).await;
        assert_eq!(*exchanges.lock(), [(64, 64), (3, 3)]);
        assert_eq!(handle.status().incomplete, None);
        assert_eq!(recoverable_links(&env, &fixture.store_owner).await, 0);
        fixture.store_owner.stop().await;
    }

    #[test]
    fn overflow_during_a_failed_outbox_delete_logs_the_delete_error() {
        let env = TestEnv::new();
        let runtime = goodfetch_test_support::runtime();
        let overflow_during_a_failed_delete = async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let fixture = stopping_forwarder(&env, &owner).await;
            let mut links = forwarded_items(64, "beta.test", 1);
            links.extend(forwarded_items(1, "gamma.test", 1));
            let folder = env.folder();
            let exited =
                durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
            let interruption = Interruption::default();
            let peer = interrupted_peer(&interruption, &fixture.reports);
            let overflowing = prepare_successor(&env, &owner, &fixture.state, &peer);
            let router = Arc::clone(overflowing.router());
            *interruption.lock() = Some(Box::new(move || {
                for _ in 0..128 {
                    router.forward(forwarded_items(1, "delta.test", 1));
                }
                router.forward(forwarded_items(4097, "delta.test", 1));
            }));
            overflowing.spawn(Some(exited));
            owner.wait().await;
            fixture.store_owner.stop().await;
            fixture.reports
        };
        let (reports, log) =
            goodfetch_test_support::logged(|| runtime.block_on(overflow_during_a_failed_delete));

        // The record names the overflow, which decides what was lost. The
        // log is the only trace of the rows the delete left behind.
        let reason = ForwardingIncompleteReason::OverflowInboxFull;
        assert_single_report(&reports, reason, 4226, &["delta.test", "gamma.test"]);
        assert_warned(&log, "delete refused");
    }

    #[test]
    fn unreadable_spilled_domain_holds_the_ownership_refresh_until_the_deadline() {
        let env = TestEnv::new();
        let runtime = goodfetch_test_support::runtime();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let methods = Arc::clone(&asked);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |_, _| {
                Err(CallError::new(
                    &RUN_NOT_FOUND,
                    "partition 1 ended",
                    &json!({}),
                ))
            },
            move |method, _| {
                methods.lock().push(method.to_owned());
                Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                    map: None,
                    owner: None,
                    reason: Some(ResolveForwardOwnerReason::NoLiveOwner),
                })
                .unwrap())
            },
            |_, _| unreachable!("forwarding uses only peer extensions"),
        ));
        let refresh_with_an_unreadable_row = async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let fixture = stopping_forwarder(&env, &owner).await;
            let mut links = forwarded_items(64, "beta.test", 1);
            links.extend(forwarded_items(1, "gamma.test", 1));
            let folder = env.folder();
            let exited =
                durable_links_with_refused_delete(folder, &owner, fixture.prepared, links).await;
            let unreadable = "UPDATE pending_forwards SET link_json = '{' WHERE seq = 65";
            edit_outbox(&env, &owner, unreadable).await;
            let handle = run_successor(&env, &owner, &fixture.state, &peer, exited).await;
            fixture.store_owner.stop().await;
            handle.status().incomplete.unwrap()
        };
        let (failure, log) =
            goodfetch_test_support::logged(|| runtime.block_on(refresh_with_an_unreadable_row));

        // Asking the Lead about `beta.test` alone would settle the crawl on
        // a partial list. The worker retries the read instead.
        let reason = ForwardingIncompleteReason::DeadlineExceeded;
        assert_incomplete(&failure, reason, 65, &["beta.test"]);
        assert!(failure.domains_truncated);
        let unreadable = "decode forward outbox row 65";
        assert!(failure.message.contains(unreadable), "{}", failure.message);
        assert_eq!(*asked.lock(), [PEER_REPORT_INCOMPLETE_FORWARD]);
        assert_warned(&log, unreadable);
    }

    #[rstest::rstest]
    #[case::replacement(false)]
    #[case::replacement_during_shutdown(true)]
    #[tokio::test]
    async fn replacement_waits_for_an_admitted_channel_permit(#[case] shutting_down: bool) {
        use std::task::{Context, Waker};

        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let target = stopping_target(&env);
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            target.durability,
            owner.blocking_threads(),
        );
        let (handle, mut stop) =
            idle_forwarder(target.crawl_id.clone(), target.local_run_id.clone());
        let reports = Arc::new(Mutex::new(Vec::new()));
        let peer = gated_delivery_peer(
            Arc::default(),
            Arc::default(),
            Arc::default(),
            Arc::clone(&reports),
        );
        let clock = Clock::system();
        let (tx, mut rx) = mpsc::channel(1);
        let permit = tx.try_reserve().unwrap();
        if shutting_down {
            owner.cancel();
        } else {
            let _exit = handle.cancel_for_replacement();
        }
        {
            let mut drain = std::pin::pin!(run_custom_drain(
                &target,
                (&mut outbox, &mut rx, &mut stop),
                &peer,
                &clock,
                &owner,
                &handle,
            ));
            assert!(
                drain
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert!(tx.is_closed());
            if shutting_down {
                // The worker has observed shutdown but still owes this sender a handoff.
                let _exit = handle.cancel_for_replacement();
            }
            permit.send(forwarded_items(2, "beta.test", 1));
            assert_eq!(drain.await, DrainOutcome::Replaced);
        }
        drop(outbox);
        assert_recovered_links(&env, &owner, 2).await;
        owner.stop().await;
        assert!(handle.status().incomplete.is_none());
        assert_eq!(reports.lock().len(), 0);
    }

    #[rstest::rstest]
    #[case::buffered(1, ForwardingIncompleteReason::Cancelled, 129)]
    #[case::overflow(4097, ForwardingIncompleteReason::OverflowInboxFull, 4225)]
    #[tokio::test]
    async fn cancellation_before_open_reports_buffered_links_exactly_once(
        #[case] extra: usize,
        #[case] reason: ForwardingIncompleteReason,
        #[case] expected: u64,
    ) {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let fixture = stopping_forwarder(&env, &owner).await;
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());
        for _ in 0..128 {
            router.forward(forwarded_items(1, "beta.test", 1));
        }
        router.forward(forwarded_items(extra, "beta.test", 1));
        handle.cancel();
        let mut exited = handle.cancel_for_replacement();
        fixture.prepared.spawn(None);
        exited.wait_for(|&done| done).await.unwrap();
        router.forward(forwarded_items(1, "late.test", 1));
        owner.wait().await;
        let settled = handle.status().incomplete.unwrap();
        assert_incomplete(&settled, reason, expected, &["beta.test"]);
        // The refused link is in no record of the worker, which never held it.
        let [first, second] = reported(&fixture.reports).try_into().unwrap();
        assert_eq!(first, settled);
        let refused = ForwardingIncompleteReason::ForwarderClosed;
        assert_incomplete(&second, refused, 1, &["late.test"]);
        let status = terminal_status(&fixture.state, handle).await;
        assert_eq!(status["incomplete"], json!(first));
        assert_eq!(status["refused"], json!(second));
        fixture.store_owner.stop().await;
    }

    #[tokio::test]
    async fn two_maximum_domain_lists_fit_in_a_peer_status_with_its_envelope() {
        use goodfetch_engine::framing::MAX_MESSAGE_BYTES;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let mut target = stopping_target(&env);
        target.durability.report_domain_bytes = MAX_REPORT_DOMAIN_BYTES;
        let fixture = stopping_forwarder_with_target(&env, &owner, target).await;
        let handle = Arc::clone(fixture.prepared.handle());
        let router = Arc::clone(fixture.prepared.router());
        let key = "x".repeat(4_194_304 - 4);
        router.forward(forwarded_items(1, &key, 1));
        handle.cancel();
        fixture.prepared.spawn(None);
        owner.wait().await;
        router.forward(forwarded_items(1, &"\n".repeat(4_194_304), 1));
        router.forward(forwarded_items(1, &key, 1));
        owner.wait().await;
        let status = terminal_status(&fixture.state, handle).await;
        assert_eq!(status["refused"]["undelivered_count"], 2);
        assert_eq!(status["refused"]["domains_truncated"], true);
        assert_eq!(
            serde_json::to_vec(&status["refused"]["domains"])
                .unwrap()
                .len(),
            4_194_304
        );
        assert_eq!(
            serde_json::to_vec(&status["incomplete"]["domains"])
                .unwrap()
                .len(),
            4_194_304
        );
        let reply = json!({"jsonrpc":"2.0", "id":"status", "result":status});
        assert!(serde_json::to_vec(&reply).unwrap().len() < MAX_MESSAGE_BYTES);
        fixture.store_owner.stop().await;
    }

    async fn terminal_status(state: &Arc<State>, handle: Arc<ForwarderHandle>) -> Value {
        use goodfetch_engine::PeerExtensionHandler;
        use goodfetch_protocol::group::LeadEpoch;

        use crate::coordinator::handoff::ForwardStatusHandler;

        let run = handle.source_run_id.clone();
        state.active_forwarders.lock().insert(run.clone(), handle);
        ForwardStatusHandler(Arc::clone(state))
            .handle("lead".to_owned(), LeadEpoch::new(1), json!({"run_id":run}))
            .await
            .unwrap()
    }

    #[rstest::rstest]
    #[case::no_owner(false, ForwardingIncompleteReason::NoLiveOwner, 3, &["beta.test", "gamma.test"])]
    #[case::no_names(false, ForwardingIncompleteReason::NoLiveOwner, 3, &[])]
    #[case::overflow(
        true,
        ForwardingIncompleteReason::OverflowInboxFull,
        4226,
        &["beta.test", "delta.test", "epsilon.test", "gamma.test"]
    )]
    #[tokio::test(start_paused = true)]
    async fn terminal_report_includes_links_admitted_during_owner_resolution(
        #[case] overflow: bool,
        #[case] reason: ForwardingIncompleteReason,
        #[case] count: u64,
        #[case] domains: &[&str],
    ) {
        use crate::store::load_record;

        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let mut target = stopping_target(&env);
        if domains.is_empty() {
            target.durability.report_domain_bytes = 0;
        }
        let (store_owner, store) = inline_store(&env);
        let state = Arc::new(State::new(CrawlRuntime::default()));
        let original = register_stopping_crawl(&target, &store, &state).await;
        let reports = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&reports);
        let producer = Arc::new(Mutex::new(None::<Arc<LivePartitionRouter>>));
        let queued = Arc::clone(&producer);
        let peer = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |method, _| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                Err(CallError::new(
                    &RUN_NOT_FOUND,
                    "partition 1 ended",
                    &json!({}),
                ))
            },
            move |method, payload| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    // The worker is awaiting this reply, so none of these links
                    // can enter the outbox before the terminal response.
                    let router = queued.lock().take().unwrap();
                    if overflow {
                        for _ in 0..128 {
                            router.forward(forwarded_items(1, "gamma.test", 1));
                        }
                        router.forward(forwarded_items(1, "delta.test", 1));
                        router.forward(forwarded_items(4096, "epsilon.test", 1));
                    } else {
                        router.forward(forwarded_items(2, "gamma.test", 1));
                    }
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: None,
                        owner: None,
                        reason: Some(ResolveForwardOwnerReason::NoLiveOwner),
                    })
                    .unwrap());
                }
                assert_eq!(method, PEER_REPORT_INCOMPLETE_FORWARD);
                received.lock().push(payload.clone());
                Ok(json!({ "ok": true }))
            },
            |_, _| unreachable!("forwarding uses only peer extensions"),
        ));
        let prepared = prepare_forwarder(
            target,
            Arc::clone(&state),
            peer,
            (*owner).clone(),
            Clock::paused(std::time::SystemTime::UNIX_EPOCH),
        );
        let handle = Arc::clone(prepared.handle());
        *producer.lock() = Some(Arc::clone(prepared.router()));
        prepared
            .router()
            .forward(forwarded_items(1, "beta.test", 1));
        prepared.spawn(None);
        owner.wait().await;
        let persisted = load_record(&store, &original.crawl_id)
            .await
            .unwrap()
            .unwrap();
        store_owner.stop().await;

        assert_eq!(handle.pending_count(), 0);
        let failure = handle.status().incomplete.unwrap();
        assert_eq!(failure.reason, reason);
        assert_eq!(failure.undelivered_count, count);
        assert_eq!(failure.domains, domains);
        assert_eq!(
            persisted.incomplete_forwards,
            std::slice::from_ref(&failure)
        );
        if domains.is_empty() {
            let reply = crate::coordinator::handoff_tests::report_from_store(
                &env,
                &persisted,
                || Ok(json!({"pending":0})),
                None,
            )
            .await;
            let result = &reply["result"];
            assert_eq!(result["error"]["details"]["domains"], json!([]));
            assert_eq!(result["error"]["details"]["domains_truncated"], true);
            assert_eq!(result["completeness_reasons"][0]["count"], 3);
            assert!(!result.to_string().contains("beta.test"), "{reply}");
            assert!(!result.to_string().contains("gamma.test"), "{reply}");
        }
        let reports = reports.lock();
        assert_eq!(reports.len(), 1);
        let report: ReportIncompleteForwardRequest =
            serde_json::from_value(reports[0].clone()).unwrap();
        assert_eq!(report.crawl_id, original.crawl_id);
        assert_eq!(report.record, failure);
    }

    #[tokio::test]
    async fn outbox_sqlite_runs_on_blocking_threads_without_stalling_async_worker() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let other = locked_outbox(&env);

        let release_lock = Arc::new(Mutex::new(false));
        let release_for_thread = Arc::clone(&release_lock);
        let timed_out = Arc::new(Mutex::new(false));
        let timed_out_for_thread = Arc::clone(&timed_out);
        let holder = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while !*release_for_thread.lock() {
                if start.elapsed() >= Duration::from_millis(400) {
                    *timed_out_for_thread.lock() = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            other.execute_batch("COMMIT").unwrap();
        });

        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-blocking-p0"),
                slot(1, "part-1", "fwd-blocking-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let starter: TaskStarter = (**owner).clone();
        let (tx, rx) = mpsc::channel(4);
        let (handle, cancel_rx) = test_handle();
        let peer = ack_all_peer();
        let task = test_task(
            ForwarderTarget {
                crawl_id: RunId::parse("fwd-blocking").unwrap(),
                local_partition: 0,
                local_run_id: RunId::parse("fwd-blocking-p0").unwrap(),
                map: Arc::new(RwLock::new(Arc::new(map))),
                domain_keys: Arc::new(DomainKeys::default()),
                run_folder: Some(env.folder().to_path_buf()),
                durability: ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_FULL, 0),
                delivery_deadline: Duration::from_secs(2),
            },
            peer,
            starter.clone(),
            Arc::clone(&handle),
        );
        starter.spawn(run_forwarder_task(task, rx, cancel_rx, None));

        // Let the forwarder task enter `recover_pending` (`sqlite_wal::enter`),
        // then prove the single-threaded Tokio worker can still drive timers
        // and release the SQLite lock before the 400ms stall timeout.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        *release_lock.lock() = true;

        tx.send(forwarded_items(1, "beta.test", 1)).await.unwrap();
        drop(tx);
        owner.stop().await;
        holder.join().unwrap();

        assert!(
            !*timed_out.lock(),
            "async Tokio worker was blocked by forward outbox SQLite I/O"
        );
    }

    fn ack_all_peer() -> Arc<dyn GroupPeer> {
        Arc::new(ScriptedPeer::new(
            "part-0",
            |_, payload| {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 1,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ))
    }

    async fn run_custom_drain(
        target: &ForwarderTarget,
        (outbox, rx, stop_rx): (
            &mut ForwardOutbox,
            &mut mpsc::Receiver<Vec<ForwardedItem>>,
            &mut watch::Receiver<ForwarderStop>,
        ),
        peer: &Arc<dyn GroupPeer>,
        clock: &Clock,
        owner: &Arc<TaskOwner>,
        handle: &Arc<ForwarderHandle>,
    ) -> DrainOutcome {
        let store_env = TestEnv::new();
        let (store_owner, store) = inline_store(&store_env);
        let state = Arc::new(State::new(CrawlRuntime::default()));
        state.bind_store(store);
        // A refreshed map reaches the drain through this handle.
        state
            .registry
            .write()
            .live_maps
            .insert(target.crawl_id.clone(), Arc::clone(&target.map));
        let starter: TaskStarter = (**owner).clone();
        let mut ctx = ForwarderDrainContext {
            target,
            state: &state,
            runtime: &state.runtime,
            peer,
            clock,
            starter: &starter,
            handle,
            stop_rx,
        };
        let outcome = drain_outbound_windows(outbox, rx, &mut ctx).await;
        store_owner.stop().await;
        outcome
    }

    async fn assert_spill_overflow_fails_closed(
        crawl_id: &str,
        local_run_id: &str,
        run_folder: Option<PathBuf>,
        map: &PartitionMap,
        peer: &Arc<dyn GroupPeer>,
    ) {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let off_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_OFF, MEMORY_BUDGET);
        let target = ForwarderTarget {
            crawl_id: RunId::parse(crawl_id).unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse(local_run_id).unwrap(),
            map: Arc::new(RwLock::new(Arc::new(map.clone()))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder,
            durability: off_policy,
            delivery_deadline: Duration::from_secs(2),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            off_policy,
            owner.blocking_threads(),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let (handle, mut cancel_rx) = test_handle();
        let items = forwarded_items(4097, "beta.test", 1);
        assert!(handle.try_begin_enqueue(&items));
        tx.send(items).await.unwrap();

        let clock = Clock::system();
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            run_custom_drain(
                &target,
                (&mut outbox, &mut rx, &mut cancel_rx),
                peer,
                &clock,
                &owner,
                &handle,
            ),
        )
        .await
        .expect("spill failure must fail closed without livelock");
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::TerminalIncomplete);
        assert_eq!(outbox.spilled_count, 0);
        let err = handle
            .status()
            .incomplete
            .expect("terminal incomplete error");
        assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(err.undelivered_count, 4097);
        assert_eq!(err.domains, vec!["beta.test".to_owned()]);
    }

    #[tokio::test]
    async fn failed_spill_during_handoff_keeps_the_durable_local_link_recoverable() {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let target = stopping_target(&env);
        let mut map = (**target.map.read()).clone();
        map.slots.push(slot(2, "part-2", "stop-p2"));
        map.domain_overrides.insert("alpha.test".to_owned(), 1);
        map.domain_overrides.insert("gamma.test".to_owned(), 2);
        let mut outbox = ForwardOutbox::new(
            Some(env.folder()),
            target.durability,
            owner.blocking_threads(),
        );
        outbox
            .flush_for_replacement(forwarded_items(1, "alpha.test", 1))
            .await
            .unwrap();
        assert_eq!(outbox.refill_from_spill(&map, 0).await.unwrap(), []);
        let mut fresh = forwarded_items(4095, "beta.test", 1);
        fresh.extend(forwarded_items(2, "gamma.test", 2));
        assert_eq!(outbox.enqueue(fresh, &map, 0).await.unwrap(), []);
        edit_outbox(
            &env,
            &owner,
            "CREATE TRIGGER refuse_spill BEFORE INSERT ON pending_forwards
            BEGIN SELECT RAISE(ABORT, 'spill refused'); END;",
        )
        .await;
        map.map_epoch += 1;
        map.domain_overrides.insert("alpha.test".to_owned(), 0);
        map.domain_overrides.insert("gamma.test".to_owned(), 1);

        let failure = outbox.reclassify_all(&map, 0).await.unwrap_err();

        assert_eq!(failure.dropped_count, 1);
        assert_eq!(
            failure.dropped_domains.keys,
            BTreeSet::from(["gamma.test".to_owned()])
        );
        assert_eq!(outbox.total_unacked_count(), 4097);
        assert_eq!(recoverable_links(&env, &owner).await, 1);
        owner.stop().await;
    }

    /// Under `durability: off`, `reclassify_all` overflowing a target's 4096
    /// `CreditWindow` must persist the overflow to SQLite and deliver every
    /// link rather than dropping them and livelocking.
    #[tokio::test]
    async fn reclassify_all_under_durability_off_spills_overflow_without_dropping() {
        let env = TestEnv::new();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-reclass-p0"),
                slot(1, "part-1", "fwd-reclass-p1"),
                slot(2, "part-2", "fwd-reclass-p2"),
            ],
        );
        map_e1.domain_overrides.insert("alpha.test".to_owned(), 1);
        map_e1.domain_overrides.insert("beta.test".to_owned(), 2);

        let mut map_e2 = map_e1.clone();
        map_e2.map_epoch = 2;
        map_e2.domain_overrides.insert("alpha.test".to_owned(), 2);
        map_e2.domain_overrides.insert("beta.test".to_owned(), 2);

        let map_handle = Arc::new(RwLock::new(Arc::new(map_e1.clone())));
        let map_for_peer = Arc::clone(&map_handle);
        let map_e2_for_peer = map_e2.clone();
        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let bumped = Arc::new(Mutex::new(false));
        let bumped_peer = Arc::clone(&bumped);

        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |_, payload| {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                {
                    let mut flag = bumped_peer.lock();
                    if !*flag && req.target_partition == 1 {
                        *flag = true;
                        *map_for_peer.write() = Arc::new(map_e2_for_peer.clone());
                        return Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            "simulated handoff bump before ack",
                        ));
                    }
                }
                delivered_peer
                    .lock()
                    .extend(req.links.iter().map(|l| l.url.clone()));
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: map_for_peer.read().map_epoch,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let off_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_OFF, MEMORY_BUDGET);
        let target = ForwarderTarget {
            crawl_id: RunId::parse("fwd-reclass").unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse("fwd-reclass-p0").unwrap(),
            map: Arc::clone(&map_handle),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: off_policy,
            delivery_deadline: Duration::from_secs(2),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            off_policy,
            owner.blocking_threads(),
        );
        let mut initial = forwarded_items(3000, "alpha.test", 1);
        initial.extend(forwarded_items(2000, "beta.test", 2));
        let (handle, mut cancel_rx) = test_handle();
        assert!(handle.try_begin_enqueue(&initial));
        let local = outbox.enqueue(initial, &map_e1, 0).await.unwrap();
        assert_eq!(local.len(), 0);
        assert!(!env.folder().join(FORWARD_OUTBOX_FILE).exists());

        let (_tx, mut rx) = mpsc::channel(8);
        let clock = Clock::system();
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            run_custom_drain(
                &target,
                (&mut outbox, &mut rx, &mut cancel_rx),
                &peer,
                &clock,
                &owner,
                &handle,
            ),
        )
        .await
        .expect("reclassify_all overflow must not livelock");
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(delivered.lock().len(), 5000);
        assert_eq!(outbox.total_unacked_count(), 0);
        assert_eq!(handle.pending_count(), 0);
    }

    /// Under `durability: off`, `restore_local_unadmitted` overflowing the
    /// 4096 `CreditWindow` must persist overflow links to SQLite so live-owner
    /// refresh delivers every single link without loss or livelock.
    #[tokio::test]
    async fn restore_local_unadmitted_under_durability_off_spills_overflow_without_dropping() {
        let env = TestEnv::new();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-restore-p0"),
                slot(1, "part-1", "fwd-restore-p1"),
            ],
        );
        map_e1.domain_overrides.insert("local.test".to_owned(), 0);
        let mut map_e2 = map_e1.clone();
        map_e2.map_epoch = 2;
        map_e2.domain_overrides.insert("local.test".to_owned(), 1);
        let map_e2_for_lead = map_e2.clone();

        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |_, payload| {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                assert_eq!(req.target_partition, 1);
                delivered_peer
                    .lock()
                    .extend(req.links.iter().map(|l| l.url.clone()));
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 2,
                })
                .unwrap())
            },
            move |method, _| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: Some(map_e2_for_lead.clone()),
                        owner: map_e2_for_lead.slot(1).cloned(),
                        reason: None,
                    })
                    .unwrap());
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let off_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_OFF, MEMORY_BUDGET);
        let target = ForwarderTarget {
            crawl_id: RunId::parse("fwd-restore").unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse("fwd-restore-p0").unwrap(),
            map: Arc::new(RwLock::new(Arc::new(map_e1.clone()))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: off_policy,
            delivery_deadline: Duration::from_secs(2),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            off_policy,
            owner.blocking_threads(),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let (handle, mut cancel_rx) = test_handle();
        let items = forwarded_items(4200, "local.test", 0);
        assert!(handle.try_begin_enqueue(&items));
        tx.send(items).await.unwrap();

        let clock = Clock::system();
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            run_custom_drain(
                &target,
                (&mut outbox, &mut rx, &mut cancel_rx),
                &peer,
                &clock,
                &owner,
                &handle,
            ),
        )
        .await
        .expect("restore_local_unadmitted overflow must not livelock");
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(delivered.lock().len(), 4200);
        assert_eq!(outbox.total_unacked_count(), 0);
        assert_eq!(handle.pending_count(), 0);
    }

    /// When `CreditWindow(4096)` overflows and no spill store is available or
    /// SQLite write fails, `ForwardOutbox` must NOT bump `spilled_count` and
    /// must fail closed immediately with `partition_forward_incomplete` instead
    /// of silently dropping links or livelocking.
    #[tokio::test]
    async fn spill_overflow_without_store_or_write_error_fails_closed_without_livelock() {
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-spill-fail-p0"),
                slot(1, "part-1", "fwd-spill-fail-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        let peer = ack_all_peer();

        assert_spill_overflow_fails_closed("fwd-no-store", "fwd-no-store-p0", None, &map, &peer)
            .await;

        let env = TestEnv::new();
        std::fs::create_dir_all(env.folder().join(FORWARD_OUTBOX_FILE)).unwrap();
        assert_spill_overflow_fails_closed(
            "fwd-bad-store",
            "fwd-bad-store-p0",
            Some(env.folder().to_path_buf()),
            &map,
            &peer,
        )
        .await;
    }

    /// A healthy target acknowledging batches must NEVER reset another stalled
    /// target's delivery deadline (`stall_deadlines` is per target).
    #[tokio::test(start_paused = true)]
    async fn healthy_target_acks_do_not_starve_stalled_target_deadline() {
        let env = TestEnv::new();
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-per-target-p0"),
                slot(1, "part-1", "fwd-per-target-p1"),
                slot(2, "part-2", "fwd-per-target-p2"),
            ],
        );
        map.domain_overrides.insert("alpha.test".to_owned(), 1);
        map.domain_overrides.insert("beta.test".to_owned(), 2);

        let alpha_acked = Arc::new(Mutex::new(0_usize));
        let alpha_acked_peer = Arc::clone(&alpha_acked);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |_, payload| {
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                if req.target_partition == 1 {
                    *alpha_acked_peer.lock() += req.links.len();
                    return Ok(serde_json::to_value(ForwardLinksResponse {
                        accepted: req.links.len(),
                        rerouted: 0,
                        credits_granted: u32::try_from(req.links.len()).unwrap(),
                        current_map_epoch: 1,
                    })
                    .unwrap());
                }
                Err(CallError::protocol(
                    ProtocolFailure::InternalError,
                    "partition 2 stalled",
                ))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let start = clock.now();
        let policy = ForwardDurabilityPolicy::default();
        let target = ForwarderTarget {
            crawl_id: RunId::parse("fwd-per-target").unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse("fwd-per-target-p0").unwrap(),
            map: Arc::new(RwLock::new(Arc::new(map.clone()))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: policy,
            delivery_deadline: Duration::from_millis(500),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            policy,
            owner.blocking_threads(),
        );
        let mut initial = forwarded_items(128, "alpha.test", 1);
        initial.extend(forwarded_items(5, "beta.test", 2));
        let (handle, mut cancel_rx) = test_handle();
        assert!(handle.try_begin_enqueue(&initial));
        let local = outbox.enqueue(initial, &map, 0).await.unwrap();
        assert_eq!(local.len(), 0);

        let (tx, mut rx) = mpsc::channel(32);
        let feeder_handle = Arc::clone(&handle);
        let feeder_clock = clock;
        owner.spawn(async move {
            for _ in 0..15_u32 {
                feeder_clock.sleep(Duration::from_millis(100)).await;
                let batch = forwarded_items(10, "alpha.test", 1);
                if !feeder_handle.try_begin_enqueue(&batch) || tx.send(batch).await.is_err() {
                    break;
                }
            }
        });

        let outcome = run_custom_drain(
            &target,
            (&mut outbox, &mut rx, &mut cancel_rx),
            &peer,
            &clock,
            &owner,
            &handle,
        )
        .await;
        let elapsed = clock.now().saturating_duration_since(start);
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::TerminalIncomplete);
        assert!(elapsed < Duration::from_millis(700), "elapsed: {elapsed:?}");
        assert!(*alpha_acked.lock() >= 158);
        let err = handle.status().incomplete.expect("deadline_exceeded error");
        assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(err.reason, ForwardingIncompleteReason::DeadlineExceeded);
        assert!(err.domains.contains(&"beta.test".to_owned()));
    }

    /// Regression for #4478 (Disprove #208 #1): when `partition.resolve_owner`
    /// returns `owner: None` (`handoff_unavailable`), the forwarder must NOT
    /// adopt `resp.map` or forward links to the unready target; once a later
    /// retry returns `owner: Some(slot)`, it adopts the map and drains cleanly.
    #[tokio::test(start_paused = true)]
    async fn resolve_owner_unavailable_does_not_adopt_map_or_forward_until_ready() {
        let env = TestEnv::new();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-unavail-p0"),
                slot(1, "part-1", "fwd-unavail-p1"),
                slot(2, "part-2", "fwd-unavail-p2"),
            ],
        );
        map_e1.domain_overrides.insert("beta.test".to_owned(), 1);
        let mut map_e2 = map_e1.clone();
        map_e2.map_epoch = 2;
        map_e2.domain_overrides.insert("beta.test".to_owned(), 2);

        let resolve_calls = Arc::new(Mutex::new(0_u32));
        let p2_received_before_ready = Arc::new(Mutex::new(0_usize));
        let p2_received_total = Arc::new(Mutex::new(0_usize));
        let peer = unavailable_then_ready_peer(
            map_e2,
            slot(2, "part-2", "fwd-unavail-p2"),
            Arc::clone(&resolve_calls),
            Arc::clone(&p2_received_before_ready),
            Arc::clone(&p2_received_total),
        );

        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let policy = ForwardDurabilityPolicy::default();
        let target = ForwarderTarget {
            crawl_id: RunId::parse("fwd-unavail").unwrap(),
            local_partition: 0,
            local_run_id: RunId::parse("fwd-unavail-p0").unwrap(),
            map: Arc::new(RwLock::new(Arc::new(map_e1.clone()))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: policy,
            delivery_deadline: Duration::from_secs(5),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            policy,
            owner.blocking_threads(),
        );
        let (handle, mut cancel_rx) = test_handle();
        let items = forwarded_items(4, "beta.test", 1);
        assert!(handle.try_begin_enqueue(&items));
        let local = outbox.enqueue(items, &map_e1, 0).await.unwrap();
        assert_eq!(local.len(), 0);
        let (_tx, mut rx) = mpsc::channel(4);

        let outcome = run_custom_drain(
            &target,
            (&mut outbox, &mut rx, &mut cancel_rx),
            &peer,
            &clock,
            &owner,
            &handle,
        )
        .await;
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::Drained);
        assert_eq!(
            *p2_received_before_ready.lock(),
            0,
            "forwarder must NOT adopt resp.map or forward to p2 while owner is None"
        );
        assert_eq!(*resolve_calls.lock(), 2);
        assert_eq!(*p2_received_total.lock(), 4);
    }

    fn unavailable_then_ready_peer(
        map_e2: PartitionMap,
        p2_slot: PartitionSlot,
        resolve_calls: Arc<Mutex<u32>>,
        p2_before: Arc<Mutex<usize>>,
        p2_total: Arc<Mutex<usize>>,
    ) -> Arc<dyn GroupPeer> {
        let resolve_calls_mem = Arc::clone(&resolve_calls);
        Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |method, payload| {
                if method == PEER_FORWARD_LINKS {
                    let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                    if req.target_partition == 1 {
                        return Err(CallError::new(
                            &RUN_NOT_FOUND,
                            "Partition Run `fwd-unavail-p1` is not live",
                            &goodfetch_protocol::run::RunDetails {
                                run_id: RunId::parse("fwd-unavail-p1").unwrap(),
                                path: None,
                            },
                        ));
                    }
                    if req.target_partition == 2 {
                        if *resolve_calls_mem.lock() < 2 {
                            *p2_before.lock() += req.links.len();
                        }
                        *p2_total.lock() += req.links.len();
                        return Ok(serde_json::to_value(ForwardLinksResponse {
                            accepted: req.links.len(),
                            rerouted: 0,
                            credits_granted: u32::try_from(req.links.len()).unwrap(),
                            current_map_epoch: 2,
                        })
                        .unwrap());
                    }
                }
                Ok(json!({ "ok": true }))
            },
            move |method, _| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    let mut calls = resolve_calls.lock();
                    *calls += 1;
                    let (owner, reason) = if *calls == 1 {
                        (None, Some(ResolveForwardOwnerReason::HandoffUnavailable))
                    } else {
                        (Some(p2_slot.clone()), None)
                    };
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: Some(map_e2.clone()),
                        owner,
                        reason,
                    })
                    .unwrap());
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ))
    }

    /// Regression for #4478 (Disprove R2 #1): under durable policy
    /// (`persist_pending = true`), enqueuing a locally owned item writes its
    /// row to SQLite `pending_forwards`. Its `seq` MUST be inserted into
    /// `loaded_seqs` so an immediate `refill_from_spill` (as in
    /// `absorb_ready_channels` before `mark_local_admitted`) never re-reads
    /// the local row, never decrements `spilled_count` (stranding an earlier
    /// spilled remote row in SQLite), and never duplicates the local item to
    /// double-decrement `ForwarderHandle::pending_count()`.
    #[tokio::test]
    async fn durable_local_enqueue_tracks_loaded_seqs_without_stranding_spilled_remote() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-local-seq-p0"),
                slot(1, "part-1", "fwd-local-seq-p1"),
            ],
        );
        map.domain_overrides.insert("remote.test".to_owned(), 1);
        map.domain_overrides.insert("local.test".to_owned(), 0);

        let policy = ForwardDurabilityPolicy::default();
        let mut outbox = ForwardOutbox::new(Some(env.home()), policy, owner.blocking_threads());
        outbox.recover_pending().await.unwrap();
        let initial_local = outbox.refill_from_spill(&map, 0).await.unwrap();
        assert_eq!(initial_local.len(), 0);

        // Fill target 1's CreditWindow (`MAX_PENDING_LINKS`) + 1 spilled remote item.
        let remote_count = crate::forwarding::MAX_PENDING_LINKS + 1;
        let remote_items = forwarded_items(remote_count, "remote.test", 1);
        let remote_local = outbox.enqueue(remote_items, &map, 0).await.unwrap();
        assert_eq!(remote_local.len(), 0);
        assert!(
            outbox.has_spilled(),
            "overflowing remote item past MAX_PENDING_LINKS must spill to SQLite"
        );
        assert_eq!(outbox.total_unacked_count(), remote_count);

        // Enqueue 1 locally owned item while the spilled remote row sits in SQLite,
        // then immediately call `refill_from_spill` BEFORE `mark_local_admitted`,
        // matching `absorb_ready_channels`.
        let local_batch = forwarded_items(1, "local.test", 0);
        let local_from_enqueue = outbox.enqueue(local_batch, &map, 0).await.unwrap();
        assert_eq!(local_from_enqueue.len(), 1);

        let dup_from_refill = outbox.refill_from_spill(&map, 0).await.unwrap();
        assert_eq!(
            dup_from_refill.len(),
            0,
            "refill_from_spill must NOT re-read non-spilled local row before mark_local_admitted"
        );
        assert!(
            outbox.has_spilled(),
            "spilled remote item must NOT be stranded by decrementing spilled_count for a local row"
        );
        assert_eq!(outbox.total_unacked_count(), remote_count);

        // Admit the local item, then drain every remote batch and verify all
        // `remote_count` remote URLs (including the spilled row) are delivered.
        let local_seqs: Vec<u64> = local_from_enqueue.iter().map(|(seq, _)| *seq).collect();
        outbox.mark_local_admitted(&local_seqs).await.unwrap();

        let mut delivered_urls = BTreeSet::new();
        while outbox.has_unacked() {
            let refilled_local = outbox.refill_from_spill(&map, 0).await.unwrap();
            assert_eq!(refilled_local.len(), 0);
            if let Some((_seqs, batch)) = outbox.take_batch(1) {
                let n = u32::try_from(batch.len()).unwrap();
                for link in batch {
                    delivered_urls.insert(link.url);
                }
                let acked = outbox.acknowledge_batch(1, n).await.unwrap();
                assert_eq!(acked, usize::try_from(n).unwrap());
            } else {
                panic!(
                    "outbox still has_unacked()={} but take_batch(1) returned None",
                    outbox.total_unacked_count()
                );
            }
        }
        assert_eq!(
            delivered_urls.len(),
            remote_count,
            "all {remote_count} remote links (including the spilled row) must be delivered"
        );

        // Also verify `absorb_ready_channels` + `handle.pending_count()` stays exact:
        // enqueue `remote_count` remote + 1 local through handle/rx, check pending_count
        // after local admission equals `remote_count` (not double-decremented).
        let (handle, _cancel_rx) = idle_forwarder(
            RunId::parse("fwd-local-seq").unwrap(),
            RunId::parse("fwd-local-seq-p0").unwrap(),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let r_items = forwarded_items(remote_count, "remote.test", 1);
        assert!(handle.try_begin_enqueue(&r_items));
        tx.send(r_items).await.unwrap();
        let l_items = forwarded_items(1, "local.test", 0);
        assert!(handle.try_begin_enqueue(&l_items));
        tx.send(l_items).await.unwrap();

        let local_absorbed = absorb_ready_channels(&mut outbox, &mut rx, &map, 0, &handle)
            .await
            .unwrap();
        assert_eq!(
            local_absorbed.len(),
            1,
            "absorb_ready_channels must return each local item exactly once"
        );
        let seqs: Vec<u64> = local_absorbed.iter().map(|(seq, _)| *seq).collect();
        outbox.mark_local_admitted(&seqs).await.unwrap();
        handle.note_resolved(seqs.len());
        assert_eq!(
            handle.pending_count(),
            remote_count,
            "pending_count must stay {remote_count} (not double-decremented by duplicate local item)"
        );
        assert!(outbox.has_spilled());

        owner.stop().await;
    }

    /// Regression for #4478 (Disprove R2 #2a): closing the outbound channel
    /// while `overflow_inbox` still holds buffered links must drain and deliver
    /// every buffered link before the forwarder task exits.
    #[tokio::test]
    async fn overflow_inbox_drains_when_channel_closes() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-overflow-close-p0"),
                slot(1, "part-1", "fwd-overflow-close-p1"),
            ],
        );
        map.domain_overrides.insert("alpha.test".to_owned(), 1);
        map.domain_overrides.insert("beta.test".to_owned(), 1);

        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |method, payload| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                delivered_peer
                    .lock()
                    .extend(req.links.iter().map(|l| l.url.clone()));
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 1,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let crawl_id = RunId::parse("fwd-overflow-close").unwrap();
        let local_run_id = RunId::parse("fwd-overflow-close-p0").unwrap();
        let map_handle = Arc::new(RwLock::new(Arc::new(map)));
        let (tx, mut rx) = mpsc::channel(1);
        let (handle, cancel_rx) = idle_forwarder(crawl_id.clone(), local_run_id.clone());
        let router = LivePartitionRouter {
            local_partition: 0,
            member_name: "part-0".to_owned(),
            map: Arc::clone(&map_handle),
            domain_keys: Arc::new(DomainKeys::default()),
            outbound: tx,
            handle: Arc::clone(&handle),
            active_fetches: Mutex::new(BTreeMap::new()),
        };

        // Fill the 1-slot channel, then overflow 3 links into `overflow_inbox`.
        router.forward(forwarded_items(1, "alpha.test", 1));
        router.forward(forwarded_items(3, "beta.test", 1));
        // Simulate `rx` already drained and `overflow_notify` permit already
        // consumed before the sender closes.
        let drained = rx.try_recv().expect("1-slot channel holds alpha item");
        handle.note_resolved(drained.len());
        handle.overflow_notify.notified().await;
        drop(router);

        let task = test_task(
            ForwarderTarget {
                crawl_id,
                local_partition: 0,
                local_run_id,
                map: map_handle,
                domain_keys: Arc::new(DomainKeys::default()),
                run_folder: Some(env.folder().to_path_buf()),
                durability: ForwardDurabilityPolicy::default(),
                delivery_deadline: Duration::from_secs(2),
            },
            peer,
            (**owner).clone(),
            Arc::clone(&handle),
        );
        run_forwarder_task(task, rx, cancel_rx, None).await;
        owner.stop().await;

        assert_eq!(
            delivered.lock().len(),
            3,
            "all 3 buffered overflow_inbox links must be delivered before exit"
        );
        assert!(handle.status().incomplete.is_none());
        assert_eq!(handle.pending_count(), 0);
    }

    /// Regression for #4478 (Disprove R2 #2b): `run_forwarder_task` must add
    /// `recovered_total` to `queued_items` rather than overwriting concurrent
    /// `LivePartitionRouter::forward` increments made before `start_forwarding`
    /// finished.
    #[tokio::test]
    async fn recovery_adds_to_concurrent_router_pending_count() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-recover-count-p0"),
                slot(1, "part-1", "fwd-recover-count-p1"),
                slot(2, "part-2", "fwd-recover-count-p2"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        map.domain_overrides.insert("gamma.test".to_owned(), 2);

        // Seed 2 persisted links for target 1 into `forward-outbox.sqlite`.
        let policy = ForwardDurabilityPolicy::default();
        {
            let mut seed_outbox =
                ForwardOutbox::new(Some(env.folder()), policy, owner.blocking_threads());
            let local = seed_outbox
                .enqueue(forwarded_items(2, "beta.test", 1), &map, 0)
                .await
                .unwrap();
            assert_eq!(local.len(), 0);
        }

        let crawl_id = RunId::parse("fwd-recover-count").unwrap();
        let local_run_id = RunId::parse("fwd-recover-count-p0").unwrap();
        let map_handle = Arc::new(RwLock::new(Arc::new(map)));
        let (tx, rx) = mpsc::channel(8);
        let (handle, cancel_rx) = idle_forwarder(crawl_id.clone(), local_run_id.clone());
        let router = LivePartitionRouter {
            local_partition: 0,
            member_name: "part-0".to_owned(),
            map: Arc::clone(&map_handle),
            domain_keys: Arc::new(DomainKeys::default()),
            outbound: tx,
            handle: Arc::clone(&handle),
            active_fetches: Mutex::new(BTreeMap::new()),
        };

        // Simulate a discovery before `start_forwarding` recovers the outbox.
        router.forward(forwarded_items(1, "gamma.test", 2));
        assert_eq!(handle.pending_count(), 1);
        drop(router);

        let pending_during_target2 = Arc::new(Mutex::new(None::<usize>));
        let pending_during_target2_peer = Arc::clone(&pending_during_target2);
        let handle_peer = Arc::clone(&handle);
        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let delivered_peer = Arc::clone(&delivered);
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::new(
            "part-0",
            move |method, payload| {
                assert_eq!(method, PEER_FORWARD_LINKS);
                let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                if req.target_partition == 2 {
                    *pending_during_target2_peer.lock() = Some(handle_peer.pending_count());
                }
                delivered_peer
                    .lock()
                    .extend(req.links.iter().map(|l| l.url.clone()));
                Ok(serde_json::to_value(ForwardLinksResponse {
                    accepted: req.links.len(),
                    rerouted: 0,
                    credits_granted: u32::try_from(req.links.len()).unwrap(),
                    current_map_epoch: 1,
                })
                .unwrap())
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let task = test_task(
            ForwarderTarget {
                crawl_id,
                local_partition: 0,
                local_run_id,
                map: map_handle,
                domain_keys: Arc::new(DomainKeys::default()),
                run_folder: Some(env.folder().to_path_buf()),
                durability: policy,
                delivery_deadline: Duration::from_secs(2),
            },
            peer,
            (**owner).clone(),
            Arc::clone(&handle),
        );
        run_forwarder_task(task, rx, cancel_rx, None).await;
        owner.stop().await;

        assert_eq!(delivered.lock().len(), 3);
        assert_eq!(
            *pending_during_target2.lock(),
            Some(1),
            "pending_count must still reflect the 1 unacked concurrent link after 2 recovered links ack"
        );
        assert_eq!(handle.pending_count(), 0);
    }

    /// Regression for #4478 (Disprove R2 #2c): when local admission fails with
    /// `LocalEnded` and Lead returns `owner: Some(local_slot)` with unchanged
    /// `map_epoch`, `handle_local_items` must treat it as retryable stall with
    /// backoff and deadline rather than returning `Progressed` and 0-sleep spinning.
    #[tokio::test(start_paused = true)]
    async fn local_ended_same_epoch_owner_refresh_stalls_until_deadline() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let clock = Clock::paused(std::time::SystemTime::UNIX_EPOCH);
        let start = clock.now();
        let mut map_e1 = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-local-spin-p0"),
                slot(1, "part-1", "fwd-local-spin-p1"),
            ],
        );
        map_e1.domain_overrides.insert("local.test".to_owned(), 0);

        let resolve_calls = Arc::new(Mutex::new(0_u32));
        let resolve_calls_peer = Arc::clone(&resolve_calls);
        let map_e1_peer = map_e1.clone();
        let local_slot = slot(0, "part-0", "fwd-local-spin-p0");
        let peer: Arc<dyn GroupPeer> = Arc::new(ScriptedPeer::with_lead(
            "part-0",
            |_, _| Ok(json!({ "ok": true })),
            move |method, _| {
                if method == PEER_RESOLVE_FORWARD_OWNER {
                    let mut calls = resolve_calls_peer.lock();
                    *calls += 1;
                    assert!(
                        *calls <= 15,
                        "LocalEnded with unchanged map_epoch spun without backoff ({} calls)",
                        *calls
                    );
                    return Ok(serde_json::to_value(ResolveForwardOwnerResponse {
                        map: Some(map_e1_peer.clone()),
                        owner: Some(local_slot.clone()),
                        reason: None,
                    })
                    .unwrap());
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ));

        let policy = ForwardDurabilityPolicy::default();
        let crawl_id = RunId::parse("fwd-local-spin").unwrap();
        let local_run_id = RunId::parse("fwd-local-spin-p0").unwrap();
        let target = ForwarderTarget {
            crawl_id: crawl_id.clone(),
            local_partition: 0,
            local_run_id: local_run_id.clone(),
            map: Arc::new(RwLock::new(Arc::new(map_e1.clone()))),
            domain_keys: Arc::new(DomainKeys::default()),
            run_folder: Some(env.folder().to_path_buf()),
            durability: policy,
            delivery_deadline: Duration::from_millis(500),
        };
        let mut outbox = ForwardOutbox::new(
            target.run_folder.as_deref(),
            policy,
            owner.blocking_threads(),
        );
        let (tx, mut rx) = mpsc::channel(4);
        let (handle, mut cancel_rx) = idle_forwarder(crawl_id, local_run_id);
        let items = forwarded_items(1, "local.test", 0);
        assert!(handle.try_begin_enqueue(&items));
        tx.send(items).await.unwrap();

        let outcome = run_custom_drain(
            &target,
            (&mut outbox, &mut rx, &mut cancel_rx),
            &peer,
            &clock,
            &owner,
            &handle,
        )
        .await;
        let elapsed = clock.now().saturating_duration_since(start);
        owner.stop().await;

        assert_eq!(outcome, DrainOutcome::TerminalIncomplete);
        assert!(
            elapsed >= Duration::from_millis(500),
            "elapsed: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_millis(800), "elapsed: {elapsed:?}");
        let calls = *resolve_calls.lock();
        assert!(
            (8..=12).contains(&calls),
            "expected ~10 backoff refreshes across 500ms / 50ms before deadline, got {calls}"
        );
        let err = handle.status().incomplete.expect("deadline_exceeded error");
        assert_eq!(err.code, PARTITION_FORWARD_INCOMPLETE.name);
        assert_eq!(err.reason, ForwardingIncompleteReason::DeadlineExceeded);
        assert!(err.domains.contains(&"local.test".to_owned()));
    }

    fn gated_delivery_peer(
        allow_delivery: Arc<Mutex<bool>>,
        failed_attempts: Arc<Mutex<usize>>,
        delivered: Arc<Mutex<BTreeSet<String>>>,
        incomplete_reports: Arc<Mutex<Vec<Value>>>,
    ) -> Arc<dyn GroupPeer> {
        Arc::new(ScriptedPeer::with_lead(
            "part-0",
            move |method, payload| {
                if method == PEER_FORWARD_LINKS {
                    let req: ForwardLinksRequest = serde_json::from_value(payload.clone()).unwrap();
                    if !*allow_delivery.lock() {
                        *failed_attempts.lock() += 1;
                        return Err(CallError::protocol(
                            ProtocolFailure::InternalError,
                            "target offline before replacement",
                        ));
                    }
                    delivered
                        .lock()
                        .extend(req.links.iter().map(|l| l.url.clone()));
                    return Ok(serde_json::to_value(ForwardLinksResponse {
                        accepted: req.links.len(),
                        rerouted: 0,
                        credits_granted: u32::try_from(req.links.len()).unwrap(),
                        current_map_epoch: 1,
                    })
                    .unwrap());
                }
                Ok(json!({ "ok": true }))
            },
            move |method, payload| {
                if method == PEER_REPORT_INCOMPLETE_FORWARD {
                    incomplete_reports.lock().push(payload.clone());
                }
                Ok(json!({ "ok": true }))
            },
            |_, _| Ok(json!({ "ok": true })),
        ))
    }

    /// Regression for #4478 (Disprove R2 #3): under `durability = off`,
    /// `cancel_for_replacement()` must flush unpersisted in-memory outbox links
    /// AND buffered `overflow_inbox` links to `forward-outbox.sqlite` before
    /// signalling `exit_rx`, and the replacement task must await `exit_rx`,
    /// recover 100% of them, and deliver with zero incomplete reports.
    #[tokio::test]
    async fn replacement_flushes_unpersisted_outbox_and_overflow_before_successor_opens() {
        let env = TestEnv::new();
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let mut map = test_map(
            1,
            vec![
                slot(0, "part-0", "fwd-rep-off-p0"),
                slot(1, "part-1", "fwd-rep-off-p1"),
            ],
        );
        map.domain_overrides.insert("beta.test".to_owned(), 1);
        map.domain_overrides.insert("gamma.test".to_owned(), 1);

        let allow_delivery = Arc::new(Mutex::new(false));
        let failed_attempts = Arc::new(Mutex::new(0_usize));
        let delivered = Arc::new(Mutex::new(BTreeSet::<String>::new()));
        let incomplete_reports = Arc::new(Mutex::new(Vec::<Value>::new()));
        let peer = gated_delivery_peer(
            Arc::clone(&allow_delivery),
            Arc::clone(&failed_attempts),
            Arc::clone(&delivered),
            Arc::clone(&incomplete_reports),
        );

        let crawl_id = RunId::parse("fwd-rep-off").unwrap();
        let local_run_id = RunId::parse("fwd-rep-off-p0").unwrap();
        let map_handle = Arc::new(RwLock::new(Arc::new(map)));
        let off_policy =
            ForwardDurabilityPolicy::from_durability_and_budget(DURABILITY_OFF, MEMORY_BUDGET);
        let mk_task = |handle: &Arc<ForwarderHandle>| {
            test_task(
                ForwarderTarget {
                    crawl_id: crawl_id.clone(),
                    local_partition: 0,
                    local_run_id: local_run_id.clone(),
                    map: Arc::clone(&map_handle),
                    domain_keys: Arc::new(DomainKeys::default()),
                    run_folder: Some(env.folder().to_path_buf()),
                    durability: off_policy,
                    delivery_deadline: Duration::from_secs(5),
                },
                Arc::clone(&peer),
                (**owner).clone(),
                Arc::clone(handle),
            )
        };

        let (tx1, rx1) = mpsc::channel(1);
        let (handle1, stop_rx1) = idle_forwarder(crawl_id.clone(), local_run_id.clone());
        let router1 = LivePartitionRouter {
            local_partition: 0,
            member_name: "part-0".to_owned(),
            map: Arc::clone(&map_handle),
            domain_keys: Arc::new(DomainKeys::default()),
            outbound: tx1,
            handle: Arc::clone(&handle1),
            active_fetches: Mutex::new(BTreeMap::new()),
        };
        owner.spawn(run_forwarder_task(mk_task(&handle1), rx1, stop_rx1, None));

        // Send 2 links under `durability=off` (in-memory only, NOT in SQLite).
        router1.forward(forwarded_items(2, "beta.test", 1));
        tokio::time::timeout(Duration::from_secs(2), async {
            while *failed_attempts.lock() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("task1 must buffer and attempt delivery of beta.test links");

        // Push 2 additional links into `overflow_inbox` right as replacement triggers.
        router1.forward(forwarded_items(1, "gamma.test", 1));
        router1.forward(forwarded_items(2, "gamma.test", 1));
        let exit_rx1 = handle1.cancel_for_replacement();

        // Spawn replacement task immediately with `Some(exit_rx1)` and enable delivery.
        *allow_delivery.lock() = true;
        let (tx2, rx2) = mpsc::channel(4);
        let (handle2, stop_rx2) = idle_forwarder(crawl_id.clone(), local_run_id.clone());
        handle2.mark_recovering();
        owner.spawn(run_forwarder_task(
            mk_task(&handle2),
            rx2,
            stop_rx2,
            Some(exit_rx1),
        ));

        tokio::time::timeout(Duration::from_secs(3), async {
            while delivered.lock().len() < 4 || handle2.pending_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("replacement forwarder must recover and deliver all 4 unique links");

        drop(router1);
        drop(tx2);
        owner.stop().await;

        assert_eq!(delivered.lock().len(), 4);
        assert!(handle1.status().incomplete.is_none());
        assert!(handle2.status().incomplete.is_none());
        assert!(incomplete_reports.lock().is_empty());
    }

    /// Regression for R4c Defect 2: when a waiting Partition's `wait_for_start`
    /// exits with `Some(StopReason)` (e.g., cancelled or aborted before
    /// release), `LivePartitionRouter::wait_for_start` must call
    /// `self.handle.cancel()` BEFORE clearing `admission = None` so both
    /// `stop_tx` and `admission.decision` transition to `Cancelled` before
    /// `admission` clears (eliminating the `blocks_failed_start_removal` TOCTOU).
    #[tokio::test(start_paused = true)]
    async fn wait_for_start_cancels_admission_and_forwarder_before_clearing_admission() {
        use super::super::handoff_tests::{admission_params, with_state_admission_client};
        use crate::coordinator::UnregisterOutcome;
        use crate::store::{FailedStartGuard, PartitionedCrawlRecord};

        with_state_admission_client(|mut client, state, map, _| async move {
            let slot = &map.slots[0];
            let id = &slot.run_id;
            let crawl_id = RunId::parse("binding").unwrap();
            let mut rec = PartitionedCrawlRecord::from_map(crawl_id.clone(), map.clone(), 900);
            rec.start_token = Some("tok-e".to_owned());
            let _ = state.unregister(&crawl_id, None).await.unwrap();
            state
                .commit_registration(rec.clone(), Some("lead".to_owned()), false)
                .await
                .unwrap();

            client.prepare(slot, &map, "tok-e").await;
            let started = client
                .call("crawl.start", admission_params(id, "tok-e"))
                .await;
            assert_eq!(started["result"]["started_as"], "new", "{started}");

            let handle = Arc::clone(
                state
                    .active_forwarders
                    .lock()
                    .get(id)
                    .expect("waiting start forwarder must be attached"),
            );
            let decision_rx = handle
                .state
                .lock()
                .admission
                .as_ref()
                .expect("waiting start admission must be present")
                .decision
                .subscribe();
            let mut stop_rx = handle.stop_tx.subscribe();

            // Aborting the waiting Run wakes `StartAdmission::wait` via
            // `run.stopping()` while `decision` is still `Waiting`, so only
            // calling `self.handle.cancel()` BEFORE clearing `admission = None`
            // transitions `decision` to `Cancelled`.
            let aborted = client
                .call("run.abort", json!({ "run_id": id.as_str() }))
                .await;
            assert!(
                aborted.get("error").is_none(),
                "aborting waiting partition must succeed: {aborted}"
            );
            let _ = stop_rx
                .wait_for(|&stop| stop == ForwarderStop::Cancelled)
                .await;

            assert_eq!(
                *decision_rx.borrow(),
                AdmissionDecision::Cancelled,
                "wait_for_start must call handle.cancel() BEFORE clearing admission = None"
            );
            assert!(
                !handle.blocks_failed_start_removal(Some("tok-e"), state.monotonic_now()),
                "cancelled 0-work forwarder must not block failed-start removal"
            );
            let outcome = state
                .unregister(&crawl_id, Some(&FailedStartGuard::for_record(&rec)))
                .await
                .unwrap();
            assert_eq!(outcome, UnregisterOutcome::Deleted);
        })
        .await;
    }

    #[test]
    fn durability_policy_from_settings_map_matches_nested_and_dotted_keys() {
        let nested = json!({
            "run_state": { "durability": "off", "memory": { "budget": 0 } },
            "crawl": { "forwarding": { "max_report_domain_bytes": 13 } },
        });
        let dotted = json!({
            "run_state.durability": "off",
            "run_state.memory.budget": 0,
            "crawl.forwarding.max_report_domain_bytes": 13,
        });

        let from_nested = ForwardDurabilityPolicy::from_settings_map(nested.as_object().unwrap());
        let from_dotted = ForwardDurabilityPolicy::from_settings_map(dotted.as_object().unwrap());

        assert_eq!(
            from_nested,
            ForwardDurabilityPolicy {
                persist_pending: false,
                sync_writes: false,
                memory_budget_bytes: 0,
                report_domain_bytes: 13,
            }
        );
        assert_eq!(from_dotted, from_nested);
    }
}
