//! The engine's Crawl requests and Hook calls to one connection (ADRs 0093,
//! 0104 and 0112): the connection's streams of `crawl_request.handle` and
//! `crawl_hook.handle`, opened before its first crawl's start, which the
//! reader of each of its crawl Runs, its serve or its `run.crawl_requests()`,
//! reads its own Run's requests from. The reader that reads a stream keeps
//! another Run's requests aside for that Run's reader; none of them spawns a
//! task.

use std::collections::{HashMap, VecDeque};
use std::mem;
use std::pin::pin;
use std::sync::Arc;
#[cfg(feature = "test-util")]
use std::sync::atomic::Ordering;

use goodfetch_collie_client::{ClientConnection, Error, HandlerCall, HandlerRequests};
use goodfetch_protocol::foxhound::crawl::CRAWL_REQUEST_HANDLE;
use goodfetch_protocol::foxhound::hook::CRAWL_HOOK_HANDLE;
use goodfetch_protocol::run::RunId;
use tokio::sync::Notify;

#[cfg(feature = "test-util")]
use crate::sync::StaticAtomicU64;
use crate::sync::{Mutex, MutexGuard};

/// The Crawl requests and Hook calls of one connection.
#[derive(Debug, Default)]
pub(crate) struct CrawlRequests {
    requests: Demux,
    hooks: Demux,
}

#[derive(Debug, Default)]
struct Demux {
    state: Mutex<State>,
    /// Told when the stream opens, is given back or ends, when a request is
    /// kept aside for a Run, or when a Run's active reader count changes.
    changed: Notify,
}

#[derive(Debug, Default)]
struct State {
    stream: Stream,
    /// The requests read for a Run whose reader was not reading, by Run ID.
    kept: HashMap<String, VecDeque<HandlerCall>>,
    /// Active readers (`Crawl::serve` / `CrawlRun::crawl_requests`) per Run ID.
    readers: HashMap<String, usize>,
    /// Active `CrawlRun::stop` calls awaiting their reply per Run ID.
    stopping: HashMap<String, usize>,
    /// One slot per active `run_handler` or `run_hook` call (ADR 0105).
    /// Registering the ID reserves its delivery even before the caller reads.
    #[cfg(feature = "test-util")]
    registered: HashMap<String, Option<HandlerCall>>,
}

impl State {
    fn has_reader(&self, run_id: &str) -> bool {
        self.readers.get(run_id).is_some_and(|&count| count > 0)
    }

    fn should_drop_unserved(&self, run_id: &str) -> bool {
        !self.has_reader(run_id) && self.stopping.get(run_id).is_some_and(|&count| count > 0)
    }

    /// Return unclaimed calls for disposal outside the lock.
    fn keep_for_run(&mut self, call: HandlerCall) -> Option<HandlerCall> {
        let Some(id) = run_of(&call) else {
            return Some(call);
        };
        if self.should_drop_unserved(id) {
            return Some(call);
        }
        self.kept.entry(id.to_owned()).or_default().push_back(call);
        None
    }

    fn decrement(counts: &mut HashMap<String, usize>, run_id: &str) -> bool {
        let Some(count) = counts.get_mut(run_id) else {
            return true;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            counts.remove(run_id);
            true
        } else {
            false
        }
    }
}

/// Where one connection stream is.
#[derive(Debug, Default)]
enum Stream {
    /// Not opened yet: no crawl was started on the connection.
    #[default]
    Unopened,
    /// Waiting for a reader to read it.
    Idle(HandlerRequests),
    /// A reader is reading it.
    Reading,
    /// The connection ended.
    Ended,
}

/// Marks one active reader (`Crawl::serve` or `CrawlRun::crawl_requests`) for
/// `run_id`. When the last reader for `run_id` drops, any requests kept aside
/// for `run_id` are dropped outside the lock (`call_cancelled { by: "program" }`)
/// and waiting stop-drainers are notified.
pub(crate) struct ReaderGuard {
    requests: Arc<CrawlRequests>,
    run_id: RunId,
}

impl ReaderGuard {
    pub(crate) fn requests(&self) -> &Arc<CrawlRequests> {
        &self.requests
    }

    pub(crate) fn run_id(&self) -> &RunId {
        &self.run_id
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.requests.requests.leave_reader(&self.run_id);
        self.requests.hooks.leave_reader(&self.run_id);
    }
}

/// Marks one active `CrawlRun::stop` call for `run_id` while it awaits its reply.
struct StoppingGuard<'a> {
    demux: &'a Demux,
    run_id: &'a RunId,
}

impl Drop for StoppingGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut state) = self.demux.state.lock_on_drop() {
            State::decrement(&mut state.stopping, self.run_id.as_str());
        }
    }
}

impl CrawlRequests {
    /// Opens the request and hook streams once, before the connection's first
    /// crawl starts, so none of its requests is answered with the method error.
    ///
    /// # Errors
    ///
    /// `closed` once the connection has ended.
    pub(crate) fn open(&self, connection: &ClientConnection) -> Result<(), Error> {
        self.requests.open(connection, CRAWL_REQUEST_HANDLE.name)?;
        self.hooks.open(connection, CRAWL_HOOK_HANDLE.name)?;
        Ok(())
    }

