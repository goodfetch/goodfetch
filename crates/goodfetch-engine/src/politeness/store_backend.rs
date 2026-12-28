//! The Politeness store backend (ADRs 0053, 0059, 0060 and 0142): serves
//! `politeness.sharing: shared` across machines through Valkey or Redis.
//!
//! A key only this engine uses is served from memory under a Delegation
//! (`E6.transactions = 0`), whose expiry the actor's heartbeat renews on
//! the server's clock; another engine needing the key recalls it through
//! the same pub/sub channel that wakes waiters, moving the key to shared
//! leased Permits (at most 3 round trips per attempt, within
//! `E6.shared_transactions`) until this engine is alone again. With
//! `politeness.delegation: false`, every Permit goes straight to the store.
//! Active shared Permit leases are renewed in the background while their
//! requests remain in flight.
//!
//! Every engine heartbeats each active key with its longest request timeout
//! and receives its store-computed degraded share (`heartbeat.lua`). When the
//! store becomes unreachable, a Delegation holder keeps serving its delegated
//! key until the Delegation expires, then follows ADR 0053's degraded shares:
//! keeping held Permits until their leases expire, waiting the longest
//! reported request timeout, then admitting within its last granted share
//! scaled by each Run's cap for at most `politeness.degraded_max` (counted on
//! this engine's clock from the moment the last acknowledged heartbeat was
//! sent). Past `politeness.degraded_max`, admission to shared keys stops while
//! Runs stay live and resumable. Reconnection is automatic with exponential
//! backoff and atomically registers all in-flight Permits BEFORE freeing the
//! engine's stale reservation on the store.
//!
//! Transitions are emitted under the `goodfetch::politeness` tracing target
//! for TLA+ trace validation (ADR 0060).
//!
//! Size: one actor module owning the Politeness store's Delegations, shared
//! Permit leases, heartbeats, degraded-share admission, automatic
//! reconnection, and pub/sub wake/recall loop together.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, SystemTime};

use goodfetch_counted_work::{CountedWork, Row};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::coordinator::{
    AskedTakeDispatch, ChangeDecision, ChunkAcquisition, DelegationCoordinator, GiveBackDecision,
    KeyAcquisition, RecallSnapshot, RecordEndingDecision, ReleaseCommit, TakeDecision,
};
use super::store::{
    DelegationAcquire, DelegationHeartbeat, HeartbeatParams, PeekShared, PolitenessStore,
    StoreError, TakeShared, WakeEvent, WakeEvents, WakeSubscriptions,
};
use super::{
    Ending, Hold, KeyState, MAILBOX, Permit, PolitenessError, PolitenessOptions, SharedRule,
    StoreDegradedStatus, Take, Taken, Verdict, Wake, memory,
};
use crate::clock::Clock;
use crate::metrics::Metrics;
use crate::tasks::TaskOwner;

/// How long shared key state (`:state` hash) lives without updates.
const STATE_TTL: Duration = Duration::from_secs(3600);

/// Tracing target for TLA+ degraded-shares model transitions (ADR 0060).
const TRACE_TARGET: &str = "goodfetch::politeness";

/// Handle to the async store actor, held inside [`super::Politeness`].
pub(super) struct StoreBackend {
    mailbox: mpsc::Sender<StoreCommand>,
}

impl StoreBackend {
    /// Starts the store actor on `owner`, opening one multiplexed pub/sub
    /// connection for wakes and recalls (`E6.opens = 0`).
    pub(super) async fn start(
        store: PolitenessStore,
        options: &PolitenessOptions,
        engine: String,
        clock: Clock,
        wakes: broadcast::Sender<Wake>,
        degraded: watch::Sender<StoreDegradedStatus>,
        owner: &TaskOwner,
    ) -> Result<Self, PolitenessError> {
        let store = store.with_work(options.work.clone());
        let (subs, events) = store
            .open_wake_bus()
            .await
            .map_err(|error| store_error(&error))?;
        let (mailbox, commands) = mpsc::channel(MAILBOX);
        // ADR 0053: a heartbeat goes stale no later than a permit's lease expires.
        let heartbeat_ttl = options.store_heartbeat_ttl.min(options.store_permit_lease);
        let actor = StoreActor {
            store,
            subs,
            engine,
            clock,
            work: options.work.clone(),
            delegation_ttl: options.store_delegation_ttl,
            permit_lease: options.store_permit_lease,
            heartbeat_ttl,
            degraded_max: options.store_degraded_max,
            request_timeout: options.store_request_timeout,
            reconnect_initial: options.store_reconnect_initial,
            reconnect_max: options.store_reconnect_max,
            tick_min: options.store_tick_min,
            tick_max: options.store_tick_max,
            wakes,
            degraded,
            metrics: options.metrics.clone(),
            connection: ConnectionState::Connected,
            coordinator: DelegationCoordinator::new(options.wake_grace, options.work.clone()),
            active_leases: BTreeMap::new(),
            degraded_permits: BTreeMap::new(),
            heartbeats: BTreeMap::new(),
            next_shared_id: -1,
            subscribed: HashMap::new(),
            channel_to_key: HashMap::new(),
            waiters: BTreeMap::new(),
            recall_retries: Vec::new(),
        };
        let cancelled = owner.token().clone();
        owner.spawn(actor.run(commands, Some(events), cancelled));
        Ok(Self { mailbox })
    }

    async fn await_answer<T>(
        &self,
        answered: oneshot::Receiver<Result<T, PolitenessError>>,
    ) -> Result<T, PolitenessError> {
        tokio::select! {
            biased;
            res = answered => res.map_err(|_| PolitenessError::Closed)?,
            () = self.mailbox.closed() => Err(PolitenessError::Closed),
        }
    }

    pub(super) async fn take(&self, take: Take<'static>) -> Result<Taken, PolitenessError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(StoreCommand::Take { take, answer })
            .await
            .map_err(|_| PolitenessError::Closed)?;
        self.await_answer(answered).await
    }

    pub(super) async fn give_back(
        &self,
        permit: Permit,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(StoreCommand::GiveBack {
                permit,
                rule,
                ending,
                now,
                answer,
            })
            .await
            .map_err(|_| PolitenessError::Closed)?;
        self.await_answer(answered).await
    }

    pub(super) async fn record_ending(
        &self,
        key: String,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(StoreCommand::RecordEnding {
                key,
                rule,
                ending,
                now,
                answer,
            })
            .await
            .map_err(|_| PolitenessError::Closed)?;
        self.await_answer(answered).await
    }

    pub(super) async fn stop_waiting(
        &self,
        run_id: String,
        now: SystemTime,
    ) -> Result<(), PolitenessError> {
        let (answer, answered) = oneshot::channel();
        self.mailbox
            .send(StoreCommand::StopWaiting {
                run_id,
                now,
                answer,
            })
            .await
            .map_err(|_| PolitenessError::Closed)?;
        self.await_answer(answered).await
    }

    pub(super) async fn report_timeout(&self, timeout: Duration) {
        let _ = self
            .mailbox
            .send(StoreCommand::ReportTimeout(timeout))
            .await;
    }

    pub(super) async fn change<S, K, T, F>(
        &self,
        key: K,
        reads: S::Reads,
        change: F,
    ) -> Result<T, PolitenessError>
    where
        S: KeyState,
        K: std::borrow::Borrow<S::Key> + Send + 'static,
        T: Send + 'static,
        F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
    {
        let (answer, answered) = oneshot::channel();
        let job = Box::new(TypedChange::<S, K, T, F> {
            key,
            reads,
            change: Some(change),
            result: None,
            answer: Some(answer),
        });
        self.mailbox
            .send(StoreCommand::Change(job))
            .await
            .map_err(|_| PolitenessError::Closed)?;
        self.await_answer(answered).await
    }
}

enum StoreCommand {
    Take {
        take: Take<'static>,
        answer: oneshot::Sender<Result<Taken, PolitenessError>>,
    },
    GiveBack {
        permit: Permit,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
        answer: oneshot::Sender<Result<Option<SystemTime>, PolitenessError>>,
    },
    RecordEnding {
        key: String,
        rule: SharedRule,
        ending: Ending,
        now: SystemTime,
        answer: oneshot::Sender<Result<Option<SystemTime>, PolitenessError>>,
    },
    StopWaiting {
        run_id: String,
        now: SystemTime,
        answer: oneshot::Sender<Result<(), PolitenessError>>,
    },
    ReportTimeout(Duration),
    Change(Box<dyn ErasedStoreChange>),
}

