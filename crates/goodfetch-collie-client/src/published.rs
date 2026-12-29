//! The Connection's own Subscription (ADRs 0031 and 0081): one
//! `events.subscribe`, sent with its credits when the first reader of the
//! events the engine publishes on its event stream joins, such as a
//! Session's stream, and cancelled once the last leaves; the next to join
//! sends another. A task on the Connection's tracker reads it and hands
//! each event to the readers that take it, those of its name whose payload
//! names their handle. An event's credit goes back as soon as the task
//! hears it, since each reader's own queue takes it or loses it: a queue
//! holds at most the Connection's [`ListenerQueue`] unread, and past it the
//! reader loses each event of its own until it read those it held, then
//! ends with `listener_events_lost`, so an unread stream slows no other.
//! Should the Subscription still fall behind, the engine sends
//! `events.resync` rather than wait, and the events in between are gone,
//! which is logged.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::task::{Context, Poll};

use goodfetch_protocol::connection::EngineInstance;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::events::{
    EVENTS, EVENTS_SUBSCRIBE, EventBatch, EventsSubscribeParams, LastRead, RESYNC, StreamRedirect,
    SubscriptionEnded,
};
use goodfetch_protocol::run::RunId;
use goodfetch_rpc_client::redirect::stream_redirect_error_object;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::task::TaskTracker;

use crate::error::Error;
use crate::listener_queue::ListenerQueue;
use crate::logging;
use crate::redirect::{CloseOnDrop, RedirectSlot};
use crate::rpc::{CallFailure, CallId, Heard, Outgoing, OutgoingParams, Sender};
use crate::sync::{Mutex, MutexGuard};

/// The credits a stream of events grants when its call is sent, the
/// Subscription's or a call's own: at most this many of its events are
/// unsettled, those a call's own stream has not read, or those the
/// Subscription has not heard yet.
pub(crate) const CREDITS: u32 = 16;

/// How many of its events the program settles before the stream grants as
/// many again.
pub(crate) const REGRANT: u32 = 8;

/// What a reader hears of the Subscription.
#[derive(Debug)]
pub(crate) enum Taken {
    /// An event's payload it takes; its credit is already back.
    Event(Value),
    /// The Subscription ended without its cancel: the engine answered it,
    /// with the error that ended it, if one did.
    Ended(Option<Error>),
    /// Its queue was full, and it read every event it held: it lost this
    /// many of its own, and hears nothing more.
    Lost(u64),
}

/// What one reader takes: the events named `event` whose payload's
/// `field` is `id`, such as a page of its Session.
#[derive(Debug)]
pub(crate) struct Interest {
    pub(crate) event: &'static str,
    pub(crate) field: &'static str,
    pub(crate) id: Value,
}

/// The Connection's shared Subscriptions, keyed by optional `Run ID`
/// (`None` = local global, `Some(run_id)` = per-Run with single-hop
/// `StreamRedirect` support; ADR 0055).
#[derive(Clone, Debug)]
pub(crate) struct Published(Arc<Core>);

#[derive(Debug)]
struct Core {
    sender: Sender,
    redirect: RedirectSlot,
    engine_instance: Arc<Mutex<Option<EngineInstance>>>,
    /// How many events each reader's queue holds.
    bound: ListenerQueue,
    /// The runtime its task runs on, and the tracker it is spawned on.
    handle: Handle,
    tasks: TaskTracker,
    /// Active Subscriptions keyed by optional `Run ID` (`None` = global).
    current: Mutex<BTreeMap<Option<String>, Arc<Subscription>>>,
}

/// One `events.subscribe` in flight (either on the main Connection or on a
/// single-hop redirected temporary WebSocket).
#[derive(Debug)]
struct Subscription {
    /// Map key in `Core.current` (`None` for global, `Some(run_id)` per Run).
    key: Option<String>,
    /// Wakes its task to let go the readers marked [`Reader::finished`].
    finishing: Notify,
    /// How many events each reader's queue holds.
    bound: ListenerQueue,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    /// Active link carrying this Subscription's `events.subscribe` call.
    active_sender: Sender,
    /// Active `events.subscribe` call's id, once admitted.
    active_call: CallId,
    /// Whether `active_sender` is a temporary redirected sender that must be
    /// closed when the last reader leaves or the Connection closes.
    owns_sender: bool,
    readers: Vec<Reader>,
    /// The key the next reader gets.
    next_key: u64,
    /// The events settled since the last grant.
    settled: u32,
    /// Whether its last reader left, or it ended: it grants nothing more.
    stopped: bool,
    /// Dropped when its last reader leaves or the Connection closes, which
    /// stops its task immediately.
    stop: Option<oneshot::Sender<()>>,
}

