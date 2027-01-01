//! The engine's event stream (ADRs 0024, 0031 and 0081): one actor, a task
//! of the engine's owner, that gives every event the next position of the
//! engine instance, keeps the last lossless ones, and holds each subscription's
//! queue, from which the subscription takes as many events as its Client's
//! credits allow.
//!
//! No producer ever waits for a subscriber. A lossless event (an axis
//! change, a "Needs you" item) is never dropped without notice: each
//! subscription takes them in the order they were published, and one whose
//! queue is full falls behind instead, its queued lossless events dropped,
//! and next takes `events.resync`, the axes of every live Run the stream
//! has reported and every item of "Needs you" it lists, then the stream
//! (ADRs 0024 and 0031). A telemetry event
//! (progress, logs) replaces the unsent one of the same kind and scope in
//! each queue, which the one sent counts as `dropped`. A subscription that
//! names the position its Client last read resumes after it from the kept
//! events, and one the engine no longer holds, or another engine instance
//! gave, as before a Daemon restart, starts behind, with `events.resync`.
//!
//! Each event's payload is encoded once, as it is published, and every
//! subscription that takes it shares it (ADR 0140's E1).
//!
//! Size: one concern, the engine's event stream actor (`Stream`), its
//! retained lossless window, per-subscription delivery queues, and streaming
//! call credits (`Credits`).
//!
//! Also the credits a Client grants a streaming call, which the protocol
//! server adds and the call takes.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_protocol::catalog::{Event, EventClass, Product, ProtocolVersion};
use goodfetch_protocol::connection::{EngineInstance, HelloResult, ProductVersion};
use goodfetch_protocol::events::{LastRead, Position, RESYNC, Resync};
use goodfetch_protocol::governor::SYSTEM_INFO;
use goodfetch_protocol::needs_you::{NEEDS_YOU_CHANGED, NeedsYouChange, NeedsYouItem};
use goodfetch_protocol::run::{Lifecycle, RUN_AXES_CHANGED, RunAxes, RunId};
use serde::{Serialize, Serializer};
use serde_json::value::RawValue;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::sync::Mutex;
use crate::tasks::TaskOwner;

/// How many commands wait for the stream's actor before their senders wait.
const COMMANDS: usize = 1024;

/// The most credits a streaming call holds unspent; a grant past it is
/// capped.
const MAX_CREDITS: usize = 1 << 20;

/// How big the stream's buffers are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventsOptions {
    /// How many lossless events a subscription's queue holds before it
    /// falls behind to an `events.resync`.
    pub queue: usize,
    /// How many of the last lossless events the engine keeps for a
    /// subscription that resumes.
    pub retained: usize,
}

impl Default for EventsOptions {
    fn default() -> Self {
        Self {
            queue: 64,
            retained: 4096,
        }
    }
}

/// Active scopes (such as a page held in a Human pause) whose events are
/// withheld from Clients acting for a model (ADR 0092).
#[derive(Debug, Default)]
struct HeldScopes {
    /// Active holds per scope: `(depth, withheld_count)`.
    scopes: Mutex<BTreeMap<Arc<str>, (usize, u64)>>,
}

impl HeldScopes {
    fn hold(&self, scope: Arc<str>) -> u64 {
        let mut scopes = self.scopes.lock();
        scopes
            .entry(scope)
            .and_modify(|(depth, _)| *depth += 1)
            .or_insert((1, 0))
            .1
    }

    fn is_held(&self, scope: &str) -> bool {
        let scopes = self.scopes.lock();
        !scopes.is_empty() && scopes.contains_key(scope)
    }

    fn record_withheld(&self, scope: &str) {
        if let Some((_, withheld)) = self.scopes.lock().get_mut(scope) {
            *withheld += 1;
        }
    }

    fn total(&self, scope: &str) -> u64 {
        self.scopes
            .lock()
            .get(scope)
            .map_or(0, |(_, withheld)| *withheld)
    }

    fn release(&self, scope: &str) -> u64 {
        let Some(mut scopes) = self.scopes.lock_on_drop() else {
            return 0;
        };
        let Some((depth, withheld)) = scopes.get_mut(scope) else {
            return 0;
        };
        *depth = depth.saturating_sub(1);
        let count = *withheld;
        if *depth == 0 {
            scopes.remove(scope);
        }
        count
    }
}

/// Keeps a scope's events withheld from Clients acting for a model while a
/// Human pause or person control holds that page or Session (ADRs 0092, 0151).
/// Dropping it releases the hold.
pub struct ModelScopeHold {
    held: Arc<HeldScopes>,
    scope: Arc<str>,
    since_count: crate::sync::AtomicU64,
    released: bool,
}

