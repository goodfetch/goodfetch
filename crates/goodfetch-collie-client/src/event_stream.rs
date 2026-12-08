//! Rust's form of a listener (ADR 0081): an [`EventStream`] hands the
//! program the events one call streams, in order, as it reads them. The
//! call is sent when the method that returns the stream is called, not when
//! the stream is first polled, so nothing slips through before the first
//! read. It stays in flight, and the engine sends its events in `$/events`
//! batches under the credits the stream grants with `$/credit`: a credit
//! goes back only once the program has read the event, so an unread
//! lossless stream slows its producer (ADR 0024). The SDK keeps no queue:
//! at most the credits granted wait in the stream. Dropping the stream
//! cancels its call with `$/cancel`, without blocking and without a
//! warning (ADRs 0078, 0081).
//!
//! A Product's stream whose items are no event batches, such as
//! Foxhound's `run.records`, takes each from one notification of the
//! stream's own name, `$/record`, under the same credits, each item one
//! credit (ADR 0103): [`crate::ClientConnection::stream`] opens one.
//!
//! A stream of events the engine publishes on its event stream, such as a
//! Session's pages, gets them from the Connection's own Subscription
//! instead, which [`crate::published`] shares between such streams: its
//! call only arms the engine, and the stream joins the Subscription before
//! the call is sent and leaves it once dropped or ended. Its own queue
//! holds at most the Connection's [`crate::ListenerQueue`] unread events,
//! so a stream left unread slows no other: past it, the stream loses its
//! own events, hands those it held, then ends with `listener_events_lost`.
//!
//! A stream of events that open values with events of their own, such as
//! a page's `WebSocket` values, hands each value with its own stream of that
//! value's events, which the same call carries ([`opened`]).

mod opened;

use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use futures_util::StreamExt as _;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::events::{EVENTS, EventBatch, EventEnvelope, Position};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::error::Error;
use crate::logging;
use crate::published::{CREDITS, Interest, Membership, Published, REGRANT, Received, Taken};
use crate::redirect::{RedirectSlot, RedirectedStream};
use crate::rpc::{Heard, Outgoing, OutgoingParams, Sender};
use crate::trace_context;
pub(crate) use opened::Opens;
use opened::{Opened, Opening};

/// What a stream builds each event's payload into.
type Build<T> = Box<dyn Fn(Value) -> Result<T, Error> + Send + Sync>;

/// What a stream of opened values builds each opening payload, with the
/// stream of that value's own events, into.
type BuildOpened<T> = Box<dyn Fn(Value, EventStream<Value>) -> Result<T, Error> + Send + Sync>;

/// The events one call streams, read in order. One reader each: a second
/// reader calls the method again and gets its own call. It has its own
/// [`EventStream::next`] and implements [`futures_core::Stream`], so no
/// other crate is needed (ADR 0081, G7). Dropping it cancels its call,
/// without blocking and without a warning.
///
/// It ends, [`EventStream::next`] answering `None`, when its call does:
/// when its page or Session closes or its Run ends. A call that fails, such
/// as one whose value is closed or whose engine lost events past its
/// credits (`page_events_lost`), hands its error once, then ends. A
/// Session's stream that held as many unread events as the Connection's
/// [`crate::ListenerQueue`] loses its next ones, and once it handed those it
/// held, hands `listener_events_lost` naming how many it lost, then ends.
#[must_use = "a stream's call is sent when it is made; dropping it cancels the call"]
pub struct EventStream<T> {
    reads: Reads<T>,
}

/// What a stream reads, and what it builds of each item.
enum Reads<T> {
    /// The events of its own call or of the Subscription.
    Flow(Flow, Build<T>),
    /// The values its call's events open.
    Opening(Opening, BuildOpened<T>),
    /// One opened value's own events, which another stream's call carries.
    Opened(Opened, Build<T>),
    /// The items a Product's crate reads itself, from the engine's requests
    /// rather than from a call's events.
    Items(Items<T>),
}

/// The items of a stream a Product's crate reads itself.
type Items<T> = Pin<Box<dyn futures_core::Stream<Item = Result<T, Error>> + Send + Sync>>;