    /// Registers an active reader for `run_id` until the returned guard drops.
    pub(crate) fn enter(self: &Arc<Self>, run_id: &RunId) -> ReaderGuard {
        self.requests.enter_reader(run_id);
        self.hooks.enter_reader(run_id);
        ReaderGuard {
            requests: Arc::clone(self),
            run_id: run_id.clone(),
        }
    }

    /// The next Crawl request of the Run `run_id`, or `None` once the
    /// connection has ended and none is kept for it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no request: the stream it read is given
    /// back, and the requests it read are kept for their Runs.
    pub(crate) async fn next(&self, run_id: &RunId) -> Option<HandlerCall> {
        self.requests.next(Recipient::Run(run_id.as_str())).await
    }

    /// The next Hook call of the Run `run_id`, or `None` once the connection
    /// has ended and none is kept for it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no call: the stream it read is given back,
    /// and the calls it read are kept for their Runs.
    pub(crate) async fn next_hook(&self, run_id: &RunId) -> Option<HandlerCall> {
        self.hooks.next(Recipient::Run(run_id.as_str())).await
    }

    /// Drains and drops unread Crawl requests and Hook calls for `run_id`
    /// whenever no reader is active for it, returning them as
    /// `call_cancelled { by: "program" }` so `run.stop` does not wait for
    /// `timeout.close` on a request the engine re-leased after `serve` was
    /// dropped. Requests for other Runs stay queued (unless those Runs are
    /// also stopping unserved), and an active reader for `run_id` keeps every
    /// one of its requests.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future decrements `stopping[run_id]` (removing the entry at
    /// zero) and returns each `HandlerRequests` to `Stream::Idle`, notifying
    /// waiters without losing requests queued for other Runs.
    pub(crate) async fn drain_while_unserved(&self, run_id: &RunId) {
        let ((), ()) = tokio::join!(
            self.requests.drain_while_unserved(run_id),
            self.hooks.drain_while_unserved(run_id),
        );
    }

    /// Reserve a delivery on the right stream before sending its RPC.
    #[cfg(feature = "test-util")]
    pub(crate) fn register(
        &self,
        connection: &ClientConnection,
        kind: Invocation,
    ) -> Result<Registration<'_>, Error> {
        static NEXT_HANDLER: StaticAtomicU64 = StaticAtomicU64::new(1);
        static NEXT_HOOK: StaticAtomicU64 = StaticAtomicU64::new(1);

        self.open(connection)?;
        let (owner, counter) = match kind {
            Invocation::Handler => (&self.requests, &NEXT_HANDLER),
            Invocation::Hook => (&self.hooks, &NEXT_HOOK),
        };
        let request_id = format!(
            "{}-{}",
            kind.prefix(),
            counter.fetch_add(1, Ordering::Relaxed)
        );
        owner.state().registered.insert(request_id.clone(), None);
        Ok(Registration {
            owner,
            request_id,
            kind,
        })
    }
}

impl Demux {
    fn open(&self, connection: &ClientConnection, method: &'static str) -> Result<(), Error> {
        let opened = {
            let mut state = self.state();
            if matches!(state.stream, Stream::Unopened) {
                state.stream = Stream::Idle(connection.handler_requests(method)?);
                true
            } else {
                false
            }
        };
        if opened {
            self.changed.notify_waiters();
        }
        Ok(())
    }

    fn enter_reader(&self, run_id: &RunId) {
        {
            let mut state = self.state();
            *state.readers.entry(run_id.as_str().to_owned()).or_default() += 1;
        }
        self.changed.notify_waiters();
    }

    fn leave_reader(&self, run_id: &RunId) {
        let kept = {
            let Some(mut state) = self.state.lock_on_drop() else {
                return;
            };
            if State::decrement(&mut state.readers, run_id.as_str()) {
                state.kept.remove(run_id.as_str())
            } else {
                None
            }
        };
        drop(kept);
        self.changed.notify_waiters();
    }