impl ModelScopeHold {
    /// Returns how many events on this scope have been withheld from model
    /// Clients since this hold started or was last taken (ADR 0151).
    #[must_use]
    pub fn withheld(&self) -> u64 {
        if self.released {
            0
        } else {
            self.held
                .total(&self.scope)
                .saturating_sub(self.since_count.load(crate::sync::Ordering::Acquire))
        }
    }

    /// Atomically returns and resets how many events on this scope were
    /// withheld from model Clients since this hold started or was last taken,
    /// keeping the hold active without affecting concurrent holds on the same
    /// scope (ADR 0151).
    #[must_use]
    pub fn take_withheld(&self) -> u64 {
        if self.released {
            return 0;
        }
        let now = self.held.total(&self.scope);
        let prev = self.since_count.swap(now, crate::sync::Ordering::AcqRel);
        now.saturating_sub(prev)
    }

    /// Releases the hold and returns how many events on this scope were
    /// withheld from model Clients while it was active (since last taken).
    pub fn finish(mut self) -> u64 {
        self.released = true;
        let total = self.held.release(&self.scope);
        total.saturating_sub(self.since_count.load(crate::sync::Ordering::Acquire))
    }
}

impl Drop for ModelScopeHold {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.held.release(&self.scope);
        }
    }
}

/// The engine's event stream: a handle to its actor, which any task may
/// clone.
#[derive(Clone, Debug)]
pub struct Events {
    commands: mpsc::Sender<Command>,
    instance: EngineInstance,
    work: CountedWork,
    /// Whether the stream holds a subscription, as its actor last said.
    subscribed: watch::Receiver<bool>,
    /// Whether the stream holds any non-model subscription, as its actor last
    /// said.
    non_model_subscribed: watch::Receiver<bool>,
    /// Whether the stream holds any model subscription, as its actor last said.
    model_subscribed: watch::Receiver<bool>,
    /// Scopes currently withheld from Clients acting for a model.
    held_from_models: Arc<HeldScopes>,
}

/// One event as a stream holds and sends it, an `EventEnvelope` on the
/// wire.
#[derive(Clone, Debug, Serialize)]
pub struct Envelope {
    /// Its position.
    pub position: Position,
    /// The catalog's name of the event.
    pub event: &'static str,
    /// Its payload.
    pub data: EventData,
    /// For a telemetry event, how many of the same kind and scope it
    /// replaced unsent.
    #[serde(skip_serializing_if = "is_zero")]
    pub dropped: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes a reference"
)]
fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// An event's payload, encoded once: each copy shares it, and each line
/// that carries it copies it without encoding it again.
#[derive(Clone, Debug)]
pub struct EventData(Arc<RawValue>);

impl EventData {
    /// `data`, encoded, the event's one encode counted on `work` (ADR
    /// 0140's E1).
    pub fn encode(data: &impl Serialize, work: &CountedWork) -> Self {
        work.count(Row::MessageEncodes);
        let data = serde_json::value::to_raw_value(data)
            .expect("invariant: an event's payload encodes as JSON");
        Self(Arc::from(data))
    }

    /// Its JSON text.
    pub fn json(&self) -> &str {
        self.0.get()
    }
}

impl Serialize for EventData {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

/// One subscription to the stream, as the call that reads it holds it;
/// dropping it ends the subscription.
#[derive(Debug)]
pub(crate) struct Subscription {
    id: u64,
    events: Events,
    _alive: oneshot::Sender<()>,
}

/// The credits a Client grants one streaming call with `$/credit`.
#[derive(Clone, Debug)]
pub(crate) struct Credits(Arc<Semaphore>);

enum Command {
    Publish(Publish),
    Subscribe {
        after: Option<LastRead>,
        run: Option<Arc<str>>,
        system_info: bool,
        for_model: bool,
        alive: oneshot::Receiver<()>,
        answer: oneshot::Sender<u64>,
    },
    Take {
        subscription: u64,
        most: usize,
        answer: oneshot::Sender<Vec<Envelope>>,
    },
    Unsubscribe(u64),
}

/// Scope carried on a [`Publish`] command: lossless events move unique
/// ownership into [`Retained`] without an `Arc` refcount header, while
/// telemetry events share one `Arc<str>` across subscriber coalescing maps.
enum EventScope {
    Owned(Box<str>),
    Shared(Arc<str>),
}

impl EventScope {
    fn as_str(&self) -> &str {
        match self {
            Self::Owned(scope) => scope,
            Self::Shared(scope) => scope,
        }
    }

    fn into_owned(self) -> Box<str> {
        match self {
            Self::Owned(scope) => scope,
            Self::Shared(scope) => Box::from(scope.as_ref()),
        }
    }