/// What a stream reads, whatever it builds of it.
struct Flow {
    /// The event it hands, such as `page.console`; the others its call
    /// streams take no more than their credit.
    event: &'static str,
    /// What the call hears; closed once its reply came.
    heard: mpsc::Receiver<Heard>,
    /// The call's reply, until it is read.
    reply: Option<oneshot::Receiver<Result<Value, Error>>>,
    /// The call's id, once it was sent.
    id: Option<i64>,
    /// Whether it handed its last item, after which it hands none.
    ended: bool,
    /// An error to hand before anything else: the call was never sent.
    refused: Option<Error>,
    sender: Sender,
    redirect_slot: RedirectSlot,
    source: Source,
    /// Saved `(method, params)` for a single `run_moved` redirect before any
    /// item is received (ADR 0055); `None` on non-daemon connections, after
    /// the first notification, or once a redirect has been attempted.
    redirect: Option<(Arc<str>, Arc<Value>)>,
    /// In-flight single-hop redirect opening a temporary WebSocket stream.
    redirecting: Option<oneshot::Receiver<Result<RedirectedStream, Error>>>,
    /// Whether `sender` is a temporary redirected sender that this stream owns
    /// and must close when it ends or drops.
    owns_sender: bool,
}

/// The batches a stream's own call streams.
#[derive(Default)]
struct Batches {
    /// The events of the batches heard that the program has not read.
    waiting: VecDeque<EventEnvelope>,
    /// The events read since the last grant.
    read: u32,
}

/// Where a stream's events come from.
enum Source {
    /// Its own call's batches.
    Own(Batches),
    /// The Connection's Subscription, which it joined before its call was
    /// sent.
    Published {
        /// Its place on the Subscription, until it leaves.
        membership: Option<Membership>,
        /// The events its queue holds, then its end.
        taken: Received,
    },
}

impl<T> fmt::Debug for EventStream<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("EventStream");
        match &self.reads {
            Reads::Flow(flow, _) => debug
                .field("event", &flow.event)
                .field("id", &flow.id)
                .field("ended", &flow.ended),
            Reads::Opening(opening, _) => debug.field("opening", opening),
            Reads::Opened(opened, _) => debug.field("opened", opened),
            Reads::Items(_) => debug.field("items", &"its crate's own"),
        }
        .finish_non_exhaustive()
    }
}

impl<T> EventStream<T> {
    /// Sends the call of `method` with `params`, which streams `event`
    /// among others, and returns its stream, which builds each payload
    /// with `build`; `params` that are an error, such as `closed` for a
    /// closed value, send nothing, and the stream hands that error once.
    pub(crate) fn open(
        sender: Sender,
        redirect_slot: RedirectSlot,
        method: &str,
        params: Result<Value, Error>,
        event: &'static str,
        build: Build<T>,
    ) -> Self {
        Self::open_with_sent(sender, redirect_slot, method, params, event, None, build)
    }

    /// As [`Self::open`], firing `on_sent` right after the call's wire line is
    /// enqueued so a waiter can start its trigger action in order (ADR 0080).
    pub(crate) fn open_with_sent(
        sender: Sender,
        redirect_slot: RedirectSlot,
        method: &str,
        params: Result<Value, Error>,
        event: &'static str,
        on_sent: Option<oneshot::Sender<()>>,
        build: Build<T>,
    ) -> Self {
        let source = Source::Own(Batches::default());
        let flow = Flow::open(
            sender,
            redirect_slot,
            method,
            params,
            event,
            source,
            on_sent,
        );
        Self {
            reads: Reads::Flow(flow, build),
        }
    }

    /// Sends the call of `method` with `params`, whose events open values
    /// as `opens` says, and returns its stream, which builds each opening
    /// payload, with the stream of that value's own events, each
    /// `{event, data}`, with `build`, firing `on_sent` right after the call's
    /// wire line is enqueued (ADR 0080). `params` that are an error send
    /// nothing, and the stream hands that error once.
    pub(crate) fn opening_with_sent(
        sender: Sender,
        redirect_slot: RedirectSlot,
        method: &str,
        params: Result<Value, Error>,
        opens: Opens,
        on_sent: Option<oneshot::Sender<()>>,
        build: BuildOpened<T>,
    ) -> Self {
        let source = Source::Own(Batches::default());
        let flow = Flow::open(
            sender,
            redirect_slot,
            method,
            params,
            opens.opener,
            source,
            on_sent,
        );
        Self {
            reads: Reads::Opening(Opening::new(flow, opens), build),
        }
    }