#[derive(Debug)]
struct Reader {
    key: u64,
    interest: Interest,
    /// Whether its own call ended: the task lets it go once it handed the
    /// events heard before.
    finished: bool,
    taken: mpsc::UnboundedSender<Taken>,
    queue: Arc<Mutex<Queue>>,
}

/// What a reader's queue holds and lost, which the Subscription's task fills
/// and the reader's [`Received`] empties.
#[derive(Debug, Default)]
struct Queue {
    /// The events sent and not read yet.
    held: usize,
    /// The events lost since it was full.
    lost: u64,
}

/// What a reader reads of the Subscription: the events its queue holds,
/// then the end.
#[derive(Debug)]
pub(crate) struct Received {
    taken: mpsc::UnboundedReceiver<Taken>,
    queue: Arc<Mutex<Queue>>,
}

impl Received {
    /// The next thing the reader hears: an event, the end of the
    /// Subscription, or, once its queue lost events and it read every one
    /// it held, how many it lost; `None` once it left.
    pub(crate) fn poll_recv(&mut self, context: &mut Context<'_>) -> Poll<Option<Taken>> {
        let polled = self.taken.poll_recv(context);
        let mut queue = lock(&self.queue);
        match polled {
            Poll::Ready(Some(Taken::Event(data))) => {
                queue.held -= 1;
                Poll::Ready(Some(Taken::Event(data)))
            }
            Poll::Ready(Some(other)) => Poll::Ready(Some(other)),
            // Nothing more is sent once it lost one, so `held` at 0 means
            // it read every event it held.
            Poll::Ready(None) | Poll::Pending if queue.lost > 0 && queue.held == 0 => {
                let lost = std::mem::take(&mut queue.lost);
                Poll::Ready(Some(Taken::Lost(lost)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Reader {
    /// Queues `data`, unless its queue holds `bound` events or lost one
    /// already, which counts it lost. Sent under the queue's lock, so the reader never sees
    /// an event it holds missing.
    fn take(&self, data: &Value, bound: ListenerQueue) {
        let mut queue = lock(&self.queue);
        if queue.lost > 0 || queue.held >= bound.get() {
            queue.lost += 1;
            return;
        }
        // A reader that left hears nothing more.
        if self.taken.send(Taken::Event(data.clone())).is_ok() {
            queue.held += 1;
        }
    }
}

/// A reader's place on the Subscription: dropping it leaves, and the last
/// to leave cancels the Subscription.
#[derive(Debug)]
pub(crate) struct Membership {
    core: Arc<Core>,
    subscription: Arc<Subscription>,
    key: u64,
}

impl Membership {
    /// Leaves once the Subscription handed every event heard before this
    /// call, such as those the engine published before it answered the
    /// reader's own call: its receiver then ends.
    pub(crate) fn finish(&self) {
        self.subscription.finish(self.key);
    }
}

impl Drop for Membership {
    fn drop(&mut self) {
        self.subscription.leave(&self.core, self.key);
    }
}

impl Published {
    /// The shared Subscriptions of the Connection whose calls go through
    /// `sender`, whose tasks run on `handle`, tracked by `tasks`.
    pub(crate) fn new(
        sender: Sender,
        redirect: RedirectSlot,
        engine_instance: Arc<Mutex<Option<EngineInstance>>>,
        handle: Handle,
        tasks: TaskTracker,
        bound: ListenerQueue,
    ) -> Self {
        Self(Arc::new(Core {
            sender,
            redirect,
            engine_instance,
            bound,
            handle,
            tasks,
            current: Mutex::new(BTreeMap::new()),
        }))
    }

    /// What its calls go through.
    pub(crate) fn sender(&self) -> Sender {
        self.0.sender.clone()
    }

    /// Stops every active Subscription (including closing any temporary
    /// redirected `WebSockets`) when the Connection closes or drops.
    pub(crate) fn close(&self) {
        let Some(mut current) = self.0.current.lock_on_drop() else {
            return;
        };
        let active: Vec<Arc<Subscription>> = std::mem::take(&mut *current).into_values().collect();
        drop(current);
        for subscription in active {
            subscription.stop_for_close();
        }
    }

    /// Joins the reader of `interest` under `run_id` (`None` = local global
    /// Subscription; `Some(run_id)` = per-Run `events.subscribe { run_id }`),
    /// sending the Subscription with its credits when none is in flight for
    /// that key, before anything sent after this call.
    pub(crate) fn join(&self, run_id: Option<RunId>, interest: Interest) -> (Membership, Received) {
        // Unbounded, yet it holds at most `bound` events, which
        // [`Reader::take`] counts, and the end of the Subscription.
        #[expect(
            clippy::disallowed_methods,
            reason = "externally bounded by ListenerQueue credits counted in Reader::take (STYLE.md)"
        )]
        let (taken, receiver) = mpsc::unbounded_channel();
        let queue = Arc::new(Mutex::new(Queue::default()));
        let map_key = run_id.as_ref().map(|id| id.as_str().to_owned());
        let mut current = lock(&self.0.current);
        let subscription = Arc::clone(
            current
                .entry(map_key.clone())
                .or_insert_with(|| self.subscribe(map_key, run_id)),
        );
        let mut state = subscription.lock();
        let key = state.next_key;
        state.next_key += 1;
        state.readers.push(Reader {
            key,
            interest,
            finished: false,
            taken,
            queue: Arc::clone(&queue),
        });
        drop(state);
        drop(current);
        let membership = Membership {
            core: Arc::clone(&self.0),
            subscription,
            key,
        };
        (
            membership,
            Received {
                taken: receiver,
                queue,
            },
        )
    }

    /// Sends `events.subscribe` with its credits and starts the task that
    /// reads it.
    fn subscribe(&self, key: Option<String>, run_id: Option<RunId>) -> Arc<Subscription> {
        let (call, heard, replied) = open_subscribe_call(&self.0.sender, run_id.clone(), None);
        let (stop, stopped) = oneshot::channel();
        let subscription = Arc::new(Subscription {
            key,
            finishing: Notify::new(),
            bound: self.0.bound,
            state: Mutex::new(State {
                active_sender: self.0.sender.clone(),
                active_call: call,
                owns_sender: false,
                readers: Vec::new(),
                next_key: 0,
                settled: 0,
                stopped: false,
                stop: Some(stop),
            }),
        });
        let reading = read(
            Arc::clone(&self.0),
            Arc::clone(&subscription),
            run_id,
            heard,
            replied,
            stopped,
        );
        self.0.tasks.spawn_on(reading, &self.0.handle);
        subscription
    }
}

/// Sends `events.subscribe` on `sender` with optional `run_id` and `after`,
/// immediately granting [`CREDITS`].
fn open_subscribe_call(
    sender: &Sender,
    run_id: Option<RunId>,
    after: Option<LastRead>,
) -> (
    CallId,
    mpsc::Receiver<Heard>,
    oneshot::Receiver<Result<Value, CallFailure>>,
) {
    // The call's id, then at most a batch for each credit granted.
    let (notified, heard) = mpsc::channel(CREDITS as usize + 1);
    let (reply, replied) = oneshot::channel();
    let params = serde_json::to_value(EventsSubscribeParams {
        after,
        system_info: false,
        run_id,
    })
    .expect("invariant: `events.subscribe`'s params serialize");
    let call = sender.call_granting(
        Outgoing {
            method: Arc::from(EVENTS_SUBSCRIBE.name),
            params: OutgoingParams::Owned(params),
            timeout: None,
            reply,
            notified: Some(notified),
            on_sent: None,
            dispatched: None,
            streams_itself: true,
            resend: true,
        },
        CREDITS,
    );
    (call, heard, replied)
}

/// Reads `subscription` until its last reader leaves, or it ends: hands
/// each batch's events to their readers, follows a single-hop
/// `StreamRedirect` for Run-scoped Subscriptions carrying `after`, re-issues
/// on the main Connection if a redirected Subscription drops mid-stream,
/// lets a finished reader go once it handed what was heard before, and tells
/// them it ended.
#[expect(
    clippy::too_many_lines,
    reason = "single select loop owns the Subscription's redirect guard, last_read cursor, and mid-stream reissue state"
)]
async fn read(
    core: Arc<Core>,
    subscription: Arc<Subscription>,
    run_id: Option<RunId>,
    mut heard: mpsc::Receiver<Heard>,
    mut replied: oneshot::Receiver<Result<Value, CallFailure>>,
    mut stopped: oneshot::Receiver<()>,
) {
    let mut temp_guard: Option<CloseOnDrop> = None;
    let mut on_redirected_link = false;
    let mut received_on_redirect = false;
    let mut reissued_without_event = false;
    let mut active_instance = lock(&core.engine_instance).clone();
    let mut last_read: Option<LastRead> = None;

    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => {
                drop(temp_guard);
                return;
            }
            Some(heard_item) = heard.recv() => {
                if !on_redirected_link {
                    active_instance.clone_from(&lock(&core.engine_instance));
                }
                if let Some(pos) = subscription.hear(heard_item) {
                    if on_redirected_link {
                        received_on_redirect = true;
                        reissued_without_event = false;
                    }
                    if let Some(instance) = active_instance.as_ref() {
                        last_read = Some(LastRead {
                            engine_instance: instance.clone(),
                            position: pos,
                        });
                    }
                }
            }
            () = subscription.finishing.notified() => {
                let finished = subscription.finished();
                // Their calls' answers came after these on the Connection.
                while let Ok(heard_item) = heard.try_recv() {
                    if !on_redirected_link {
                        active_instance.clone_from(&lock(&core.engine_instance));
                    }
                    if let Some(pos) = subscription.hear(heard_item) {
                        if on_redirected_link {
                            received_on_redirect = true;
                            reissued_without_event = false;
                        }
                        if let Some(instance) = active_instance.as_ref() {
                            last_read = Some(LastRead {
                                engine_instance: instance.clone(),
                                position: pos,
                            });
                        }
                    }
                }
                for key in finished {
                    subscription.leave(&core, key);
                }
            }
            reply = &mut replied => {
                // Drain any event notifications buffered ahead of the final reply.
                while let Ok(heard_item) = heard.try_recv() {
                    if !on_redirected_link {
                        active_instance.clone_from(&lock(&core.engine_instance));
                    }
                    if let Some(pos) = subscription.hear(heard_item) {
                        if on_redirected_link {
                            received_on_redirect = true;
                            reissued_without_event = false;
                        }
                        if let Some(instance) = active_instance.as_ref() {
                            last_read = Some(LastRead {
                                engine_instance: instance.clone(),
                                position: pos,
                            });
                        }
                    }
                }
                match reply {
                    Ok(Ok(value)) => {
                        if let Ok(SubscriptionEnded {
                            redirect: Some(StreamRedirect { url, owner }),
                        }) = serde_json::from_value::<SubscriptionEnded>(value)
                        {
                            let redirect_err = Error::answered(stream_redirect_error_object(
                                run_id.as_ref().map(RunId::as_str),
                                &owner,
                                &url,
                                format!(
                                    "the event Subscription redirected to Group member `{owner}`"
                                ),
                            ));
                            if on_redirected_link || run_id.is_none() {
                                drop(temp_guard);
                                subscription.ended(&core, Some(redirect_err));
                                return;
                            }
                            let opened = tokio::select! {
                                biased;
                                _ = &mut stopped => {
                                    drop(temp_guard);
                                    return;
                                }
                                opened = core.redirect.open_channel_with_instance(
                                    &url,
                                    None,
                                    redirect_err,
                                ) => opened,
                            };
                            match opened {
                                Ok((guard, target_instance)) => {
                                    let (new_call, new_heard, new_replied) = open_subscribe_call(
                                        guard.sender(),
                                        run_id.clone(),
                                        last_read.clone(),
                                    );
                                    if !subscription.switch_link(
                                        guard.sender().clone(),
                                        new_call,
                                        true,
                                    ) {
                                        drop(guard);
                                        return;
                                    }
                                    temp_guard = Some(guard);
                                    heard = new_heard;
                                    replied = new_replied;
                                    on_redirected_link = true;
                                    received_on_redirect = false;
                                    active_instance = Some(target_instance);
                                    continue;
                                }
                                Err(error) => {
                                    drop(temp_guard);
                                    subscription.ended(&core, Some(error));
                                    return;
                                }
                            }
                        }
                        drop(temp_guard);
                        subscription.ended(&core, None);
                        return;
                    }
                    Ok(Err(failure)) => {
                        let error = failure.error;
                        if on_redirected_link
                            && run_id.is_some()
                            && !error.is_answer()
                            && matches!(
                                error.code(),
                                ErrorCode::CLOSED | ErrorCode::CONNECTION_LOST
                            )
                            && !core.sender.is_closed()
                            && (received_on_redirect || !reissued_without_event)
                        {
                            temp_guard = None;
                            reissued_without_event = !received_on_redirect;
                            on_redirected_link = false;
                            received_on_redirect = false;
                            active_instance.clone_from(&lock(&core.engine_instance));
                            let (new_call, new_heard, new_replied) = open_subscribe_call(
                                &core.sender,
                                run_id.clone(),
                                last_read.clone(),
                            );
                            if !subscription.switch_link(core.sender.clone(), new_call.clone(), false) {
                                core.sender.cancel_call(&new_call);
                                return;
                            }
                            heard = new_heard;
                            replied = new_replied;
                            continue;
                        }
                        drop(temp_guard);
                        subscription.ended(&core, Some(error));
                        return;
                    }
                    Err(_) => {
                        if on_redirected_link
                            && run_id.is_some()
                            && !core.sender.is_closed()
                            && (received_on_redirect || !reissued_without_event)
                        {
                            temp_guard = None;
                            reissued_without_event = !received_on_redirect;
                            on_redirected_link = false;
                            received_on_redirect = false;
                            active_instance.clone_from(&lock(&core.engine_instance));
                            let (new_call, new_heard, new_replied) = open_subscribe_call(
                                &core.sender,
                                run_id.clone(),
                                last_read.clone(),
                            );
                            if !subscription.switch_link(core.sender.clone(), new_call.clone(), false) {
                                core.sender.cancel_call(&new_call);
                                return;
                            }
                            heard = new_heard;
                            replied = new_replied;
                            continue;
                        }
                        drop(temp_guard);
                        subscription.ended(&core, Some(Error::closed()));
                        return;
                    }
                }
            }
        }
    }
}