    fn into_shared(self) -> Arc<str> {
        match self {
            Self::Owned(scope) => Arc::from(scope),
            Self::Shared(scope) => scope,
        }
    }
}

/// Payload delivered to non-model subscribers (`!for_model`).
enum NonModelPayload {
    /// Encoded payload delivered to non-model subscribers.
    Encoded(EventData),
    /// No non-model payload was encoded (no non-model subscriber existed at
    /// publish time); racing non-model subscribers are skipped.
    OmitForNonModels,
}

/// Payload delivered to subscribers acting for a model (`for_model`).
enum ModelPayload {
    /// Same payload as non-model subscribers (ordinary `publish`).
    Same,
    /// Model-redacted payload encoded for `for_model` subscribers.
    Redacted(EventData),
    /// No model payload was encoded (no model subscriber existed at publish
    /// time); racing `for_model` subscribers must be skipped and never fall
    /// back to unredacted data.
    OmitForModels,
}

struct Publish {
    event: &'static Event,
    scope: Option<EventScope>,
    coalesce_key: Option<Arc<str>>,
    data: NonModelPayload,
    model_data: ModelPayload,
    fold: Option<Fold>,
    accepted: oneshot::Sender<()>,
}

/// What a lossless event changes of the state a resync gives.
enum Fold {
    Axes(RunAxes),
    NeedsYou(Box<NeedsYouChange>),
}

/// The state a resync gives: the axes of every live Run the stream has
/// reported, and every item of "Needs you" it lists. A Run leaves it as it
/// ends, its axes in the Run index, so an engine that runs Run after Run
/// keeps none of theirs for its life (#1768).
#[derive(Default)]
struct Snapshot {
    runs: BTreeMap<RunId, RunAxes>,
    needs_you: BTreeMap<String, NeedsYouItem>,
}

impl Snapshot {
    fn fold(&mut self, fold: Fold) {
        match fold {
            Fold::Axes(axes) if axes.lifecycle == Lifecycle::Running => {
                self.runs.insert(axes.run_id.clone(), axes);
            }
            Fold::Axes(axes) => {
                self.runs.remove(&axes.run_id);
            }
            Fold::NeedsYou(change) => match *change {
                NeedsYouChange::Listed { item } => {
                    self.needs_you.insert(item.id.clone(), item);
                }
                NeedsYouChange::Removed { id, .. } => {
                    self.needs_you.remove(&id);
                }
            },
        }
    }

    fn run_of_needs_you(&self, id: &str) -> Option<&RunId> {
        self.needs_you.get(id).and_then(|item| item.run.as_ref())
    }

    fn resync(&self, run: Option<&str>) -> Resync {
        let mut needs_you: Vec<NeedsYouItem> = self
            .needs_you
            .values()
            .filter(|item| {
                run.is_none_or(|wanted| item.run.as_ref().is_some_and(|id| id.as_str() == wanted))
            })
            .cloned()
            .collect();
        needs_you.sort_by(|left, right| (left.since, &left.id).cmp(&(right.since, &right.id)));
        let runs = match run {
            Some(wanted) => self
                .runs
                .values()
                .filter(|axes| axes.run_id.as_str() == wanted)
                .cloned()
                .collect(),
            None => self.runs.values().cloned().collect(),
        };
        Resync { runs, needs_you }
    }
}

impl Events {
    /// Starts the stream's actor as a task of `owner`, its positions those
    /// of `instance`, each encode of an event counted on `work`.
    pub(crate) fn start(
        options: EventsOptions,
        instance: EngineInstance,
        owner: &TaskOwner,
        work: CountedWork,
    ) -> Self {
        let (commands, mailbox) = mpsc::channel(COMMANDS);
        let (subscribed, followed) = watch::channel(false);
        let (non_model_subscribed, followed_non_model) = watch::channel(false);
        let (model_subscribed, followed_model) = watch::channel(false);
        let held_from_models = Arc::new(HeldScopes::default());
        let stream = Stream {
            options,
            instance: instance.clone(),
            last: 0,
            floor: 0,
            retained: VecDeque::new(),
            snapshot: Snapshot::default(),
            subscriptions: BTreeMap::new(),
            next_subscription: 0,
            work: work.clone(),
            subscribed,
            non_model_subscribed,
            model_subscribed,
            held_from_models: Arc::clone(&held_from_models),
        };
        let token = owner.token().clone();
        owner.spawn(async move {
            tokio::select! {
                () = stream.run(mailbox) => {}
                () = token.cancelled() => {}
            }
        });
        Self {
            commands,
            instance,
            work,
            subscribed: followed,
            non_model_subscribed: followed_non_model,
            model_subscribed: followed_model,
            held_from_models,
        }
    }

    /// Withholds events scoped to `scope` (such as a Page ID) from Clients
    /// acting for a model until the returned hold finishes or drops (ADR 0092).
    pub fn hold_scope_from_models(&self, scope: &str) -> ModelScopeHold {
        let scope: Arc<str> = Arc::from(scope);
        let start = self.held_from_models.hold(Arc::clone(&scope));
        ModelScopeHold {
            held: Arc::clone(&self.held_from_models),
            scope,
            since_count: crate::sync::AtomicU64::new(start),
            released: false,
        }
    }