    /// Joins `published`, the Connection's Subscription, as the reader of
    /// the events `interest` names, then sends the call of `method` with
    /// `params`, which arms them, and returns its stream, which builds each
    /// payload with `build`; `params` that are an error send and join
    /// nothing, and the stream hands that error once.
    pub(crate) fn published(
        published: &Published,
        method: &str,
        params: Result<Value, Error>,
        interest: Interest,
        build: Build<T>,
    ) -> Self {
        let event = interest.event;
        let source = if params.is_ok() {
            let (membership, taken) = published.join(interest);
            Source::Published {
                membership: Some(membership),
                taken,
            }
        } else {
            Source::Own(Batches::default())
        };
        let flow = Flow::open(
            published.sender(),
            RedirectSlot::new(),
            method,
            params,
            event,
            source,
            None,
        );
        Self {
            reads: Reads::Flow(flow, build),
        }
    }

    /// The stream of what `items` hands, in order, for a Product's crate
    /// whose stream reads the engine's requests rather than a call's
    /// events, such as Foxhound's `run.crawl_requests()` (ADR 0093). It
    /// ends when `items` does, and dropping it drops `items`.
    pub fn from_items(
        items: impl futures_core::Stream<Item = Result<T, Error>> + Send + Sync + 'static,
    ) -> Self {
        Self {
            reads: Reads::Items(Box::pin(items)),
        }
    }