impl Subscription {
    fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Switches the Subscription's active link/call (on `StreamRedirect` or
    /// mid-stream re-issue on primary), returning `false` if already stopped.
    fn switch_link(&self, sender: Sender, call: CallId, owns_sender: bool) -> bool {
        let mut state = self.lock();
        if state.stopped {
            return false;
        }
        state.active_sender = sender;
        state.active_call = call;
        state.owns_sender = owns_sender;
        state.settled = 0;
        true
    }

    /// Stops this Subscription when the owning Connection closes or drops.
    fn stop_for_close(&self) {
        let Some(mut state) = self.state.lock_on_drop() else {
            return;
        };
        if state.stopped {
            return;
        }
        state.stopped = true;
        state.active_sender.cancel_call(&state.active_call);
        if state.owns_sender {
            state.active_sender.close();
        }
        state.stop = None;
    }

    /// Marks the reader `key` finished, and wakes the task to let it go.
    fn finish(&self, key: u64) {
        let mut state = self.lock();
        if let Some(reader) = state.readers.iter_mut().find(|reader| reader.key == key) {
            reader.finished = true;
        }
        drop(state);
        self.finishing.notify_one();
    }

    /// The readers marked finished that have not left.
    fn finished(&self) -> Vec<u64> {
        let state = self.lock();
        let finished = state.readers.iter().filter(|reader| reader.finished);
        finished.map(|reader| reader.key).collect()
    }