    /// The [`LastRead`] position on this engine instance at `position`.
    pub(crate) fn last_read_at(&self, position: Position) -> LastRead {
        LastRead {
            engine_instance: self.instance.clone(),
            position,
        }
    }

    /// Builds a [`HelloResult`] stamped with this stream's engine instance.
    pub(crate) fn hello_result(
        &self,
        protocol_version: ProtocolVersion,
        product: Product,
        product_version: ProductVersion,
        max_calls_in_flight: Option<std::num::NonZero<u64>>,
    ) -> HelloResult {
        HelloResult {
            protocol_version,
            product,
            product_version,
            engine_instance: self.instance.clone(),
            private_endpoint: None,
            max_calls_in_flight,
            // The Connection fills them once its settings resolve.
            timeouts: Vec::new(),
        }
    }

    /// Whether the stream holds a subscription. With none, a telemetry
    /// event reaches no queue and is not kept, so its producer may leave
    /// its payload unbuilt. A subscription counts from before its
    /// [`subscribe`](Self::subscribe) is answered, so what is published
    /// once it is answered reaches it; one still on its way to the stream
    /// when this is read starts with the next event, as one that opens
    /// just after a publish does.
    pub fn subscribed(&self) -> bool {
        *self.subscribed.borrow()
    }

    /// Publishes `event`, with `data` as its payload; `scope` (such as a
    /// Run ID) tells telemetry events of the same kind apart, which
    /// coalesce only within one scope.
    ///
    /// It answers once the stream has given the event its position, which
    /// no subscriber's queue delays: a full queue falls behind instead.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the event was sent still publishes it.
    pub async fn publish(&self, event: &'static Event, scope: Option<&str>, data: &impl Serialize) {
        if event.class == EventClass::Telemetry
            && let Some(scope) = scope
            && self.held_from_models.is_held(scope)
            && !*self.non_model_subscribed.borrow()
        {
            if *self.subscribed.borrow() {
                self.held_from_models.record_withheld(scope);
            }
            return;
        }
        let scope = scope.map(|scope| match event.class {
            EventClass::Lossless => EventScope::Owned(Box::from(scope)),
            EventClass::Telemetry => EventScope::Shared(Arc::from(scope)),
        });
        self.send(
            event,
            scope,
            None,
            NonModelPayload::Encoded(EventData::encode(data, &self.work)),
            ModelPayload::Same,
            None,
        )
        .await;
    }

    /// Like [`Self::publish`] for [`EventClass::Telemetry`] events, delivering
    /// `model_data` to subscribers acting for a model while encoding each
    /// variant only when that subscriber class is present (ADR 0092, ADR 0151).
    ///
    /// `scope` is matched against Run-filtered subscriptions (`run_id`), while
    /// `coalesce_key` (falling back to `scope` when `None`) scopes telemetry
    /// coalescing (e.g. per `SessionId` within a Run).
    ///
    /// Explicitly rejects [`EventClass::Lossless`] events so unredacted
    /// payloads are never retained in the lossless window.
    ///
    /// # Cancel safety
    ///
    /// As [`Events::publish`]'s.
    pub async fn publish_with_model_redaction(
        &self,
        event: &'static Event,
        scope: Option<&str>,
        coalesce_key: Option<&str>,
        data: &impl Serialize,
        model_data: &impl Serialize,
    ) {
        if event.class != EventClass::Telemetry {
            tracing::error!(
                event = event.name,
                "publish_with_model_redaction only supports telemetry events; dropping lossless event"
            );
            return;
        }
        let non_model_subscribed = *self.non_model_subscribed.borrow();
        let model_subscribed = *self.model_subscribed.borrow();
        if let Some(scope) = scope
            && self.held_from_models.is_held(scope)
            && !non_model_subscribed
        {
            if *self.subscribed.borrow() {
                self.held_from_models.record_withheld(scope);
            }
            return;
        }
        if !non_model_subscribed && !model_subscribed {
            return;
        }
        let scope = scope.map(|scope| EventScope::Shared(Arc::from(scope)));
        let coalesce_key = coalesce_key.map(Arc::from);
        let non_model_payload = if non_model_subscribed {
            NonModelPayload::Encoded(EventData::encode(data, &self.work))
        } else {
            NonModelPayload::OmitForNonModels
        };
        let model_payload = if model_subscribed {
            ModelPayload::Redacted(EventData::encode(model_data, &self.work))
        } else {
            ModelPayload::OmitForModels
        };
        self.send(
            event,
            scope,
            coalesce_key,
            non_model_payload,
            model_payload,
            None,
        )
        .await;
    }