    /// The stream that hands `map` of each of this one's items.
    pub(crate) fn map<U>(self, map: impl Fn(T) -> U + Send + Sync + 'static) -> EventStream<U>
    where
        T: 'static,
        U: 'static,
    {
        self.and_then(move |item| Ok(map(item)))
    }

    /// The stream that hands `then` of each of this one's items, an error
    /// as its item.
    pub(crate) fn and_then<U>(
        self,
        then: impl Fn(T) -> Result<U, Error> + Send + Sync + 'static,
    ) -> EventStream<U>
    where
        T: 'static,
        U: 'static,
    {
        let reads = match self.reads {
            Reads::Flow(flow, build) => {
                Reads::Flow(flow, Box::new(move |data| build(data).and_then(&then)))
            }
            Reads::Opening(opening, build) => Reads::Opening(
                opening,
                Box::new(move |data, opened| build(data, opened).and_then(&then)),
            ),
            Reads::Opened(opened, build) => {
                Reads::Opened(opened, Box::new(move |data| build(data).and_then(&then)))
            }
            Reads::Items(items) => {
                Reads::Items(Box::pin(items.map(move |item| item.and_then(&then))))
            }
        };
        EventStream { reads }
    }

    /// The next event, or `None` once the stream has ended. Goodfetch's
    /// own method, so the `futures` crate is never required (ADR 0081).
    ///
    /// # Errors
    ///
    /// An item is `internal` when an event does not fit its type, after
    /// which the stream goes on; `closed` when the value or the Connection
    /// is closed, the engine's error when the call fails, and
    /// `listener_events_lost` when a Session's stream lost events past its
    /// queue, after which it ends.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future before it completes loses no event.
    pub async fn next(&mut self) -> Option<Result<T, Error>> {
        poll_fn(|context| self.poll_item(context)).await
    }

    /// The next item, or `Pending` until one comes.
    fn poll_item(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<T, Error>>> {
        match &mut self.reads {
            Reads::Flow(flow, build) => flow
                .poll_payload(context)
                .map(|item| item.map(|payload| payload.and_then(&*build))),
            Reads::Opening(opening, build) => opening.poll_opened(context).map(|item| {
                item.map(|read| {
                    read.and_then(|(data, opened)| {
                        let events = EventStream {
                            reads: Reads::Opened(opened, Box::new(Ok)),
                        };
                        build(data, events)
                    })
                })
            }),
            Reads::Opened(opened, build) => {
                opened.poll_event(context).map(|item| item.map(&*build))
            }
            Reads::Items(items) => items.as_mut().poll_next(context),
        }
    }
}

impl Flow {
    /// Sends the call of `method` with `params`, whose sends it hears on
    /// `heard`, unless `params` is an error.
    fn open(
        sender: Sender,
        redirect_slot: RedirectSlot,
        method: &str,
        params: Result<Value, Error>,
        event: &'static str,
        source: Source,
        on_sent: Option<oneshot::Sender<()>>,
    ) -> Self {
        let (reply, replied) = oneshot::channel();
        let streams_itself = matches!(source, Source::Own(_));
        // The call's id, then at most a batch for each credit granted; a
        // published stream only hears its call's id.
        let capacity = if streams_itself {
            CREDITS as usize + 1
        } else {
            1
        };
        let (notified, heard) = mpsc::channel(capacity);
        let mut redirect = None;
        let refused = match params {
            Ok(mut params) => {
                trace_context::carry(&mut params, sender.trace_context());
                let method_arc: Arc<str> = Arc::from(method);
                let call_params = if streams_itself && redirect_slot.is_enabled() {
                    let shared = Arc::new(params);
                    redirect = Some((Arc::clone(&method_arc), Arc::clone(&shared)));
                    OutgoingParams::Shared(shared)
                } else {
                    OutgoingParams::Owned(params)
                };
                sender.call(Outgoing {
                    method: method_arc,
                    params: call_params,
                    timeout: None,
                    reply,
                    notified: Some(notified),
                    on_sent,
                    // A published stream's events come on the Connection's
                    // event stream, its call only arming them.
                    streams_itself,
                });
                None
            }
            Err(error) => Some(error),
        };
        Self {
            event,
            heard,
            reply: refused.is_none().then_some(replied),
            id: None,
            ended: false,
            refused,
            sender,
            redirect_slot,
            source,
            redirect,
            redirecting: None,
            owns_sender: false,
        }
    }

    /// The next payload, or `Pending` until one comes.
    fn poll_payload(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Value, Error>>> {
        if let Err(stop) = self.stopped() {
            return Poll::Ready(stop.map(Err));
        }
        if matches!(self.source, Source::Published { .. }) {
            self.poll_published(context)
        } else {
            self.poll_own(context)
        }
    }

    /// Whether the stream reads on from its call, or hands nothing more:
    /// its error once, or nothing once it ended.
    fn stopped(&mut self) -> Result<(), Option<Error>> {
        if self.ended {
            return Err(None);
        }
        if let Err(forked) = self.sender.ensure_opener() {
            self.ended = true;
            return Err(Some(forked));
        }
        match self.refused.take() {
            Some(error) => {
                self.ended = true;
                Err(Some(error))
            }
            None => Ok(()),
        }
    }

    /// The next payload of the call's own batches.
    fn poll_own(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Value, Error>>> {
        loop {
            let envelope = match self.poll_heard(context) {
                Poll::Ready(Some(Ok(envelope))) => envelope,
                Poll::Ready(Some(Err(error))) => return Poll::Ready(Some(Err(error))),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            };
            self.settle();
            if envelope.event == self.event {
                return Poll::Ready(Some(Ok(envelope.data)));
            }
        }
    }

    /// The next event of the call's own batches, whatever it is, which the
    /// reader settles once it is handed or passed over.
    fn poll_envelope(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<EventEnvelope, Error>>> {
        if let Err(stop) = self.stopped() {
            return Poll::Ready(stop.map(Err));
        }
        self.poll_heard(context)
    }

    /// Counts an event of the call's own batches as read, and grants
    /// [`REGRANT`] more credits once that many were. An ended call takes
    /// none: the values it opened still hand the events they hold.
    fn settle(&mut self) {
        let Source::Own(batches) = &mut self.source else {
            return;
        };
        if self.ended {
            return;
        }
        batches.read += 1;
        if batches.read == REGRANT {
            batches.read = 0;
            credit(&self.sender, self.id, REGRANT);
        }
    }

    /// The next event the call's own batches hold or bring, unsettled, or
    /// the call's end.
    fn poll_heard(
        &mut self,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<EventEnvelope, Error>>> {
        if !matches!(self.source, Source::Own(_)) {
            return Poll::Ready(None);
        }
        loop {
            if let Some(rx) = self.redirecting.as_mut() {
                match Pin::new(rx).poll(context) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(Ok(redirected))) => {
                        self.redirecting = None;
                        self.sender = redirected.sender;
                        self.heard = redirected.heard;
                        self.reply = Some(redirected.reply);
                        self.id = None;
                        self.owns_sender = true;
                        continue;
                    }
                    Poll::Ready(Ok(Err(error))) => {
                        self.redirecting = None;
                        self.ended = true;
                        return Poll::Ready(Some(Err(error)));
                    }
                    Poll::Ready(Err(_)) => {
                        self.redirecting = None;
                        self.ended = true;
                        return Poll::Ready(Some(Err(Error::closed())));
                    }
                }
            }
            if let Source::Own(batches) = &mut self.source
                && let Some(envelope) = batches.waiting.pop_front()
            {
                return Poll::Ready(Some(Ok(envelope)));
            }
            match self.heard.poll_recv(context) {
                // Its first credits go once it was sent, which the
                // program's first read polls for.
                Poll::Ready(Some(Heard::Sent(id))) => {
                    self.id = Some(id);
                    credit(&self.sender, self.id, CREDITS);
                }
                Poll::Ready(Some(Heard::Notified { method, params })) if method == EVENTS => {
                    self.redirect = None;
                    if let Source::Own(batches) = &mut self.source {
                        match serde_json::from_value::<EventBatch>(params) {
                            Ok(batch) => batches.waiting.extend(batch.events),
                            Err(error) => tracing::debug!(
                                target: logging::CLIENT,
                                %error,
                                "a batch of events that is no batch"
                            ),
                        }
                    }
                }
                // A sequence's item, one in each notification of its own
                // name, as `run.records`'s `$/record`.
                Poll::Ready(Some(Heard::Notified { method, params })) if method == self.event => {
                    self.redirect = None;
                    if let Source::Own(batches) = &mut self.source {
                        batches.waiting.push_back(EventEnvelope {
                            position: Position::default(),
                            event: method,
                            data: params,
                            dropped: 0,
                        });
                    }
                }
                Poll::Ready(Some(Heard::Notified { .. })) => {
                    self.redirect = None;
                }
                // Its reply came, or the Connection ended: follow a single
                // `run_moved` redirect if no item was received yet, else end.
                Poll::Ready(None) => match self.poll_end_or_redirect(context) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(EndOrRedirect::Redirected) => {}
                    Poll::Ready(EndOrRedirect::Ended(failure)) => {
                        return Poll::Ready(failure.map(Err));
                    }
                },
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    /// The next payload the Subscription hands: the stream ends when its
    /// call does, once the events taken before are read, or when the
    /// Subscription does.
    fn poll_published(&mut self, context: &mut Context<'_>) -> Poll<Option<Result<Value, Error>>> {
        // The call's id is all it hears.
        while let Poll::Ready(Some(heard)) = self.heard.poll_recv(context) {
            if let Heard::Sent(id) = heard {
                self.id = Some(id);
            }
        }
        loop {
            let Source::Published { membership, taken } = &mut self.source else {
                return Poll::Ready(None);
            };
            match taken.poll_recv(context) {
                Poll::Ready(Some(Taken::Event(data))) => {
                    return Poll::Ready(Some(Ok(data)));
                }
                // It read what it held: it leaves, and says what it lost.
                Poll::Ready(Some(Taken::Lost(lost))) => {
                    self.end();
                    return Poll::Ready(Some(Err(Error::listener_events_lost(self.event, lost))));
                }
                Poll::Ready(Some(Taken::Ended(failure))) => {
                    self.end();
                    return Poll::Ready(failure.map(Err));
                }
                // It left, and read every event it took before.
                Poll::Ready(None) => {
                    self.ended = true;
                    return Poll::Ready(None);
                }
                Poll::Pending => {}
            }
            // Its call ended: it waits for the Subscription to let it go.
            let Some(reply) = self.reply.as_mut() else {
                return Poll::Pending;
            };
            let replied = match Pin::new(reply).poll(context) {
                Poll::Ready(replied) => replied,
                Poll::Pending => return Poll::Pending,
            };
            self.reply = None;
            match replied {
                // Its call ended: the events published before its answer
                // are still handed, then its receiver ends.
                Ok(Ok(_)) => {
                    if let Some(membership) = membership {
                        membership.finish();
                    }
                }
                Ok(Err(error)) => {
                    self.leave();
                    self.ended = true;
                    return Poll::Ready(Some(Err(error)));
                }
                Err(_) => {
                    self.leave();
                    self.ended = true;
                    return Poll::Ready(Some(Err(Error::closed())));
                }
            }
        }
    }

    /// Ends the stream with its call's reply, or starts a single-hop
    /// `run_moved` redirect when the call failed before yielding any item.
    fn poll_end_or_redirect(&mut self, context: &mut Context<'_>) -> Poll<EndOrRedirect> {
        let Some(reply) = self.reply.as_mut() else {
            self.ended = true;
            if self.owns_sender {
                self.sender.close();
            }
            return Poll::Ready(EndOrRedirect::Ended(None));
        };
        let replied = match Pin::new(reply).poll(context) {
            Poll::Ready(replied) => replied,
            Poll::Pending => return Poll::Pending,
        };
        self.reply = None;
        if let Ok(Err(error)) = replied {
            let error = if error.code() == ErrorCode::RUN_MOVED
                && let Some(advertise_url) = error.detail_text("advertise_url").map(str::to_owned)
                && let Some((method, params)) = self.redirect.take()
            {
                match self.redirect_slot.spawn_stream_redirect(
                    advertise_url,
                    method,
                    params,
                    CREDITS as usize + 1,
                    error,
                ) {
                    Ok(rx) => {
                        self.redirecting = Some(rx);
                        return Poll::Ready(EndOrRedirect::Redirected);
                    }
                    Err(error) => error,
                }
            } else {
                error
            };
            self.ended = true;
            if self.owns_sender {
                self.sender.close();
            }
            return Poll::Ready(EndOrRedirect::Ended(Some(error)));
        }
        self.ended = true;
        if self.owns_sender {
            self.sender.close();
        }
        match replied {
            Ok(Ok(_)) => Poll::Ready(EndOrRedirect::Ended(None)),
            Ok(Err(_)) => unreachable!("handled above"),
            Err(_) => Poll::Ready(EndOrRedirect::Ended(Some(Error::closed()))),
        }
    }

    /// Cancels the call unless it ended. A call not sent yet is never
    /// sent: the closed stream tells the Connection that no one reads it.
    fn cancel(&mut self) {
        // Ended, or never sent: nothing to cancel.
        if self.reply.take().is_none() {
            return;
        }
        self.heard.close();
        while self.id.is_none() {
            match self.heard.try_recv() {
                Ok(Heard::Sent(id)) => self.id = Some(id),
                Ok(Heard::Notified { .. }) => {}
                Err(_) => break,
            }
        }
        if let Some(id) = self.id {
            self.sender.cancel(id);
        }
    }

    /// Leaves the Subscription, if it joined it.
    fn leave(&mut self) {
        if let Source::Published { membership, .. } = &mut self.source {
            drop(membership.take());
        }
    }

    /// Ends the stream before its call does: cancels the call and leaves
    /// the Subscription.
    fn end(&mut self) {
        self.cancel();
        self.leave();
        self.ended = true;
    }
}

/// Outcome of polling a finished stream call's reply.
enum EndOrRedirect {
    Redirected,
    Ended(Option<Error>),
}

/// Grants the call `id`, once it was sent, `credits` more events.
fn credit(sender: &Sender, id: Option<i64>, credits: u32) {
    if let Some(id) = id {
        sender.credit(id, credits);
    }
}

impl<T> futures_core::Stream for EventStream<T> {
    type Item = Result<T, Error>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll_item(context)
    }
}

impl Drop for Flow {
    /// Cancels the call unless it ended, without blocking and without a
    /// warning, then leaves the Subscription, which its last reader
    /// cancels, and closes any temporary redirected sender this stream owns.
    fn drop(&mut self) {
        self.cancel();
        self.leave();
        if self.owns_sender {
            self.sender.close();
        }
    }
}

/// C-SEND-SYNC: a stream moves into a spawned task, and any
/// `futures_core::Stream` consumer reads it (ADR 0081).
const _: () = {
    const fn send_static_stream<T: Send + Sync + 'static + futures_core::Stream>() {}
    send_static_stream::<EventStream<Value>>();
};