    /// Lets the reader `key` go, if it has not left yet; the last to leave
    /// cancels it, closes any temporary redirected link, and stops its task.
    /// Safe to call from `Drop`: skips interrupted state without
    /// double-panicking when unwinding (ADR 0148).
    fn leave(&self, core: &Core, key: u64) {
        let Some(mut current) = core.current.lock_on_drop() else {
            return;
        };
        let Some(mut state) = self.state.lock_on_drop() else {
            return;
        };
        let Some(at) = state.readers.iter().position(|reader| reader.key == key) else {
            return;
        };
        // Dropped last, so that its stream ends after the cancel is queued.
        let _left = state.readers.swap_remove(at);
        // Others still read it, or it ended, and its task with it.
        if !state.readers.is_empty() || state.stopped {
            return;
        }
        state.stopped = true;
        // Cancelled in order: after its call and the calls queued before
        // the leave, such as its last reader's own, and before anything sent
        // after it, such as the next reader's Subscription, even while its
        // id is not heard yet.
        state.active_sender.cancel_call(&state.active_call);
        if state.owns_sender {
            state.active_sender.close();
        }
        state.stop = None;
        drop(state);
        if current
            .get(&self.key)
            .is_some_and(|held| std::ptr::eq(Arc::as_ptr(held), self))
        {
            current.remove(&self.key);
        }
    }

