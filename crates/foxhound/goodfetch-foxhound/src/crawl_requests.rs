//! The engine's Crawl requests and Hook calls to one connection (ADRs 0093,
//! 0104 and 0112): the connection's streams of `crawl_request.handle` and
//! `crawl_hook.handle`, opened before its first crawl's start, which the
//! reader of each of its crawl Runs, its serve or its `run.crawl_requests()`,
//! reads its own Run's requests from. The reader that reads a stream keeps
//! another Run's requests aside for that Run's reader; none of them spawns a
//! task.

#[cfg(feature = "test-util")]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::mem;
use std::pin::pin;
use std::sync::Arc;

use goodfetch_collie_client::{ClientConnection, Error, HandlerCall, HandlerRequests};
use goodfetch_protocol::foxhound::crawl::CRAWL_REQUEST_HANDLE;
use goodfetch_protocol::foxhound::hook::CRAWL_HOOK_HANDLE;
use goodfetch_protocol::run::RunId;
use tokio::sync::Notify;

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
    /// Active `crawl.run_handler` correlation request IDs registered on this
    /// Connection so concurrent `run_handler` calls route strictly by ID.
    #[cfg(feature = "test-util")]
    run_handler_ids: HashSet<String>,
    /// The requests read for `crawl.run_handler` whose caller was not yet
    /// reading, keyed by correlation request ID.
    #[cfg(feature = "test-util")]
    run_handler_kept: HashMap<String, HandlerCall>,
}

impl State {
    fn has_reader(&self, run_id: &str) -> bool {
        self.readers.get(run_id).is_some_and(|&count| count > 0)
    }

    fn should_drop_unserved(&self, run_id: &str) -> bool {
        !self.has_reader(run_id) && self.stopping.get(run_id).is_some_and(|&count| count > 0)
    }

    /// Keeps `call` for its active `run_handler` caller or its Run, or returns
    /// it to be dropped outside the lock when it names no Run or belongs to a
    /// Run that is stopping with no active reader.
    fn route(&mut self, call: HandlerCall) -> Option<HandlerCall> {
        #[cfg(feature = "test-util")]
        if let Some(req_id) = request_id_of(&call)
            && self.run_handler_ids.contains(req_id)
        {
            self.run_handler_kept.insert(req_id.to_owned(), call);
            return None;
        }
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
        self.requests.next(run_id).await
    }

    /// The next Hook call of the Run `run_id`, or `None` once the connection
    /// has ended and none is kept for it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no call: the stream it read is given back,
    /// and the calls it read are kept for their Runs.
    pub(crate) async fn next_hook(&self, run_id: &RunId) -> Option<HandlerCall> {
        self.hooks.next(run_id).await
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

    /// Registers a `crawl.run_handler` correlation `request_id` before sending
    /// the RPC so incoming `crawl_request.handle` deliveries route strictly to
    /// this caller; dropping the returned guard unregisters it and discards
    /// any unclaimed delivery.
    #[cfg(feature = "test-util")]
    pub(crate) fn register_run_handler(&self, request_id: String) -> RunHandlerRegistration<'_> {
        self.requests.register_run_handler(request_id)
    }

    /// The next `crawl.run_handler` Crawl request matching `request_id`,
    /// or `None` once the connection has ended (ADR 0105).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no request: the stream it read is given back,
    /// and any requests read for other Runs or `run_handler` calls are kept
    /// aside.
    #[cfg(feature = "test-util")]
    pub(crate) async fn next_run_handler(&self, request_id: &str) -> Option<HandlerCall> {
        self.requests.next_run_handler(request_id).await
    }