    /// Publishes a Run's axes as `run.axes_changed`, which a resync then
    /// reports.
    ///
    /// # Cancel safety
    ///
    /// As [`Events::publish`]'s.
    pub(crate) async fn publish_axes(&self, axes: RunAxes) {
        let data = EventData::encode(&axes, &self.work);
        let scope = Some(EventScope::Owned(Box::from(axes.run_id.as_str())));
        self.send(
            &RUN_AXES_CHANGED,
            scope,
            None,
            NonModelPayload::Encoded(data),
            ModelPayload::Same,
            Some(Fold::Axes(axes)),
        )
        .await;
    }

    /// Publishes a change of "Needs you" as `needs_you.changed`, which a
    /// resync then reports.
    ///
    /// # Cancel safety
    ///
    /// As [`Events::publish`]'s.
    pub(crate) async fn publish_needs_you(&self, change: NeedsYouChange) {
        let data = EventData::encode(&change, &self.work);
        self.send(
            &NEEDS_YOU_CHANGED,
            None,
            None,
            NonModelPayload::Encoded(data),
            ModelPayload::Same,
            Some(Fold::NeedsYou(Box::new(change))),
        )
        .await;
    }

    async fn send(
        &self,
        event: &'static Event,
        scope: Option<EventScope>,
        coalesce_key: Option<Arc<str>>,
        data: NonModelPayload,
        model_data: ModelPayload,
        fold: Option<Fold>,
    ) {
        let (accepted, acceptance) = oneshot::channel();
        let publish = Publish {
            event,
            scope,
            coalesce_key,
            data,
            model_data,
            fold,
            accepted,
        };
        if self.commands.send(Command::Publish(publish)).await.is_ok() {
            let _ = self.answered(acceptance).await;
        }
    }

    /// The stream's answer to a command sent to it, `None` once the stream
    /// has stopped. Its end, not only the answer, ends the wait: a command
    /// sent under a permit taken just before the stream stopped lands after
    /// its mailbox was emptied, where the stream never reads it and the
    /// channel keeps it, its answer's sender with it, while any handle
    /// lives, such as the waiting caller's own.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses the answer.
    async fn answered<T>(&self, answer: oneshot::Receiver<T>) -> Option<T> {
        tokio::select! {
            biased;
            answered = answer => answered.ok(),
            () = self.commands.closed() => None,
        }
    }

    /// Opens a subscription filtered to `run` (or all events when `None`),
    /// resuming after `after` (or starting with the next event when `None`);
    /// `None` once the stream has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after it was sent opens a subscription the
    /// stream ends at its next event.
    pub(crate) async fn subscribe_for_run(
        &self,
        after: Option<LastRead>,
        run: Option<RunId>,
        system_info: bool,
        for_model: bool,
    ) -> Option<Subscription> {
        let (alive, watched) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        self.commands
            .send(Command::Subscribe {
                after,
                run: run.map(|id| Arc::from(id.as_str())),
                system_info,
                for_model,
                alive: watched,
                answer,
            })
            .await
            .ok()?;
        let id = self.answered(answered).await?;
        Some(Subscription {
            id,
            events: self.clone(),
            _alive: alive,
        })
    }
}

impl Subscription {
    /// Waits for at least one event, and takes at most `most`, in the
    /// order of their positions; `None` once the stream has stopped.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses the events it took; drop it only with the
    /// subscription.
    pub(crate) async fn next(&mut self, most: usize) -> Option<Vec<Envelope>> {
        let (answer, answered) = oneshot::channel();
        self.events
            .commands
            .send(Command::Take {
                subscription: self.id,
                most: most.max(1),
                answer,
            })
            .await
            .ok()?;
        self.events.answered(answered).await
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        // A full mailbox has commands the actor reads, and each one makes
        // it find this subscription gone, so a failed send loses nothing.
        let _ = self.events.commands.try_send(Command::Unsubscribe(self.id));
    }
}

impl Credits {
    /// No credits yet.
    pub(crate) fn new() -> Self {
        Self(Arc::new(Semaphore::new(0)))
    }

    /// Adds `credits`, capped so that at most [`MAX_CREDITS`] stay unspent.
    pub(crate) fn grant(&self, credits: u32) {
        let room = MAX_CREDITS.saturating_sub(self.0.available_permits());
        let credits = usize::try_from(credits).unwrap_or(usize::MAX).min(room);
        self.0.add_permits(credits);
    }

    /// Waits for at least one credit, and spends at most `most`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future spends nothing.
    pub(crate) async fn spend(&self, most: usize) -> usize {
        let Ok(first) = self.0.acquire().await else {
            return 0;
        };
        first.forget();
        let more = self.0.available_permits().min(most.saturating_sub(1));
        let more = u32::try_from(more).unwrap_or(u32::MAX);
        if more > 0
            && let Ok(permits) = self.0.try_acquire_many(more)
        {
            permits.forget();
            return 1 + usize::try_from(more).unwrap_or(0);
        }
        1
    }