/// Outcome of attempting to run a [`KeyState`] change through a live
/// Delegation in the coordinator.
enum DelegatedChangeOutcome {
    /// Applied in memory under a live Delegation; carries encoded store bytes
    /// when `KeyState::asked` requires immediate write-back.
    Applied(Option<Vec<u8>>),
    /// Key is not under a live Delegation; caller runs the backing-store or
    /// degraded fallback path.
    NotDelegated,
}

/// Type-erased [`KeyState`] change run on the store actor.
trait ErasedStoreChange: Send {
    fn store_target(&self) -> Option<(String, &'static str)>;
    fn try_delegated(
        &mut self,
        coordinator: &mut DelegationCoordinator<StoreDelegationMeta, (String, String)>,
        now: Instant,
    ) -> DelegatedChangeOutcome;
    fn apply_in_memory(&mut self, tables: &mut memory::MemoryTables);
    fn apply_with_store_bytes(
        &mut self,
        bytes: Option<&[u8]>,
        tables: &mut memory::MemoryTables,
    ) -> Option<Vec<u8>>;
    fn finish(&mut self);
    fn fail(&mut self, error: PolitenessError);
}

struct TypedChange<S: KeyState, K, T, F> {
    key: K,
    reads: S::Reads,
    change: Option<F>,
    result: Option<T>,
    answer: Option<oneshot::Sender<Result<T, PolitenessError>>>,
}

impl<S, K, T, F> ErasedStoreChange for TypedChange<S, K, T, F>
where
    S: KeyState,
    K: std::borrow::Borrow<S::Key> + Send + 'static,
    T: Send + 'static,
    F: FnOnce(&mut S) -> (T, S::Writes) + Send + 'static,
{
    fn store_target(&self) -> Option<(String, &'static str)> {
        let part = S::STORE_PART?;
        let key = S::store_key(self.key.borrow())?;
        Some((key.to_owned(), part))
    }

    fn try_delegated(
        &mut self,
        coordinator: &mut DelegationCoordinator<StoreDelegationMeta, (String, String)>,
        now: Instant,
    ) -> DelegatedChangeOutcome {
        let Some(change) = self.change.take() else {
            return DelegatedChangeOutcome::Applied(None);
        };
        let key = self.key.borrow();
        let Ok(decision) = coordinator.change::<S, _, std::convert::Infallible, _, _>(
            key,
            self.reads,
            |meta| now < meta.expires_at,
            |tables, key, reads| Ok(S::load_from(tables, key, reads)),
            change,
        );
        match decision {
            ChangeDecision::Delegated { answer, asked } => {
                let persist = asked.and_then(|(state, _)| {
                    S::encode_store_from(coordinator.tables(), key).or_else(|| state.encode_store())
                });
                self.result = Some(answer);
                DelegatedChangeOutcome::Applied(persist)
            }
            ChangeDecision::BackingStore(change) => {
                self.change = Some(change);
                DelegatedChangeOutcome::NotDelegated
            }
        }
    }

    fn apply_in_memory(&mut self, tables: &mut memory::MemoryTables) {
        let Some(change) = self.change.take() else {
            return;
        };
        let key = self.key.borrow();
        let mut state = S::load_from(tables, key, self.reads);
        let (result, writes) = change(&mut state);
        state.save_to(tables, key, &writes);
        self.result = Some(result);
    }

    fn apply_with_store_bytes(
        &mut self,
        bytes: Option<&[u8]>,
        tables: &mut memory::MemoryTables,
    ) -> Option<Vec<u8>> {
        let change = self.change.take()?;
        let key = self.key.borrow();
        let mut state = S::load_store(bytes, self.reads)
            .unwrap_or_else(|| S::load_from(tables, key, self.reads));
        let (result, writes) = change(&mut state);
        state.save_to(tables, key, &writes);
        let encoded = S::encode_store_from(tables, key).or_else(|| state.encode_store());
        self.result = Some(result);
        encoded
    }

    fn finish(&mut self) {
        if let (Some(answer), Some(result)) = (self.answer.take(), self.result.take()) {
            let _ = answer.send(Ok(result));
        }
    }

    fn fail(&mut self, error: PolitenessError) {
        if let Some(answer) = self.answer.take() {
            let _ = answer.send(Err(error));
        }
    }
}

enum ConnectionState {
    Connected,
    Degraded {
        reason: String,
        next_reconnect_at: Instant,
        backoff: Duration,
    },
}

/// Server-clock renewal timestamps attached to each active Delegation in the
/// coordinator.
#[derive(Clone, Copy)]
struct StoreDelegationMeta {
    expires_at: Instant,
    last_renewed: Instant,
}

struct ActiveLease {
    key: String,
    token: String,
    last_renewed: Instant,
    last_in_flight: u64,
}

struct DegradedPermit {
    key: String,
    token: String,
    last_in_flight: u64,
}

struct KeyHeartbeat {
    reported_cap: Option<u64>,
    reported_timeout: Duration,
    last_hb_sent_at: Option<Instant>,
    granted_share: u64,
    acked_share: u64,
    max_cap: u64,
    max_timeout: Duration,
    degraded_admit_at: Option<Instant>,
    degraded_entered: bool,
    degraded_stopped: bool,
    run_ids: HashSet<String>,
}

struct AskedStoreTake {
    take: Take<'static>,
    answer: oneshot::Sender<Result<Taken, PolitenessError>>,
}

struct StoreActor {
    store: PolitenessStore,
    subs: WakeSubscriptions,
    engine: String,
    clock: Clock,
    work: CountedWork,
    delegation_ttl: Duration,
    permit_lease: Duration,
    heartbeat_ttl: Duration,
    degraded_max: Duration,
    request_timeout: Duration,
    reconnect_initial: Duration,
    reconnect_max: Duration,
    tick_min: Duration,
    tick_max: Duration,
    wakes: broadcast::Sender<Wake>,
    degraded: watch::Sender<StoreDegradedStatus>,
    metrics: Option<Metrics>,
    connection: ConnectionState,
    /// Shared local-delegation coordinator owning in-memory Permits,
    /// `MemoryTables`, active Delegations, recalled Permit tokens, and
    /// contested shared keys.
    coordinator: DelegationCoordinator<StoreDelegationMeta, (String, String)>,
    /// Active non-delegated (or recalled) store Permit leases, by local permit ID.
    active_leases: BTreeMap<i64, ActiveLease>,
    /// Permits admitted locally during a degraded period (or promoted from an
    /// expired Delegation while cut off), registered atomically on reconnect.
    degraded_permits: BTreeMap<i64, DegradedPermit>,
    /// Heartbeat and store-granted degraded share state per active key.
    heartbeats: BTreeMap<String, KeyHeartbeat>,
    next_shared_id: i64,
    /// Subscribed key -> channel name.
    subscribed: HashMap<String, String>,
    /// Channel name -> Politeness key.
    channel_to_key: HashMap<String, String>,
    /// Waiting local Run IDs per key (woken on pub/sub wake, recall, or reconnect).
    waiters: BTreeMap<String, Vec<String>>,
    /// Fallback wake deadlines `(when, key)` when a recall went unanswered
    /// (e.g., the previous Delegation holder crashed and its TTL will expire).
    recall_retries: Vec<(Instant, String)>,
}

async fn next_wake_event(events: &mut Option<WakeEvents>) -> Option<(String, WakeEvent)> {
    match events {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

impl StoreActor {
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<StoreCommand>,
        mut events: Option<WakeEvents>,
        cancelled: CancellationToken,
    ) {
        let tick_period = (self.delegation_ttl / 3)
            .min(self.permit_lease / 3)
            .min(self.heartbeat_ttl / 3)
            .min(self.tick_max)
            .max(self.tick_min);
        let mut heartbeat = tokio::time::interval(tick_period);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so it fires after one interval.
        heartbeat.tick().await;

        loop {
            tokio::select! {
                () = cancelled.cancelled() => {
                    commands.close();
                    self.clean_shutdown().await;
                    break;
                }
                first = commands.recv() => {
                    let Some(first) = first else {
                        self.clean_shutdown().await;
                        break;
                    };
                    let mut batch = vec![first];
                    while let Ok(next) = commands.try_recv() {
                        batch.push(next);
                    }
                    self.handle_batch(batch).await;
                }
                event = next_wake_event(&mut events), if events.is_some() => {
                    if let Some((channel, event)) = event {
                        self.handle_wake_event(&channel, event).await;
                    } else {
                        events = None;
                        tracing::debug!("the Politeness store pub/sub connection ended");
                        self.enter_degraded("the Politeness store connection dropped".to_owned());
                    }
                }
                _ = heartbeat.tick() => {
                    if let Some(reconnected_events) = self.heartbeat_tick().await {
                        events = Some(reconnected_events);
                    }
                }
            }
        }
    }

    fn is_degraded(&self) -> bool {
        matches!(self.connection, ConnectionState::Degraded { .. })
    }

    fn enter_degraded(&mut self, reason: String) {
        if self.is_degraded() {
            return;
        }
        let now = self.clock.now();
        tracing::warn!(%reason, engine = %self.engine, "the Politeness store is unreachable; entering degraded mode");
        self.connection = ConnectionState::Degraded {
            reason: reason.clone(),
            next_reconnect_at: now + self.reconnect_initial,
            backoff: self.reconnect_initial,
        };
        let keys: Vec<String> = self.heartbeats.keys().cloned().collect();
        for key in keys {
            let has_live_delegation = self.has_live_delegation(&key);
            let max_lease_end = self.max_lease_expiry(&key);
            if let Some(hb) = self.heartbeats.get_mut(&key) {
                if has_live_delegation {
                    // While Delegation is still live, it keeps serving until
                    // `delegation.expires_at`; degraded_admit_at is set on expiry.
                    hb.degraded_admit_at = None;
                } else {
                    let hb_stale = hb
                        .last_hb_sent_at
                        .map_or(now, |sent| sent + self.heartbeat_ttl);
                    let leases_end = max_lease_end.map_or(hb_stale, |lease| lease.max(hb_stale));
                    hb.degraded_admit_at = Some(leases_end + hb.max_timeout);
                }
                hb.degraded_entered = false;
                hb.degraded_stopped = false;
            }
            tracing::trace!(
                target: TRACE_TARGET,
                transition = "cut_off",
                engine = %self.engine,
                key = %key,
            );
        }
        self.publish_degraded_status(true, false, Some(reason));
    }

    fn all_degraded_stopped(&self) -> bool {
        self.heartbeats
            .values()
            .filter(|hb| hb.last_hb_sent_at.is_some())
            .all(|hb| hb.degraded_stopped)
    }

    fn publish_degraded_status(
        &self,
        degraded: bool,
        admission_stopped: bool,
        reason: Option<String>,
    ) {
        if let Some(metrics) = &self.metrics {
            metrics.politeness_store_degraded(degraded);
        }
        let next = StoreDegradedStatus {
            degraded,
            admission_stopped,
            degraded_max: self.degraded_max,
            reason,
        };
        self.degraded.send_if_modified(|current| {
            if *current == next {
                false
            } else {
                *current = next;
                true
            }
        });
    }

    fn max_lease_expiry(&self, key: &str) -> Option<Instant> {
        self.active_leases
            .values()
            .filter(|lease| lease.key == key)
            .map(|lease| lease.last_renewed + self.permit_lease)
            .max()
    }

    fn local_in_flight_count(&self, key: &str) -> u64 {
        let active = self
            .active_leases
            .values()
            .filter(|lease| lease.key == key)
            .count();
        let degraded = self
            .degraded_permits
            .values()
            .filter(|permit| permit.key == key)
            .count();
        let mem = self.coordinator.in_flight(key);
        mem.saturating_add(u64::try_from(active.saturating_add(degraded)).unwrap_or(u64::MAX))
    }

    fn ensure_heartbeat_entry(&mut self, key: &str, cap: Option<u64>, run_id: &str) {
        let entry = self
            .heartbeats
            .entry(key.to_owned())
            .or_insert_with(|| KeyHeartbeat {
                reported_cap: cap,
                reported_timeout: self.request_timeout,
                last_hb_sent_at: None,
                granted_share: 0,
                acked_share: 0,
                max_cap: cap.unwrap_or(0),
                max_timeout: self.request_timeout,
                degraded_admit_at: None,
                degraded_entered: false,
                degraded_stopped: false,
                run_ids: HashSet::new(),
            });
        entry.run_ids.insert(run_id.to_owned());
        if let Some(new_cap) = cap {
            entry.reported_cap = Some(entry.reported_cap.map_or(new_cap, |old| old.max(new_cap)));
        }
    }

    async fn send_key_heartbeat(
        &mut self,
        key: &str,
        tokens: &[String],
    ) -> Result<bool, StoreError> {
        let Some(hb) = self.heartbeats.get(key) else {
            return Ok(true);
        };
        let params = HeartbeatParams {
            key,
            engine_id: &self.engine,
            heartbeat_ttl: self.heartbeat_ttl,
            degraded_max: self.degraded_max,
            timeout: hb.reported_timeout,
            cap: hb.reported_cap,
            acked_share: hb.acked_share,
            permit_lease: self.permit_lease,
            in_flight_tokens: tokens,
        };
        let before = self.clock.now();
        let ack = self.store.heartbeat(&params).await?;
        if ack.live_engines == 0 {
            // Another engine holds a live Delegation; recall was published.
            return Ok(false);
        }
        if let Some(hb) = self.heartbeats.get_mut(key) {
            hb.last_hb_sent_at = Some(before);
            hb.granted_share = ack.granted_share;
            hb.acked_share = ack.granted_share;
            hb.max_cap = ack.max_cap;
            hb.max_timeout = Duration::from_millis(ack.max_timeout_ms);
        }
        if tokens.is_empty() {
            tracing::trace!(
                target: TRACE_TARGET,
                transition = "heartbeat",
                engine = %self.engine,
                key = %key,
                share = ack.granted_share,
            );
        }
        Ok(true)
    }

    async fn handle_batch(&mut self, batch: Vec<StoreCommand>) {
        let mut asked = Vec::new();
        for command in batch {
            match command {
                StoreCommand::Take { take, answer } => {
                    self.handle_take(take, answer, &mut asked).await;
                }
                StoreCommand::GiveBack {
                    permit,
                    rule,
                    ending,
                    now,
                    answer,
                } => {
                    // Flush pending Delegation requests before a give-back so
                    // ordering stays faithful to the caller's sequence.
                    if !asked.is_empty() {
                        self.take_asked_delegations(std::mem::take(&mut asked))
                            .await;
                    }
                    let result = self.handle_give_back(&permit, &rule, ending, now).await;
                    let _ = answer.send(result);
                }
                StoreCommand::RecordEnding {
                    key,
                    rule,
                    ending,
                    now,
                    answer,
                } => {
                    if !asked.is_empty() {
                        self.take_asked_delegations(std::mem::take(&mut asked))
                            .await;
                    }
                    let result = self.handle_record_ending(&key, &rule, ending, now).await;
                    let _ = answer.send(result);
                }
                StoreCommand::StopWaiting {
                    run_id,
                    now,
                    answer,
                } => {
                    if !asked.is_empty() {
                        self.take_asked_delegations(std::mem::take(&mut asked))
                            .await;
                    }
                    let result = self.handle_stop_waiting(&run_id, now).await;
                    let _ = answer.send(result);
                }
                StoreCommand::ReportTimeout(timeout) => {
                    if timeout > self.request_timeout {
                        self.request_timeout = timeout;
                    }
                    for hb in self.heartbeats.values_mut() {
                        if timeout > hb.reported_timeout {
                            hb.reported_timeout = timeout;
                        }
                        if timeout > hb.max_timeout {
                            hb.max_timeout = timeout;
                        }
                    }
                }
                StoreCommand::Change(change) => {
                    if !asked.is_empty() {
                        self.take_asked_delegations(std::mem::take(&mut asked))
                            .await;
                    }
                    self.handle_change(change).await;
                }
            }
        }
        if !asked.is_empty() {
            self.take_asked_delegations(asked).await;
        }
    }

    async fn handle_take(
        &mut self,
        take: Take<'static>,
        answer: oneshot::Sender<Result<Taken, PolitenessError>>,
        asked: &mut Vec<AskedStoreTake>,
    ) {
        self.ensure_heartbeat_entry(&take.key, take.rule.0.concurrency(), &take.holder.run_id);
        let now = self.clock.now();
        let allow_new = !self.is_degraded();
        match self
            .coordinator
            .take(&take, |meta| now < meta.expires_at, allow_new)
        {
            TakeDecision::Delegated { taken, wake } => {
                if let Some(turn) = wake {
                    let _ = self.wakes.send(turn.wake);
                }
                let _ = answer.send(Ok(taken));
            }
            TakeDecision::AskDelegation => {
                // Drop any expired local delegation before attempting a fresh one.
                self.expire_delegation_if_needed(&take.key);
                asked.push(AskedStoreTake { take, answer });
            }
            TakeDecision::BackingStore => {
                self.expire_delegation_if_needed(&take.key);
                if self.is_degraded() {
                    let taken = self.taken_degraded(&take);
                    let _ = answer.send(Ok(taken));
                } else {
                    let result = self.taken_shared(&take).await;
                    let _ = answer.send(result);
                }
            }
        }
    }

    fn has_live_delegation(&self, key: &str) -> bool {
        let now = self.clock.now();
        self.coordinator
            .has_live_delegation(key, |meta| now < meta.expires_at)
    }

    fn expire_delegation_if_needed(&mut self, key: &str) {
        let now = self.clock.now();
        let Some(snapshot) = self.coordinator.recall_snapshot(key) else {
            return;
        };
        if now < snapshot.meta.expires_at {
            return;
        }
        let expires_at = snapshot.meta.expires_at;
        let permits = snapshot.permits;
        let waiting = snapshot.waiting;
        tracing::debug!(key, "a store Delegation expired locally");
        tracing::trace!(
            target: TRACE_TARGET,
            transition = "expire_delegation",
            engine = %self.engine,
            key = %key,
        );
        let in_flight = u64::try_from(permits.len()).unwrap_or(u64::MAX);
        let degraded = self.is_degraded();
        let mut promoted = Vec::with_capacity(permits.len());
        if degraded {
            for permit_id in permits {
                let token = self.permit_token(permit_id);
                promoted.push((permit_id, (key.to_owned(), token.clone())));
                self.degraded_permits.insert(
                    permit_id,
                    DegradedPermit {
                        key: key.to_owned(),
                        token,
                        last_in_flight: in_flight,
                    },
                );
            }
            if let Some(hb) = self.heartbeats.get_mut(key) {
                hb.degraded_admit_at = Some(expires_at + hb.max_timeout);
            }
            // Keep local rule state in coordinator tables so Retry-After,
            // backoff and halving continue locally during the outage.
        } else {
            for permit_id in permits {
                let token = self.permit_token(permit_id);
                promoted.push((permit_id, (key.to_owned(), token.clone())));
                self.active_leases.insert(
                    permit_id,
                    ActiveLease {
                        key: key.to_owned(),
                        token,
                        last_renewed: now,
                        last_in_flight: in_flight,
                    },
                );
            }
        }
        for run_id in waiting {
            self.record_waiter(key, &run_id);
        }
        self.coordinator.finish_delegation_release(
            key,
            ReleaseCommit::ExpiredLocally {
                promoted,
                retain_tables: degraded,
            },
        );
        self.wake_local_waiters(key);
    }

    fn check_degraded_window(
        &mut self,
        take: &Take<'_>,
        now: Instant,
    ) -> Result<(u64, u64), Taken> {
        let key = &*take.key;
        let wait_none = |this: &mut Self| {
            if take.in_turn.waits() {
                this.record_waiter(key, &take.holder.run_id);
            }
            Taken::Wait(None)
        };
        let Some((last_hb, admit_at, granted_share, max_cap)) =
            self.heartbeats.get(key).and_then(|hb| {
                let last_hb = hb.last_hb_sent_at?;
                let admit_at = hb
                    .degraded_admit_at
                    .unwrap_or(last_hb + self.heartbeat_ttl + hb.max_timeout);
                Some((last_hb, admit_at, hb.granted_share, hb.max_cap))
            })
        else {
            return Err(wait_none(self));
        };
        if now >= last_hb + self.degraded_max {
            if let Some(hb_mut) = self.heartbeats.get_mut(key)
                && !hb_mut.degraded_stopped
            {
                hb_mut.degraded_stopped = true;
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "stop_degraded",
                    engine = %self.engine,
                    key = %key,
                );
                if self.all_degraded_stopped() {
                    let reason = match &self.connection {
                        ConnectionState::Degraded { reason, .. } => Some(reason.clone()),
                        ConnectionState::Connected => None,
                    };
                    self.publish_degraded_status(true, true, reason);
                }
            }
            return Err(wait_none(self));
        }
        if now < admit_at {
            let wait = admit_at.saturating_duration_since(now);
            if take.in_turn.waits() {
                self.record_waiter(key, &take.holder.run_id);
            }
            return Err(Taken::Wait(Some((take.now + wait, Hold::Delay))));
        }
        if let Some(hb_mut) = self.heartbeats.get_mut(key)
            && !hb_mut.degraded_entered
        {
            hb_mut.degraded_entered = true;
            tracing::trace!(
                target: TRACE_TARGET,
                transition = "enter_degraded",
                engine = %self.engine,
                key = %key,
                share = granted_share,
            );
        }
        Ok((granted_share, max_cap))
    }

    fn taken_degraded(&mut self, take: &Take<'_>) -> Taken {
        let key = &*take.key;
        let now = self.clock.now();
        let (granted_share, max_cap) = match self.check_degraded_window(take, now) {
            Ok(window) => window,
            Err(wait) => return wait,
        };
        let local_in_flight = self.local_in_flight_count(key);
        let verdict = take.rule.0.admit_degraded_store(
            self.coordinator.tables_mut(),
            key,
            local_in_flight,
            granted_share,
            max_cap,
            take.now,
        );
        match verdict {
            Verdict::Go => {
                self.remove_waiter(key, &take.holder.run_id);
                let id = self.next_shared_id;
                self.next_shared_id -= 1;
                let token = self.permit_token(id);
                let in_flight = local_in_flight + 1;
                self.degraded_permits.insert(
                    id,
                    DegradedPermit {
                        key: key.to_owned(),
                        token,
                        last_in_flight: in_flight,
                    },
                );
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "take_degraded",
                    engine = %self.engine,
                    key = %key,
                    in_flight,
                    share = granted_share,
                );
                Taken::Granted(Permit {
                    id,
                    key: key.to_owned(),
                    send_at: None,
                    delegated: false,
                })
            }
            Verdict::Until(until, hold) => Taken::Wait(Some((until, hold))),
            Verdict::Refused(until) => Taken::Refused(until),
            Verdict::Busy => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                }
                Taken::Wait(None)
            }
        }
    }

    async fn try_acquire_delegation(
        &mut self,
        key: &str,
        rule: &SharedRule,
    ) -> Result<KeyAcquisition<StoreDelegationMeta>, String> {
        if let Err(error) = self.ensure_subscribed(key).await {
            if matches!(error, StoreError::Unreachable(_)) {
                return Err(error.to_string());
            }
            tracing::warn!(%error, key, "could not subscribe to Politeness store wakes before delegating");
            return Ok(KeyAcquisition::Skipped);
        }
        let before = self.clock.now();
        let reported_cap = self
            .heartbeats
            .get(key)
            .and_then(|hb| hb.reported_cap)
            .or_else(|| rule.0.concurrency());
        self.work.count(Row::PolitenessDelegationTransactions);
        let hb = DelegationHeartbeat {
            heartbeat_ttl: self.heartbeat_ttl,
            degraded_max: self.degraded_max,
            timeout: self.request_timeout,
            cap: reported_cap,
        };
        match self
            .store
            .delegate_with_heartbeat(key, &self.engine, self.delegation_ttl, hb)
            .await
        {
            Ok(DelegationAcquire::Granted { state }) => {
                if let Some(part) = rule.0.store_part()
                    && let Some(bytes) = state.get(part)
                {
                    rule.0
                        .decode_store_into(self.coordinator.tables_mut(), key, bytes);
                }
                let meta = StoreDelegationMeta {
                    expires_at: before + self.delegation_ttl,
                    last_renewed: self.clock.now(),
                };
                let cap_val = reported_cap.unwrap_or(0);
                if let Some(entry) = self.heartbeats.get_mut(key) {
                    entry.last_hb_sent_at = Some(before);
                    entry.granted_share = cap_val;
                    entry.acked_share = cap_val;
                    entry.max_cap = cap_val;
                    entry.max_timeout = self.request_timeout;
                }
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "heartbeat",
                    engine = %self.engine,
                    key = %key,
                    share = cap_val,
                );
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "acquire_delegation",
                    engine = %self.engine,
                    key = %key,
                );
                Ok(KeyAcquisition::Granted(meta))
            }
            Ok(DelegationAcquire::HeldByOther { .. } | DelegationAcquire::Shared) => {
                Ok(KeyAcquisition::Contested)
            }
            Err(error) => {
                if matches!(error, StoreError::Unreachable(_)) {
                    return Err(error.to_string());
                }
                tracing::warn!(%error, key, "could not acquire Politeness store Delegation; falling back to shared take");
                Ok(KeyAcquisition::Skipped)
            }
        }
    }

    async fn take_asked_delegations(&mut self, asked: Vec<AskedStoreTake>) {
        let now = self.clock.now();
        let batch = self.coordinator.plan_delegation_chunks(
            &asked,
            |item| &item.take,
            |meta| now < meta.expires_at,
        );

        for chunk in batch.chunks() {
            if self.is_degraded() {
                break;
            }
            let mut results = Vec::with_capacity(chunk.len());
            let mut unreachable_reason = None;
            for &idx in chunk {
                let take = &asked[idx].take;
                match self.try_acquire_delegation(&take.key, &take.rule).await {
                    Ok(outcome) => results.push((idx, outcome)),
                    Err(reason) => {
                        results.push((idx, KeyAcquisition::Skipped));
                        unreachable_reason = Some(reason);
                        break;
                    }
                }
            }
            self.coordinator.commit_delegation_chunk(
                &asked,
                |item| &item.take,
                ChunkAcquisition::Completed(results),
            );
            if let Some(reason) = unreachable_reason {
                self.enter_degraded(reason);
                break;
            }
        }

        for item in asked {
            let now = self.clock.now();
            let answer = match self
                .coordinator
                .dispatch_asked_take(&item.take, |meta| now < meta.expires_at)
            {
                AskedTakeDispatch::Delegated { taken, wake } => {
                    if let Some(turn) = wake {
                        let _ = self.wakes.send(turn.wake);
                    }
                    Ok(taken)
                }
                AskedTakeDispatch::BackingStore => {
                    self.expire_delegation_if_needed(&item.take.key);
                    if self.is_degraded() {
                        Ok(self.taken_degraded(&item.take))
                    } else {
                        self.taken_shared(&item.take).await
                    }
                }
            };
            let _ = item.answer.send(answer);
        }
    }

    async fn prepare_shared_take(
        &mut self,
        take: &Take<'_>,
    ) -> Result<Result<(Option<u64>, Option<Duration>, Option<Vec<u8>>), Taken>, PolitenessError>
    {
        let key = &*take.key;
        let Some(part) = take.rule.0.store_part() else {
            return Ok(Ok((take.rule.0.concurrency(), None, None)));
        };
        self.work.count(Row::PolitenessTransactions);
        let peek = match self.store.peek_shared(key, &self.engine).await {
            Ok(peek) => peek,
            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                self.enter_degraded(error.to_string());
                return Ok(Err(self.taken_degraded(take)));
            }
            Err(error) => return Err(store_error(&error)),
        };
        let (in_flight, mut state_map) = match peek {
            PeekShared::Recalled => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                    self.schedule_recall_retry(key);
                }
                return Ok(Err(Taken::Wait(None)));
            }
            PeekShared::Ready { in_flight, state } => (in_flight, state),
        };
        let stored = state_map.remove(part);
        let (verdict, effective_cap, delay) = take.rule.0.prepare_store_take(
            self.coordinator.tables(),
            key,
            stored.as_deref(),
            in_flight,
            take.now,
        );
        match verdict {
            Verdict::Go => Ok(Ok((effective_cap, delay, stored))),
            Verdict::Until(until, hold) => Ok(Err(Taken::Wait(Some((until, hold))))),
            Verdict::Refused(until) => Ok(Err(Taken::Refused(until))),
            Verdict::Busy => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                }
                Ok(Err(Taken::Wait(None)))
            }
        }
    }

    async fn ensure_initial_heartbeat(
        &mut self,
        take: &Take<'_>,
    ) -> Result<Option<Taken>, PolitenessError> {
        let key = &*take.key;
        let needs_initial_hb = self
            .heartbeats
            .get(key)
            .is_none_or(|hb| hb.last_hb_sent_at.is_none());
        if !needs_initial_hb {
            return Ok(None);
        }
        match self.send_key_heartbeat(key, &[]).await {
            Ok(true) => Ok(None),
            Ok(false) => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                    self.schedule_recall_retry(key);
                }
                Ok(Some(Taken::Wait(None)))
            }
            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                self.enter_degraded(error.to_string());
                Ok(Some(self.taken_degraded(take)))
            }
            Err(error) => Err(store_error(&error)),
        }
    }

    async fn taken_shared(&mut self, take: &Take<'_>) -> Result<Taken, PolitenessError> {
        let key = &*take.key;
        if let Err(error) = self.ensure_subscribed(key).await {
            if matches!(error, StoreError::Unreachable(_)) {
                self.enter_degraded(error.to_string());
                return Ok(self.taken_degraded(take));
            }
            return Err(store_error(&error));
        }

        if let Some(early) = self.ensure_initial_heartbeat(take).await? {
            return Ok(early);
        }

        let (cap, delay, stored_bytes) = match self.prepare_shared_take(take).await? {
            Ok(prepared) => prepared,
            Err(early) => return Ok(early),
        };

        let id = self.next_shared_id;
        self.next_shared_id -= 1;
        let token = self.permit_token(id);
        let pace = take.rule.0.store_pace();

        self.work.count(Row::PolitenessTransactions);
        let result = match self
            .store
            .take_shared(
                key,
                &self.engine,
                &token,
                cap,
                self.permit_lease,
                pace,
                delay,
                STATE_TTL,
                None,
            )
            .await
        {
            Ok(result) => result,
            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                self.enter_degraded(error.to_string());
                return Ok(self.taken_degraded(take));
            }
            Err(error) => return Err(store_error(&error)),
        };

        match result {
            TakeShared::Granted { in_flight } => {
                take.rule.0.record_store_granted(
                    self.coordinator.tables_mut(),
                    key,
                    stored_bytes.as_deref(),
                    take.now,
                );
                self.remove_waiter(key, &take.holder.run_id);
                self.active_leases.insert(
                    id,
                    ActiveLease {
                        key: key.to_owned(),
                        token,
                        last_renewed: self.clock.now(),
                        last_in_flight: in_flight,
                    },
                );
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "take_shared",
                    engine = %self.engine,
                    key = %key,
                    in_flight,
                );
                Ok(Taken::Granted(Permit {
                    id,
                    key: key.to_owned(),
                    send_at: None,
                    delegated: false,
                }))
            }
            TakeShared::Full { .. } => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                }
                Ok(Taken::Wait(None))
            }
            TakeShared::Recalled => {
                if take.in_turn.waits() {
                    self.record_waiter(key, &take.holder.run_id);
                    self.schedule_recall_retry(key);
                }
                Ok(Taken::Wait(None))
            }
            TakeShared::PaceWait(wait) => Ok(Taken::Wait(Some((take.now + wait, Hold::Delay)))),
        }
    }

    async fn give_back_shared_permit(
        &mut self,
        permit: &Permit,
        promoted: Option<(String, String)>,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        let lease = self.active_leases.remove(&permit.id);
        let token = promoted
            .map(|(_, token)| token)
            .or_else(|| lease.as_ref().map(|active| active.token.clone()))
            .unwrap_or_else(|| self.permit_token(permit.id));
        let others = lease
            .as_ref()
            .map_or(0, |active| active.last_in_flight.saturating_sub(1));
        let (ready_at, updated_bytes) = rule.0.ended_store(
            self.coordinator.tables_mut(),
            &permit.key,
            others,
            ending,
            now,
        );

        tracing::trace!(
            target: TRACE_TARGET,
            transition = "give_back",
            engine = %self.engine,
            key = %permit.key,
        );

        if self.is_degraded() {
            self.wake_local_waiters(&permit.key);
            return Ok(ready_at);
        }

        let state_part = rule.0.store_part();
        let state_arg = match (state_part, updated_bytes.as_deref()) {
            (Some(part), Some(bytes)) => Some((part, bytes)),
            _ => None,
        };

        self.work.count(Row::PolitenessTransactions);
        match self
            .store
            .give_back_shared(&permit.key, &self.engine, &token, STATE_TTL, state_arg)
            .await
        {
            Ok(given) => {
                if given.alone {
                    self.coordinator.mark_unshared(&permit.key);
                }
                self.leave_if_idle(&permit.key).await;
                Ok(ready_at)
            }
            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                self.enter_degraded(error.to_string());
                self.wake_local_waiters(&permit.key);
                Ok(ready_at)
            }
            Err(error) => Err(store_error(&error)),
        }
    }

    async fn handle_give_back(
        &mut self,
        permit: &Permit,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        match self.coordinator.give_back(permit, rule, ending, now) {
            GiveBackDecision::BackingStore { promoted } => {
                // Check `degraded_permits` before shared give-back so Permits
                // admitted while degraded or promoted from a Delegation that
                // expired during an outage settle locally (ADR 0053).
                if let Some(degraded_permit) = self.degraded_permits.remove(&permit.id) {
                    let others = degraded_permit.last_in_flight.saturating_sub(1);
                    let (ready_at, _) = rule.0.ended_store(
                        self.coordinator.tables_mut(),
                        &permit.key,
                        others,
                        ending,
                        now,
                    );
                    tracing::trace!(
                        target: TRACE_TARGET,
                        transition = "give_back",
                        engine = %self.engine,
                        key = %permit.key,
                    );
                    self.wake_local_waiters(&permit.key);
                    return Ok(ready_at);
                }
                self.give_back_shared_permit(permit, promoted, rule, ending, now)
                    .await
            }
            GiveBackDecision::Delegated {
                ready_at,
                wake,
                needs_write_back,
                idle,
            } => {
                // Delegated Permit: served completely in memory (`E6.transactions = 0`).
                tracing::trace!(
                    target: TRACE_TARGET,
                    transition = "give_back",
                    engine = %self.engine,
                    key = %permit.key,
                );
                if needs_write_back
                    && !self.is_degraded()
                    && let Some(part) = rule.0.store_part()
                    && let Some(bytes) = rule
                        .0
                        .encode_store_from(self.coordinator.tables(), &permit.key)
                {
                    self.work.count(Row::PolitenessOriginTransactions);
                    if let Err(error) = self
                        .store
                        .save_state(&permit.key, STATE_TTL, part, &bytes)
                        .await
                    {
                        if matches!(error, StoreError::Unreachable(_)) {
                            self.enter_degraded(error.to_string());
                        } else {
                            return Err(store_error(&error));
                        }
                    }
                }
                if let Some(turn) = wake {
                    let _ = self.wakes.send(turn.wake);
                    return Ok(ready_at);
                }
                if idle && !self.is_degraded() {
                    if let Err(error) = self.release_delegation_key(&permit.key, false).await {
                        if self.is_degraded() {
                            return Ok(ready_at);
                        }
                        return Err(error);
                    }
                    self.leave_if_idle(&permit.key).await;
                }
                Ok(ready_at)
            }
        }
    }

    async fn handle_record_ending(
        &mut self,
        key: &str,
        rule: &SharedRule,
        ending: Ending,
        now: SystemTime,
    ) -> Result<Option<SystemTime>, PolitenessError> {
        let clock_now = self.clock.now();
        let (ready_at, updated_bytes) =
            match self
                .coordinator
                .record_ending(key, rule, ending, now, |meta| clock_now < meta.expires_at)
            {
                RecordEndingDecision::Delegated {
                    ready_at,
                    needs_write_back,
                } => {
                    let bytes = needs_write_back
                        .then(|| rule.0.encode_store_from(self.coordinator.tables(), key))
                        .flatten();
                    (ready_at, bytes)
                }
                RecordEndingDecision::BackingStore => {
                    if ending != Ending::Done
                        && !self.is_degraded()
                        && let Some(part) = rule.0.store_part()
                    {
                        self.work.count(Row::PolitenessOriginTransactions);
                        match self.store.load_state(key, part).await {
                            Ok(Some(bytes)) => {
                                rule.0.decode_store_into(
                                    self.coordinator.tables_mut(),
                                    key,
                                    &bytes,
                                );
                            }
                            Ok(None) => rule.0.forget(self.coordinator.tables_mut(), key),
                            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                                self.enter_degraded(error.to_string());
                            }
                            Err(error) => return Err(store_error(&error)),
                        }
                    }
                    let in_flight = self.coordinator.in_flight(key);
                    rule.0
                        .ended_store(self.coordinator.tables_mut(), key, in_flight, ending, now)
                }
            };
        if ending != Ending::Done
            && !self.is_degraded()
            && let Some(part) = rule.0.store_part()
            && let Some(bytes) = updated_bytes.as_deref()
        {
            self.work.count(Row::PolitenessOriginTransactions);
            if let Err(error) = self.store.save_state(key, STATE_TTL, part, bytes).await {
                if matches!(error, StoreError::Unreachable(_)) {
                    self.enter_degraded(error.to_string());
                } else {
                    return Err(store_error(&error));
                }
            }
        }
        Ok(ready_at)
    }

    async fn handle_stop_waiting(
        &mut self,
        run_id: &str,
        _now: SystemTime,
    ) -> Result<(), PolitenessError> {
        for waiters in self.waiters.values_mut() {
            waiters.retain(|waiting| waiting != run_id);
        }
        let plan = self.coordinator.stop_waiting(run_id, |_, _| false);
        let mut idle_hb_keys = Vec::new();
        for (key, hb) in &mut self.heartbeats {
            if hb.run_ids.remove(run_id) && hb.run_ids.is_empty() {
                idle_hb_keys.push(key.clone());
            }
        }
        if !self.is_degraded() {
            for key in plan.idle {
                let _ = self.release_delegation_key(&key, false).await;
            }
            for key in idle_hb_keys {
                self.leave_if_idle(&key).await;
            }
        }
        Ok(())
    }

    /// Removes this engine from `key`'s `:engines` heartbeat hash once no
    /// active Run, in-flight Permit, local waiter, or Delegation remains on
    /// this engine, allowing another engine to delegate immediately (ADRs
    /// 0053 and 0142).
    async fn leave_if_idle(&mut self, key: &str) {
        if self.is_degraded() {
            return;
        }
        let no_runs = self
            .heartbeats
            .get(key)
            .is_some_and(|hb| hb.run_ids.is_empty());
        let has_waiters = self
            .waiters
            .get(key)
            .is_some_and(|waiters| !waiters.is_empty());
        if no_runs
            && self.local_in_flight_count(key) == 0
            && !has_waiters
            && !self.coordinator.contains_delegation(key)
        {
            let _ = self.store.leave_engine(key, &self.engine).await;
            self.heartbeats.remove(key);
            self.coordinator.mark_unshared(key);
        }
    }

    async fn handle_change(&mut self, mut change: Box<dyn ErasedStoreChange>) {
        let now = self.clock.now();
        if let DelegatedChangeOutcome::Applied(persist) =
            change.try_delegated(&mut self.coordinator, now)
        {
            if !self.is_degraded()
                && let (Some(bytes), Some((store_key, part))) = (persist, change.store_target())
            {
                self.work.count(Row::PolitenessOriginTransactions);
                if let Err(error) = self
                    .store
                    .save_state(&store_key, STATE_TTL, part, &bytes)
                    .await
                {
                    if matches!(error, StoreError::Unreachable(_)) {
                        self.enter_degraded(error.to_string());
                    } else {
                        tracing::warn!(%error, key = %store_key, "could not persist site ask to Politeness store");
                    }
                }
            }
            change.finish();
            return;
        }
        let Some((store_key, part)) = change.store_target() else {
            change.apply_in_memory(self.coordinator.tables_mut());
            change.finish();
            return;
        };
        if self.is_degraded() {
            change.apply_in_memory(self.coordinator.tables_mut());
            change.finish();
            return;
        }
        let loaded = match self.store.load_state(&store_key, part).await {
            Ok(bytes) => bytes,
            Err(error) if matches!(error, StoreError::Unreachable(_)) => {
                self.enter_degraded(error.to_string());
                change.apply_in_memory(self.coordinator.tables_mut());
                change.finish();
                return;
            }
            Err(error) => {
                change.fail(store_error(&error));
                return;
            }
        };
        if let Some(updated) =
            change.apply_with_store_bytes(loaded.as_deref(), self.coordinator.tables_mut())
            && let Err(error) = self
                .store
                .save_state(&store_key, STATE_TTL, part, &updated)
                .await
        {
            if matches!(error, StoreError::Unreachable(_)) {
                self.enter_degraded(error.to_string());
            } else {
                tracing::warn!(%error, key = %store_key, "could not save shared Politeness state");
            }
        }
        change.finish();
    }

    async fn handle_wake_event(&mut self, channel: &str, event: WakeEvent) {
        let Some(key) = self.channel_to_key.get(channel).cloned() else {
            return;
        };
        match event {
            WakeEvent::Recall { holder } if holder == self.engine => {
                if let Err(error) = self.release_delegation_key(&key, true).await {
                    tracing::warn!(%error, key, "could not release recalled store Delegation");
                }
            }
            WakeEvent::Recall { .. } | WakeEvent::Delegated { .. } => {}
            WakeEvent::Recalled | WakeEvent::Wake => {
                self.recall_retries.retain(|(_, k)| k != &key);
                self.wake_local_waiters(&key);
            }
        }
    }

    async fn release_delegation_key(
        &mut self,
        key: &str,
        recalled: bool,
    ) -> Result<(), PolitenessError> {
        let Some(RecallSnapshot {
            rule,
            tables,
            permits,
            waiting,
            ..
        }) = self.coordinator.recall_snapshot(key)
        else {
            return Ok(());
        };
        let state_part = rule.0.store_part();
        let state_bytes = state_part.and_then(|_| rule.0.encode_store_from(tables, key));
        let tokens: Vec<String> = permits.iter().map(|id| self.permit_token(*id)).collect();
        let mut state_args: Vec<(&str, &[u8])> = Vec::new();
        if let (Some(part), Some(bytes)) = (state_part, state_bytes.as_deref()) {
            state_args.push((part, bytes));
        }

        self.work.count(Row::PolitenessRunTransactions);
        if let Err(error) = self
            .store
            .release_delegation(
                key,
                &self.engine,
                self.permit_lease,
                STATE_TTL,
                &tokens,
                &state_args,
            )
            .await
        {
            if matches!(error, StoreError::Unreachable(_)) {
                // Keep the live Delegation intact in coordinator until its TTL expires.
                self.enter_degraded(error.to_string());
                return Ok(());
            }
            return Err(store_error(&error));
        }

        let now_instant = self.clock.now();
        let in_flight = u64::try_from(tokens.len()).unwrap_or(u64::MAX);
        let mut promoted = Vec::with_capacity(permits.len());
        for (permit_id, token) in permits.into_iter().zip(tokens) {
            promoted.push((permit_id, (key.to_owned(), token.clone())));
            self.active_leases.insert(
                permit_id,
                ActiveLease {
                    key: key.to_owned(),
                    token,
                    last_renewed: now_instant,
                    last_in_flight: in_flight,
                },
            );
        }
        for run_id in waiting {
            self.record_waiter(key, &run_id);
        }
        let commit = if recalled {
            ReleaseCommit::Recalled { promoted }
        } else {
            ReleaseCommit::Idle { promoted }
        };
        self.coordinator.finish_delegation_release(key, commit);
        if recalled {
            self.wake_local_waiters(key);
        }
        Ok(())
    }

    async fn clean_shutdown(&mut self) {
        if self.is_degraded() {
            return;
        }
        let delegation_keys = self.coordinator.delegated_keys();
        for key in delegation_keys {
            let _ = self.release_delegation_key(&key, false).await;
        }
        // ADR 0053: an engine that exits cleanly deletes its own heartbeat record.
        let hb_keys: Vec<String> = self.heartbeats.keys().cloned().collect();
        for key in hb_keys {
            let _ = self.store.leave_engine(&key, &self.engine).await;
        }
    }

    async fn renew_due_delegations(&mut self, now: Instant) -> bool {
        let delegation_interval = self.delegation_ttl / 3;
        let due_delegations: Vec<String> = self
            .coordinator
            .delegation_metas()
            .filter(|(_, meta)| {
                now.saturating_duration_since(meta.last_renewed) >= delegation_interval
            })
            .map(|(key, _)| key.to_owned())
            .collect();
        for key in due_delegations {
            let before = self.clock.now();
            match self
                .store
                .renew_delegation(&key, &self.engine, self.delegation_ttl)
                .await
            {
                Ok(true) => {
                    if let Some(meta) = self.coordinator.meta_mut(&key) {
                        meta.expires_at = before + self.delegation_ttl;
                        meta.last_renewed = self.clock.now();
                    }
                    tracing::trace!(
                        target: TRACE_TARGET,
                        transition = "renew_delegation",
                        engine = %self.engine,
                        key = %key,
                    );
                }
                Ok(false) => {
                    tracing::debug!(key, "store Delegation was lost on renewal");
                    if let Some(meta) = self.coordinator.meta_mut(&key) {
                        meta.expires_at = before;
                    }
                    self.expire_delegation_if_needed(&key);
                }
                Err(error) => {
                    tracing::debug!(%error, key, "store Delegation renewal failed; expiry unchanged");
                    if matches!(error, StoreError::Unreachable(_)) {
                        self.enter_degraded(error.to_string());
                        self.expire_delegation_if_needed(&key);
                        return false;
                    }
                    self.expire_delegation_if_needed(&key);
                }
            }
        }
        true
    }

    async fn heartbeat_tick(&mut self) -> Option<WakeEvents> {
        let now = self.clock.now();

        if self.is_degraded() {
            return self.degraded_tick(now).await;
        }

        // Fire any fallback wake timers for unanswered recalls (e.g. crashed holder).
        let mut due_keys = Vec::new();
        self.recall_retries.retain(|(when, key)| {
            if *when <= now {
                due_keys.push(key.clone());
                false
            } else {
                true
            }
        });
        for key in due_keys {
            self.wake_local_waiters(&key);
        }

        if !self.renew_due_delegations(now).await {
            return None;
        }

        // Send periodic engine heartbeats for every active key to refresh
        // liveness and store-computed degraded shares (ADR 0053).
        let hb_interval = self.heartbeat_ttl / 3;
        let now = self.clock.now();
        let due_hbs: Vec<String> = self
            .heartbeats
            .iter()
            .filter(|(_, hb)| {
                hb.last_hb_sent_at
                    .is_none_or(|sent| now.saturating_duration_since(sent) >= hb_interval)
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in due_hbs {
            if let Err(error) = self.send_key_heartbeat(&key, &[]).await {
                if matches!(error, StoreError::Unreachable(_)) {
                    self.enter_degraded(error.to_string());
                    return None;
                }
                tracing::debug!(%error, key, "Politeness store heartbeat failed");
            }
        }

        // Renew active shared Permit leases while their requests remain in flight.
        let lease_interval = self.permit_lease / 3;
        let now = self.clock.now();
        let due_leases: Vec<(i64, String, String)> = self
            .active_leases
            .iter()
            .filter(|(_, lease)| {
                now.saturating_duration_since(lease.last_renewed) >= lease_interval
            })
            .map(|(id, lease)| (*id, lease.key.clone(), lease.token.clone()))
            .collect();
        for (id, key, token) in due_leases {
            match self.store.renew(&key, &token, self.permit_lease).await {
                Ok(true) => {
                    if let Some(lease) = self.active_leases.get_mut(&id) {
                        lease.last_renewed = self.clock.now();
                    }
                }
                Ok(false) => {
                    tracing::debug!(key, "shared Permit lease expired before renewal");
                }
                Err(error) => {
                    if matches!(error, StoreError::Unreachable(_)) {
                        self.enter_degraded(error.to_string());
                        return None;
                    }
                    tracing::debug!(%error, key, "shared Permit lease renewal failed");
                }
            }
        }
        None
    }

    async fn degraded_tick(&mut self, now: Instant) -> Option<WakeEvents> {
        // Expire any held Delegations whose TTL elapsed during the outage so
        // they transition to ADR 0053's degraded-share wait and admission.
        let delegation_keys = self.coordinator.delegated_keys();
        for key in delegation_keys {
            self.expire_delegation_if_needed(&key);
        }

        // Check `politeness.degraded_max` expiry and degraded-admission readiness.
        let mut wake_keys = Vec::new();
        let mut newly_stopped = false;
        for (key, hb) in &mut self.heartbeats {
            let Some(last_hb) = hb.last_hb_sent_at else {
                continue;
            };
            let stop_at = last_hb + self.degraded_max;
            if now >= stop_at {
                if !hb.degraded_stopped {
                    hb.degraded_stopped = true;
                    newly_stopped = true;
                    tracing::trace!(
                        target: TRACE_TARGET,
                        transition = "stop_degraded",
                        engine = %self.engine,
                        key = %key,
                    );
                }
                continue;
            }
            if let Some(admit_at) = hb.degraded_admit_at
                && now >= admit_at
                && !hb.degraded_entered
            {
                wake_keys.push(key.clone());
            }
        }
        if newly_stopped && self.all_degraded_stopped() {
            let reason = match &self.connection {
                ConnectionState::Degraded { reason, .. } => Some(reason.clone()),
                ConnectionState::Connected => None,
            };
            self.publish_degraded_status(true, true, reason);
        }
        for key in wake_keys {
            self.wake_local_waiters(&key);
        }

        // Attempt automatic reconnection with exponential backoff.
        let should_retry = match &self.connection {
            ConnectionState::Degraded {
                next_reconnect_at, ..
            } => now >= *next_reconnect_at,
            ConnectionState::Connected => false,
        };
        if !should_retry {
            return None;
        }
        match self.try_reconnect().await {
            Ok((new_events, true)) => {
                self.connection = ConnectionState::Connected;
                self.publish_degraded_status(false, false, None);
                let all_keys: Vec<String> = self.waiters.keys().cloned().collect();
                for key in all_keys {
                    self.wake_local_waiters(&key);
                }
                tracing::info!(engine = %self.engine, "reconnected to the Politeness store");
                Some(new_events)
            }
            Ok((new_events, false)) => {
                // Another engine held a live Delegation on at least one key;
                // recall was published and unregistered degraded permits must
                // wait until registered before leaving degraded mode (ADR 0053).
                let next_now = self.clock.now();
                if let ConnectionState::Degraded {
                    next_reconnect_at, ..
                } = &mut self.connection
                {
                    *next_reconnect_at = next_now + self.reconnect_initial;
                }
                Some(new_events)
            }
            Err(error) => {
                let next_now = self.clock.now();
                if let ConnectionState::Degraded {
                    next_reconnect_at,
                    backoff,
                    ..
                } = &mut self.connection
                {
                    *backoff = backoff.saturating_mul(2).min(self.reconnect_max);
                    *next_reconnect_at = next_now + *backoff;
                }
                tracing::debug!(%error, engine = %self.engine, "Politeness store reconnect attempt failed");
                None
            }
        }
    }

    async fn reconcile_delegations_on_reconnect(&mut self) -> Result<(), StoreError> {
        let delegation_keys = self.coordinator.delegated_keys();
        for key in delegation_keys {
            if self.has_live_delegation(&key) {
                let before = self.clock.now();
                match self
                    .store
                    .renew_delegation(&key, &self.engine, self.delegation_ttl)
                    .await
                {
                    Ok(true) => {
                        if let Some(meta) = self.coordinator.meta_mut(&key) {
                            meta.expires_at = before + self.delegation_ttl;
                            meta.last_renewed = self.clock.now();
                        }
                    }
                    Ok(false) => {
                        if let Some(meta) = self.coordinator.meta_mut(&key) {
                            meta.expires_at = before;
                        }
                        self.expire_delegation_if_needed(&key);
                    }
                    Err(error) => return Err(error),
                }
            } else {
                self.expire_delegation_if_needed(&key);
            }
        }
        Ok(())
    }

    async fn try_reconnect(&mut self) -> Result<(WakeEvents, bool), StoreError> {
        let new_store = self.store.reconnect().await?;
        let (mut new_subs, new_events) = new_store.open_wake_bus().await?;

        let keys_to_subscribe: Vec<String> = self
            .subscribed
            .keys()
            .chain(self.heartbeats.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut subscribed = HashMap::with_capacity(keys_to_subscribe.len());
        let mut channel_to_key = HashMap::with_capacity(keys_to_subscribe.len());
        for key in keys_to_subscribe {
            let channel = new_subs.subscribe(&key).await?;
            subscribed.insert(key.clone(), channel.clone());
            channel_to_key.insert(channel, key);
        }

        self.store = new_store;
        self.subs = new_subs;
        self.subscribed = subscribed;
        self.channel_to_key = channel_to_key;

        // Reconcile any Delegations held during the outage: if a Delegation
        // survived on the server, renew it; otherwise expire it locally so
        // its in-flight Permits are registered atomically below.
        self.reconcile_delegations_on_reconnect().await?;

        // ADR 0053: on reconnecting, register all requests in flight as
        // Permits BEFORE the store frees our stale reservation.
        let keys_to_sync: Vec<String> = self.heartbeats.keys().cloned().collect();
        let now = self.clock.now();
        let mut all_registered = true;
        for key in keys_to_sync {
            let mut tokens: Vec<String> = self
                .active_leases
                .values()
                .filter(|lease| lease.key == key)
                .map(|lease| lease.token.clone())
                .collect();
            let degraded_ids: Vec<(i64, String, u64)> = self
                .degraded_permits
                .iter()
                .filter(|(_, permit)| permit.key == key)
                .map(|(id, permit)| (*id, permit.token.clone(), permit.last_in_flight))
                .collect();
            for (_, token, _) in &degraded_ids {
                tokens.push(token.clone());
            }

            if !self.send_key_heartbeat(&key, &tokens).await? {
                all_registered = false;
                self.schedule_recall_retry(&key);
                continue;
            }

            for lease in self.active_leases.values_mut() {
                if lease.key == key {
                    lease.last_renewed = now;
                }
            }
            for (id, token, last_in_flight) in degraded_ids {
                self.degraded_permits.remove(&id);
                self.active_leases.insert(
                    id,
                    ActiveLease {
                        key: key.clone(),
                        token,
                        last_renewed: now,
                        last_in_flight,
                    },
                );
            }
            if let Some(hb) = self.heartbeats.get_mut(&key) {
                hb.degraded_admit_at = None;
                hb.degraded_entered = false;
                hb.degraded_stopped = false;
            }
            tracing::trace!(
                target: TRACE_TARGET,
                transition = "reconnect",
                engine = %self.engine,
                key = %key,
                registered = tokens.len(),
            );
        }

        Ok((new_events, all_registered))
    }

    async fn ensure_subscribed(&mut self, key: &str) -> Result<(), StoreError> {
        if self.subscribed.contains_key(key) {
            return Ok(());
        }
        let channel = self.subs.subscribe(key).await?;
        self.subscribed.insert(key.to_owned(), channel.clone());
        self.channel_to_key.insert(channel, key.to_owned());
        Ok(())
    }

    fn record_waiter(&mut self, key: &str, run_id: &str) {
        let waiters = self.waiters.entry(key.to_owned()).or_default();
        if !waiters.iter().any(|existing| existing == run_id) {
            waiters.push(run_id.to_owned());
        }
    }

    fn remove_waiter(&mut self, key: &str, run_id: &str) {
        if let Some(waiters) = self.waiters.get_mut(key) {
            waiters.retain(|existing| existing != run_id);
        }
    }

    fn wake_local_waiters(&mut self, key: &str) {
        if let Some(waiters) = self.waiters.get(key) {
            for run_id in waiters {
                let _ = self.wakes.send(Wake {
                    run_id: run_id.clone(),
                    key: key.to_owned(),
                });
            }
        }
    }

    fn schedule_recall_retry(&mut self, key: &str) {
        let deadline = self.clock.now() + self.delegation_ttl;
        if !self.recall_retries.iter().any(|(_, k)| k == key) {
            self.recall_retries.push((deadline, key.to_owned()));
        }
    }

    fn permit_token(&self, id: i64) -> String {
        format!("{}:{id}", self.engine)
    }
}

fn store_error(error: &StoreError) -> PolitenessError {
    PolitenessError::Store(error.to_string())
}