    /// Registers a `crawl.run_hook` correlation `request_id` before sending
    /// the RPC so incoming `crawl_hook.handle` deliveries route strictly to
    /// this caller; dropping the returned guard unregisters it and discards
    /// any unclaimed delivery.
    #[cfg(feature = "test-util")]
    pub(crate) fn register_run_hook(&self, request_id: String) -> RunHandlerRegistration<'_> {
        self.hooks.register_run_handler(request_id)
    }

    /// The next `crawl.run_hook` Hook call matching `request_id`, or `None`
    /// once the connection has ended (ADR 0105).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses no call: the stream it read is given back,
    /// and any calls read for other Runs or `run_hook` callers are kept aside.
    #[cfg(feature = "test-util")]
    pub(crate) async fn next_run_hook(&self, request_id: &str) -> Option<HandlerCall> {
        self.hooks.next_run_handler(request_id).await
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

    async fn next(&self, run_id: &RunId) -> Option<HandlerCall> {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let taken = {
                let mut state = self.state();
                if let Some(call) = state
                    .kept
                    .get_mut(run_id.as_str())
                    .and_then(VecDeque::pop_front)
                {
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
                    if let Some(call) = reader.read_until(run_id).await {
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
                                Some(call) => {
                                    let dropped = self.state().route(call);
                                    if dropped.is_none() {
                                        self.changed.notify_waiters();
                                    }
                                    drop(dropped);
                                }
                            }
                        }
                    }
                }
                None => changed.await,
            }
        }
    }

    #[cfg(feature = "test-util")]
    fn register_run_handler(&self, request_id: String) -> RunHandlerRegistration<'_> {
        self.state().run_handler_ids.insert(request_id.clone());
        RunHandlerRegistration {
            owner: self,
            request_id,
        }
    }

    #[cfg(feature = "test-util")]
    async fn next_run_handler(&self, request_id: &str) -> Option<HandlerCall> {
        loop {
            let mut changed = pin!(self.changed.notified());
            changed.as_mut().enable();
            let taken = {
                let mut state = self.state();
                if let Some(call) = state.run_handler_kept.remove(request_id) {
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
                    if let Some(call) = reader.read_until_run_handler(request_id).await {
                        return Some(call);
                    }
                }
                None => changed.await,
            }
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock()
    }
}

/// A reader's hold on the stream, which it gives back when dropped.
struct Reader<'a> {
    requests: Option<HandlerRequests>,
    owner: &'a Demux,
}

impl Reader<'_> {
    /// Reads until a request of `run_id`, keeping the others aside for
    /// their Runs (or dropping those of unserved stopping Runs): `None` once
    /// the stream ended.
    async fn read_until(mut self, run_id: &RunId) -> Option<HandlerCall> {
        loop {
            let requests = self.requests.as_mut()?;
            let Some(call) = requests.next().await else {
                self.requests = None;
                self.owner.state().stream = Stream::Ended;
                return None;
            };
            #[cfg(feature = "test-util")]
            if let Some(req_id) = request_id_of(&call).map(str::to_owned) {
                let mut state = self.owner.state();
                if state.run_handler_ids.contains(&req_id) {
                    state.run_handler_kept.insert(req_id, call);
                    drop(state);
                    self.owner.changed.notify_waiters();
                    continue;
                }
            }
            if run_of(&call) == Some(run_id.as_str()) {
                return Some(call);
            }
            let dropped = self.owner.state().route(call);
            if dropped.is_none() {
                self.owner.changed.notify_waiters();
            }
            drop(dropped);
        }
    }

    /// Reads until a `crawl.run_handler` request matching `target_request_id`,
    /// keeping other requests aside for their Runs or `run_handler` callers.
    #[cfg(feature = "test-util")]
    async fn read_until_run_handler(mut self, target_request_id: &str) -> Option<HandlerCall> {
        loop {
            let requests = self.requests.as_mut()?;
            let Some(call) = requests.next().await else {
                self.requests = None;
                self.owner.state().stream = Stream::Ended;
                return None;
            };
            if request_id_of(&call) == Some(target_request_id) {
                return Some(call);
            }
            let dropped = self.owner.state().route(call);
            if dropped.is_none() {
                self.owner.changed.notify_waiters();
            }
            drop(dropped);
        }
    }
}

/// RAII guard unregistering a `crawl.run_handler` correlation ID on drop.
#[cfg(feature = "test-util")]
pub(crate) struct RunHandlerRegistration<'a> {
    owner: &'a Demux,
    request_id: String,
}

#[cfg(feature = "test-util")]
impl Drop for RunHandlerRegistration<'_> {
    fn drop(&mut self) {
        if let Some(mut state) = self.owner.state.lock_on_drop() {
            state.run_handler_ids.remove(&self.request_id);
            let unclaimed = state.run_handler_kept.remove(&self.request_id);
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