    async fn next(&self, recipient: Recipient<'_>) -> Option<HandlerCall> {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let taken = {
                let mut state = self.state();
                if let Some(call) = recipient.take_kept(&mut state) {
                    return Some(call);
                }
                match mem::replace(&mut state.stream, Stream::Reading) {
                    Stream::Idle(requests) => Some(requests),
                    Stream::Reading => None,
                    ended @ (Stream::Unopened | Stream::Ended) => {
                        state.stream = ended;
                        return None;
                    }
                }
            };
            match taken {
                Some(requests) => {
                    let reader = Reader {
                        requests: Some(requests),
                        owner: self,
                    };
                    if let Some(call) = reader.read_until_matching(recipient).await {
                        return Some(call);
                    }
                }
                None => changed.await,
            }
        }
    }

    async fn drain_while_unserved(&self, run_id: &RunId) {
        {
            let mut state = self.state();
            *state
                .stopping
                .entry(run_id.as_str().to_owned())
                .or_default() += 1;
        }
        let _stopping = StoppingGuard {
            demux: self,
            run_id,
        };
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let (dropped, taken) = {
                let mut state = self.state();
                if state.has_reader(run_id.as_str()) {
                    (None, None)
                } else {
                    let dropped = state.kept.remove(run_id.as_str());
                    let taken = match mem::replace(&mut state.stream, Stream::Reading) {
                        Stream::Idle(requests) => Some(requests),
                        Stream::Reading => None,
                        Stream::Unopened => {
                            state.stream = Stream::Unopened;
                            None
                        }
                        Stream::Ended => {
                            state.stream = Stream::Ended;
                            drop(state);
                            drop(dropped);
                            return;
                        }
                    };
                    (dropped, taken)
                }
            };
            drop(dropped);
            match taken {
                Some(requests) => {
                    let mut reader = Reader {
                        requests: Some(requests),
                        owner: self,
                    };
                    loop {
                        let Some(rx) = reader.requests.as_mut() else {
                            return;
                        };
                        tokio::select! {
                            biased;
                            () = &mut changed => break,
                            next = rx.next() => match next {
                                None => {
                                    reader.requests = None;
                                    self.state().stream = Stream::Ended;
                                    return;
                                }
                                Some(call) => drop(self.route(call, None)),
                            }
                        }
                    }
                }
                None => changed.await,
            }
        }
    }

    /// An active correlation ID takes precedence over a matching Run ID.
    /// A stopping Run without a reader routes deliveries for others only.
    fn route(&self, call: HandlerCall, reader: Option<Recipient<'_>>) -> Option<HandlerCall> {
        #[cfg(feature = "test-util")]
        if let Some(id) = request_id_of(&call) {
            let mut state = self.state();
            if let Some(slot) = state.registered.get_mut(id) {
                if reader == Some(Recipient::Registered(id)) {
                    return Some(call);
                }
                let previous = slot.replace(call);
                drop(state);
                self.changed.notify_waiters();
                drop(previous);
                return None;
            }
        }
        if reader.is_some() && run_of(&call).map(Recipient::Run) == reader {
            return Some(call);
        }
        let dropped = self.state().keep_for_run(call);
        if dropped.is_none() {
            self.changed.notify_waiters();
        }
        None
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recipient<'a> {
    Run(&'a str),
    #[cfg(feature = "test-util")]
    Registered(&'a str),
}

impl Recipient<'_> {
    fn take_kept(self, state: &mut State) -> Option<HandlerCall> {
        match self {
            Self::Run(id) => state.kept.get_mut(id)?.pop_front(),
            #[cfg(feature = "test-util")]
            Self::Registered(id) => state.registered.get_mut(id)?.take(),
        }
    }
}

/// A reader's hold on the stream, which it gives back when dropped.
struct Reader<'a> {
    requests: Option<HandlerRequests>,
    owner: &'a Demux,
}

impl Reader<'_> {
    async fn read_until_matching(mut self, recipient: Recipient<'_>) -> Option<HandlerCall> {
        loop {
            let requests = self.requests.as_mut()?;
            let Some(call) = requests.next().await else {
                self.requests = None;
                self.owner.state().stream = Stream::Ended;
                return None;
            };
            if let Some(call) = self.owner.route(call, Some(recipient)) {
                return Some(call);
            }
        }
    }
}

#[cfg(feature = "test-util")]
#[derive(Clone, Copy)]
pub(crate) enum Invocation {
    Handler,
    Hook,
}

#[cfg(feature = "test-util")]
impl Invocation {
    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Self::Handler => "run-handler",
            Self::Hook => "run-hook",
        }
    }
}

#[cfg(feature = "test-util")]
pub(crate) struct Registration<'a> {
    owner: &'a Demux,
    request_id: String,
    kind: Invocation,
}

#[cfg(feature = "test-util")]
impl Registration<'_> {
    pub(crate) fn kind(&self) -> Invocation {
        self.kind
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Cancel safe. The reader returns its stream on drop and other
    /// registered deliveries stay with their own callers.
    pub(crate) async fn next(&mut self) -> Option<HandlerCall> {
        self.owner
            .next(Recipient::Registered(&self.request_id))
            .await
    }
}

#[cfg(feature = "test-util")]
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        if let Some(mut state) = self.owner.state.lock_on_drop() {
            let unclaimed = state.registered.remove(&self.request_id);
            drop(state);
            drop(unclaimed);
        }
    }
}

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        if let Some(mut state) = self.owner.state.lock_on_drop()
            && let Some(requests) = self.requests.take()
            && matches!(state.stream, Stream::Reading)
        {
            state.stream = Stream::Idle(requests);
        }
        self.owner.changed.notify_waiters();
    }
}

/// The Run ID a Crawl request names.
fn run_of(call: &HandlerCall) -> Option<&str> {
    call.param_str("run_id")
}

/// The crawl request ID carried inside `crawl_request.handle` params.
#[cfg(feature = "test-util")]
fn request_id_of(call: &HandlerCall) -> Option<&str> {
    call.params()
        .get("crawl_request")
        .and_then(|request| request.get("id"))
        .and_then(serde_json::Value::as_str)
}