    /// Spends at most `most` available credits without waiting; returns `0`
    /// when no credit is available.
    #[must_use]
    pub(crate) fn try_spend(&self, most: usize) -> usize {
        if most == 0 {
            return 0;
        }
        loop {
            let take = self.0.available_permits().min(most);
            let take = u32::try_from(take).unwrap_or(u32::MAX);
            if take == 0 {
                return 0;
            }
            match self.0.try_acquire_many(take) {
                Ok(permits) => {
                    permits.forget();
                    return usize::try_from(take).unwrap_or(0);
                }
                Err(tokio::sync::TryAcquireError::Closed) => return 0,
                Err(tokio::sync::TryAcquireError::NoPermits) => {}
            }
        }
    }

    /// Gives back `credits` spent on nothing.
    pub(crate) fn refund(&self, credits: usize) {
        self.0.add_permits(credits);
    }
}

/// Key for coalescing telemetry events per `(event name, optional scope)`.
type TelemetryKey = (&'static str, Option<Arc<str>>);

/// One subscription's queue.
struct Queue {
    lossless: VecDeque<Envelope>,
    /// Whether it fell behind, or started behind: its next take starts with
    /// `events.resync`, and it queues no lossless event until then.
    behind: bool,
    telemetry: BTreeMap<TelemetryKey, Envelope>,
    waiting: Option<(usize, oneshot::Sender<Vec<Envelope>>)>,
    alive: oneshot::Receiver<()>,
    /// Optional Run filter (`GET /v1/events?run=<id>`).
    run: Option<Arc<str>>,
    /// Whether it takes `engine.system_info`.
    system_info: bool,
    /// Whether the subscribing Client acts for a model (ADR 0092).
    for_model: bool,
}

impl Queue {
    fn matches(&self, scope: Option<&str>) -> bool {
        match &self.run {
            Some(wanted) => scope == Some(wanted.as_ref()),
            None => true,
        }
    }
    fn is_gone(&mut self) -> bool {
        matches!(
            self.alive.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        )
    }

    fn is_empty(&self) -> bool {
        !self.behind && self.lossless.is_empty() && self.telemetry.is_empty()
    }

    /// Takes at most `most` events, in the order of their positions.
    fn take(&mut self, most: usize) -> Vec<Envelope> {
        let mut telemetry: Vec<(Position, TelemetryKey)> = self
            .telemetry
            .iter()
            .map(|(key, envelope)| (envelope.position, key.clone()))
            .collect();
        telemetry.sort_unstable();
        let mut telemetry = VecDeque::from(telemetry);
        let mut taken = Vec::new();
        while taken.len() < most {
            let lossless = self.lossless.front().map(|envelope| envelope.position);
            let coalesced = telemetry.front().map(|(position, _)| *position);
            let next = match (lossless, coalesced) {
                (Some(lossless), Some(coalesced)) if coalesced < lossless => None,
                (Some(_), _) => self.lossless.pop_front(),
                (None, _) => None,
            };
            if let Some(envelope) = next {
                taken.push(envelope);
                continue;
            }
            let Some((_, key)) = telemetry.pop_front() else {
                break;
            };
            if let Some(envelope) = self.telemetry.remove(&key) {
                taken.push(envelope);
            }
        }
        taken
    }
}

/// One retained lossless event and its scope (such as a Run ID) for
/// Run-filtered resume (`GET /v1/events?run=<id>&after=<position>`).
///
/// Kept compact — without [`Envelope`]'s telemetry-only `dropped` count, with
/// a thin [`Event`] pointer and a uniquely owned scope — so the Daemon's full
/// 4,096-event window holds well under 1 MB (#1782).
struct Retained {
    position: Position,
    event: &'static Event,
    data: EventData,
    scope: Option<Box<str>>,
    /// Whether this event was published while its scope was held from model
    /// Clients (ADR 0092).
    withheld_from_models: bool,
}

impl Retained {
    fn to_envelope(&self) -> Envelope {
        Envelope {
            position: self.position,
            event: self.event.name,
            data: self.data.clone(),
            dropped: 0,
        }
    }
}

/// The actor's state.
struct Stream {
    options: EventsOptions,
    /// The engine instance whose positions it gives.
    instance: EngineInstance,
    /// The last position given.
    last: u64,
    /// The last position no longer kept: a subscription may resume after
    /// any position from it to `last`.
    floor: u64,
    retained: VecDeque<Retained>,
    snapshot: Snapshot,
    subscriptions: BTreeMap<u64, Queue>,
    next_subscription: u64,
    /// Where each `events.resync` it encodes counts.
    work: CountedWork,
    /// Tells [`Events::subscribed`] whether `subscriptions` holds one.
    subscribed: watch::Sender<bool>,
    /// Tells [`Events::publish`] whether `subscriptions` holds a non-model
    /// subscriber.
    non_model_subscribed: watch::Sender<bool>,
    /// Tells [`Events::publish_with_model_redaction`] whether `subscriptions`
    /// holds a model subscriber.
    model_subscribed: watch::Sender<bool>,
    /// Scopes currently withheld from Clients acting for a model.
    held_from_models: Arc<HeldScopes>,
}

impl Stream {
    async fn run(mut self, mut mailbox: mpsc::Receiver<Command>) {
        while let Some(command) = mailbox.recv().await {
            match command {
                Command::Publish(publish) => self.accept(publish),
                Command::Subscribe {
                    after,
                    run,
                    system_info,
                    for_model,
                    alive,
                    answer,
                } => {
                    let id = self.subscribe(after, run, system_info, for_model, alive);
                    // Before the answer: its caller, once answered, finds
                    // the stream subscribed.
                    self.tell_subscribed();
                    if answer.send(id).is_err() {
                        self.subscriptions.remove(&id);
                    }
                }
                Command::Take {
                    subscription,
                    most,
                    answer,
                } => {
                    if let Some(queue) = self.subscriptions.get_mut(&subscription) {
                        queue.waiting = Some((most, answer));
                        serve(queue, &mut self.last, &self.snapshot, &self.work);
                    }
                }
                Command::Unsubscribe(subscription) => {
                    self.subscriptions.remove(&subscription);
                }
            }
            self.subscriptions.retain(|_, queue| !queue.is_gone());
            self.tell_subscribed();
        }
    }

    /// Tells [`Events::subscribed`] whether it holds a subscription now,
    /// when that changed.
    fn tell_subscribed(&self) {
        let subscribed = !self.subscriptions.is_empty();
        self.subscribed
            .send_if_modified(|told| std::mem::replace(told, subscribed) != subscribed);
        let non_model = self.subscriptions.values().any(|queue| !queue.for_model);
        self.non_model_subscribed
            .send_if_modified(|told| std::mem::replace(told, non_model) != non_model);
        let model = self.subscriptions.values().any(|queue| queue.for_model);
        self.model_subscribed
            .send_if_modified(|told| std::mem::replace(told, model) != model);
    }

    fn accept(&mut self, publish: Publish) {
        let Publish {
            event,
            scope,
            coalesce_key,
            data,
            model_data,
            fold,
            accepted,
        } = publish;
        let opted_in = event.name == SYSTEM_INFO.name;
        if opted_in && !self.subscriptions.values().any(|queue| queue.system_info) {
            // Nobody takes it: it gets no position.
            let _ = accepted.send(());
            return;
        }
        let effective_scope: Option<EventScope> = scope.or_else(|| match fold.as_ref() {
            Some(Fold::NeedsYou(change)) => match change.as_ref() {
                NeedsYouChange::Listed { item } => item
                    .run
                    .as_ref()
                    .map(|run| EventScope::Owned(Box::from(run.as_str()))),
                NeedsYouChange::Removed { id, .. } => self
                    .snapshot
                    .run_of_needs_you(id)
                    .map(|run| EventScope::Owned(Box::from(run.as_str()))),
            },
            _ => None,
        });
        let withheld = effective_scope
            .as_ref()
            .is_some_and(|scope| self.held_from_models.is_held(scope.as_str()));
        let position = next_position(&mut self.last);
        match event.class {
            EventClass::Lossless => {
                let (NonModelPayload::Encoded(data), ModelPayload::Same) = (data, model_data)
                else {
                    tracing::error!(
                        event = event.name,
                        "lossless event cannot carry a split model-redaction payload"
                    );
                    let _ = accepted.send(());
                    return;
                };
                self.accept_lossless(
                    position,
                    event,
                    data,
                    effective_scope.map(EventScope::into_owned),
                    fold,
                    withheld,
                );
            }
            EventClass::Telemetry => {
                let shared_scope = effective_scope.map(EventScope::into_shared);
                self.accept_telemetry(
                    position,
                    event,
                    &data,
                    &model_data,
                    shared_scope.as_ref(),
                    coalesce_key.as_ref(),
                    opted_in,
                    withheld,
                );
            }
        }
        let _ = accepted.send(());
    }

    fn accept_lossless(
        &mut self,
        position: Position,
        event: &'static Event,
        data: EventData,
        effective_scope: Option<Box<str>>,
        fold: Option<Fold>,
        withheld: bool,
    ) {
        if let Some(fold) = fold {
            self.snapshot.fold(fold);
        }
        let mut withheld_from_any_model = false;
        let scope_str = effective_scope.as_deref();
        for (id, queue) in &mut self.subscriptions {
            if queue.behind || !queue.matches(scope_str) {
                continue;
            }
            if withheld && queue.for_model {
                withheld_from_any_model = true;
                continue;
            }
            if queue.lossless.len() >= self.options.queue {
                tracing::debug!(
                    subscription = id,
                    "a subscription fell behind: its next take is a resync"
                );
                queue.lossless.clear();
                queue.behind = true;
                continue;
            }
            queue.lossless.push_back(Envelope {
                position,
                event: event.name,
                data: data.clone(),
                dropped: 0,
            });
            serve(queue, &mut self.last, &self.snapshot, &self.work);
        }
        if withheld_from_any_model && let Some(scope) = scope_str {
            self.held_from_models.record_withheld(scope);
        }
        // The oldest goes before the newest is kept, so the window
        // never holds one event more than it keeps, and its buffer
        // never doubles past it (#1782).
        while self.retained.len() >= self.options.retained
            && let Some(gone) = self.retained.pop_front()
        {
            self.floor = gone.position.0;
        }
        if self.options.retained == 0 {
            self.floor = position.0;
        } else {
            self.retained.push_back(Retained {
                position,
                event,
                data,
                scope: effective_scope,
                withheld_from_models: withheld,
            });
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "dispatches telemetry payloads per subscriber class with distinct match scope and coalesce key"
    )]
    fn accept_telemetry(
        &mut self,
        position: Position,
        event: &'static Event,
        non_model_data: &NonModelPayload,
        model_data: &ModelPayload,
        effective_scope: Option<&Arc<str>>,
        coalesce_key: Option<&Arc<str>>,
        opted_in: bool,
        withheld: bool,
    ) {
        let mut withheld_from_any_model = false;
        let scope_str = effective_scope.map(Arc::as_ref);
        let key_scope = coalesce_key.or(effective_scope);
        for queue in self
            .subscriptions
            .values_mut()
            .filter(|queue| (!opted_in || queue.system_info) && queue.matches(scope_str))
        {
            if withheld && queue.for_model {
                withheld_from_any_model = true;
                continue;
            }
            let data = if queue.for_model {
                match model_data {
                    ModelPayload::Same => match non_model_data {
                        NonModelPayload::Encoded(data) => data.clone(),
                        NonModelPayload::OmitForNonModels => continue,
                    },
                    ModelPayload::Redacted(redacted) => redacted.clone(),
                    ModelPayload::OmitForModels => continue,
                }
            } else {
                match non_model_data {
                    NonModelPayload::Encoded(data) => data.clone(),
                    NonModelPayload::OmitForNonModels => continue,
                }
            };
            let key = (event.name, key_scope.cloned());
            let dropped = queue
                .telemetry
                .get(&key)
                .map_or(0, |unsent| unsent.dropped + 1);
            queue.telemetry.insert(
                key,
                Envelope {
                    position,
                    event: event.name,
                    data,
                    dropped,
                },
            );
            serve(queue, &mut self.last, &self.snapshot, &self.work);
        }
        if withheld_from_any_model && let Some(scope) = scope_str {
            self.held_from_models.record_withheld(scope);
        }
    }

    fn subscribe(
        &mut self,
        after: Option<LastRead>,
        run: Option<Arc<str>>,
        system_info: bool,
        for_model: bool,
        alive: oneshot::Receiver<()>,
    ) -> u64 {
        let id = self.next_subscription;
        self.next_subscription += 1;
        let mut queue = Queue {
            lossless: VecDeque::new(),
            behind: false,
            telemetry: BTreeMap::new(),
            waiting: None,
            alive,
            run,
            system_info,
            for_model,
        };
        match after {
            None => {}
            Some(LastRead {
                engine_instance,
                position: Position(after),
            }) if engine_instance == self.instance && (self.floor..=self.last).contains(&after) => {
                let retained: Vec<Envelope> = self
                    .retained
                    .iter()
                    .filter(|item| {
                        item.position.0 > after
                            && queue.matches(item.scope.as_deref())
                            && !(queue.for_model && item.withheld_from_models)
                    })
                    .map(Retained::to_envelope)
                    .collect();
                queue.lossless.extend(retained);
            }
            Some(_) => queue.behind = true,
        }
        self.subscriptions.insert(id, queue);
        id
    }
}

/// The position after `last`, which it becomes.
fn next_position(last: &mut u64) -> Position {
    *last += 1;
    Position(*last)
}

/// Answers the queue's waiting take, if any, once it has an event; a queue
/// behind first takes `events.resync`, at the next position, with the axes
/// of every live Run and every item of "Needs you" in `snapshot`.
fn serve(queue: &mut Queue, last: &mut u64, snapshot: &Snapshot, work: &CountedWork) {
    if queue.is_empty() {
        return;
    }
    if let Some((most, answer)) = queue.waiting.take() {
        if queue.behind {
            let resync = snapshot.resync(queue.run.as_deref());
            queue.lossless.push_back(Envelope {
                position: next_position(last),
                event: RESYNC.name,
                data: EventData::encode(&resync, work),
                dropped: 0,
            });
            queue.behind = false;
        }
        let taken = queue.take(most);
        // A take whose reader is gone ends with its subscription.
        let _ = answer.send(taken);
    }
}

#[cfg(test)]
mod tests;