    /// Hands a batch's events to their readers, returning the position of the
    /// last event in the batch (if any) for `after: LastRead` tracking.
    fn hear(&self, heard: Heard) -> Option<goodfetch_protocol::events::Position> {
        match heard {
            Heard::Notified { method, params } if method == EVENTS => {
                match serde_json::from_value::<EventBatch>(params) {
                    Ok(batch) => {
                        let last_pos = batch.events.last().map(|envelope| envelope.position);
                        self.hand(batch);
                        last_pos
                    }
                    Err(error) => {
                        tracing::debug!(
                            target: logging::CLIENT,
                            %error,
                            "a batch of events that is no batch"
                        );
                        None
                    }
                }
            }
            Heard::Sent(_) | Heard::Notified { .. } => None,
        }
    }

    /// Settles each event of `batch`, then hands it to the readers that
    /// take it: their own queues take it or lose it, so no reader holds a
    /// credit back, and the credits go before any of its events is read.
    fn hand(&self, batch: EventBatch) {
        self.settle(batch.events.len());
        for envelope in batch.events {
            if envelope.event == RESYNC.name {
                tracing::warn!(
                    target: logging::CLIENT,
                    event = RESYNC.name,
                    "The Connection's Subscription fell behind: the events published since its last read are gone, so a Session's stream may have missed pages its `pages()` lists"
                );
            }
            let state = self.lock();
            for reader in &state.readers {
                if reader.interest.takes(&envelope.event, &envelope.data) {
                    reader.take(&envelope.data, self.bound);
                }
            }
        }
    }

    /// Counts `events` settled, and grants as many again for each
    /// [`REGRANT`] of them, unless it stopped.
    fn settle(&self, events: usize) {
        let mut state = self.lock();
        if state.stopped {
            return;
        }
        let events = u32::try_from(events).unwrap_or(u32::MAX);
        state.settled = state.settled.saturating_add(events);
        while state.settled >= REGRANT {
            state.settled -= REGRANT;
            if let Some(id) = state.active_call.get() {
                state.active_sender.credit(id, REGRANT);
            }
        }
    }

    /// The engine answered it: the next reader sends another, and each of
    /// its readers hears it, with `failure` if one ended it.
    fn ended(&self, core: &Core, failure: Option<Error>) {
        let mut current = lock(&core.current);
        if current
            .get(&self.key)
            .is_some_and(|held| std::ptr::eq(Arc::as_ptr(held), self))
        {
            current.remove(&self.key);
        }
        drop(current);
        let readers = {
            let mut state = self.lock();
            state.stopped = true;
            std::mem::take(&mut state.readers)
        };
        // The last reader gets the error itself, the others a copy.
        let last = readers.len().saturating_sub(1);
        let mut failure = failure;
        for (at, reader) in readers.into_iter().enumerate() {
            let told = if at == last {
                failure.take()
            } else {
                failure.as_ref().map(copied)
            };
            // One that lost events hears nothing more: once it read those
            // it held, it says what it lost.
            if lock(&reader.queue).lost == 0 {
                let _gone = reader.taken.send(Taken::Ended(told));
            }
        }
    }
}

impl Interest {
    /// Whether it takes the event `event` whose payload is `data`.
    fn takes(&self, event: &str, data: &Value) -> bool {
        event == self.event && data.get(self.field) == Some(&self.id)
    }
}

/// `error` again, for another reader: the engine's answer as it sent it,
/// or the close's own failure, `closed` or the close's cancellation.
fn copied(error: &Error) -> Error {
    if error.is_answer() || !error.is_ended_by_close() {
        Error::answered(error.to_object())
    } else if error.code() == ErrorCode::CLOSED {
        Error::closed()
    } else {
        Error::cancelled_by_close()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

#[cfg(test)]
mod tests;
