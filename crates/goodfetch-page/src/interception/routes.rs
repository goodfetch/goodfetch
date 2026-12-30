//! A page's or a Session's routes, in the order they were armed: each a URL
//! pattern, the Client whose handler answers its requests and the call whose
//! subscription it is. A route leaves its table when its subscription ends,
//! and its subscription ends when its handler fails, its table closes, or
//! its page's request part, which a page's routes belong to, is replaced
//! (ADR 0146).

use std::sync::{Arc, Weak};

use crate::sync::{AtomicBool, AtomicU64, Mutex, Ordering};

use goodfetch_engine::CallError;
use goodfetch_engine::client::{Client, ClientRequestError, Sent};
use goodfetch_protocol::jsonrpc::RequestId;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::page::route::{
    ROUTE_HANDLE, RouteEnded, RouteHandleParams, RouteHandled, RouteId, RouteRequest,
};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::lock;
use crate::url_pattern::UrlPattern;

/// One route.
pub(super) struct Route {
    pattern: UrlPattern,
    /// The Client whose handler answers its requests.
    client: Client,
    /// The id of the call whose subscription it is.
    call: RequestId,
    /// Whether this route has completed its post-insert Dekker recheck and
    /// may match requests (`false` while pending activation).
    ready: AtomicBool,
    /// Cancelled unconditionally when this route is retired so any in-flight
    /// `route.handle` slot unwinds immediately without awaiting a handler reply.
    retired: CancellationToken,
    /// Where its handler's failure goes, once: its subscription's end.
    failed: Mutex<Failed>,
    ended: Mutex<Option<oneshot::Receiver<CallError>>>,
}

/// Where a route's handler's failure goes.
enum Failed {
    /// To its subscription, which it ends.
    Live(oneshot::Sender<CallError>),
    /// Its subscription ended with an earlier failure.
    Ended,
    /// Its page's request part, which armed it, was replaced (ADR 0146):
    /// its subscription ended, and its failures belong to no call.
    Retired,
}

impl Route {
    pub(super) fn new(pattern: UrlPattern, client: Client, call: RequestId) -> Self {
        let (failed, ended) = oneshot::channel();
        Self {
            pattern,
            client,
            call,
            ready: AtomicBool::new(false),
            retired: CancellationToken::new(),
            failed: Mutex::new(Failed::Live(failed)),
            ended: Mutex::new(Some(ended)),
        }
    }

    /// Whether this route has been activated after its post-insert recheck.
    pub(super) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Whether this route has been retired.
    pub(super) fn is_retired(&self) -> bool {
        self.retired.is_cancelled()
    }

    /// Cancellation token cancelled unconditionally by [`Self::retire`].
    pub(super) fn retired_token(&self) -> CancellationToken {
        self.retired.clone()
    }

    /// Whether it answers a request to `url`.
    pub(super) fn matches(&self, url: &str) -> bool {
        self.pattern.matches(url)
    }

    /// Sends a paused request to this route's handler on its Client.
    pub(super) async fn send_handle(
        &self,
        route_id: RouteId,
        page_id: Option<PageId>,
        request: RouteRequest,
    ) -> Result<Sent<RouteHandled>, ClientRequestError> {
        let params = RouteHandleParams {
            id: self.call.clone(),
            route_id,
            page_id,
            request,
        };
        self.client
            .send::<RouteHandled>(&ROUTE_HANDLE, &params)
            .await
    }

    /// Takes the oneshot receiver notified when this route's handler fails;
    /// called once when the route is activated into a [`RouteTable`].
    fn take_ended(&self) -> oneshot::Receiver<CallError> {
        lock(&self.ended)
            .take()
            .expect("invariant: a route is activated once")
    }

    /// Ends its subscription with `error`, its handler's failure, unless
    /// it ended already: whether the failure is left for its page's next
    /// call, which it is not once its page's request part was replaced.
    pub(super) fn fail(&self, error: CallError) -> bool {
        let mut failed = lock(&self.failed);
        match std::mem::replace(&mut *failed, Failed::Ended) {
            Failed::Live(subscription) => {
                let _ = subscription.send(error);
                true
            }
            Failed::Ended => true,
            Failed::Retired => {
                *failed = Failed::Retired;
                false
            }
        }
    }

    /// Ends its subscription without a failure, as its page's request part
    /// is replaced or a Step 4 Challenge solver scope drops. Safe to call
    /// from `Drop`.
    pub(super) fn retire(&self) {
        self.retired.cancel();
        if let Some(mut failed) = self.failed.lock_on_drop() {
            let retired = std::mem::replace(&mut *failed, Failed::Retired);
            drop(failed);
            drop(retired);
        }
    }
}

/// Synchronized state of a [`RouteTable`]: registered routes plus weak handles
/// to routes dropped from `routes` (e.g. via `Armed::drop` on `$/cancel`) while
/// an `ask()` call still holds an `Arc<Route>`, so `revoke_client_routes` and
/// `replace_request` still retire in-flight handlers without altering normal
/// non-solver `Armed::drop()` semantics (ADR 0033; #4400).
struct RouteTableState {
    routes: Vec<Arc<Route>>,
    in_flight: Vec<Weak<Route>>,
}

impl RouteTableState {
    const fn new() -> Self {
        Self {
            routes: Vec::new(),
            in_flight: Vec::new(),
        }
    }

    fn prune_in_flight(&mut self) {
        self.in_flight.retain(|weak| weak.strong_count() > 0);
    }

    fn track_dropped_if_in_flight(&mut self, route: &Arc<Route>) {
        self.prune_in_flight();
        if !route.is_retired()
            && Arc::strong_count(route) > 1
            && !self
                .in_flight
                .iter()
                .any(|weak| weak.upgrade().is_some_and(|live| Arc::ptr_eq(&live, route)))
        {
            self.in_flight.push(Arc::downgrade(route));
        }
    }
}

/// The routes of one page or Session.
pub(super) struct RouteTable {
    state: Mutex<RouteTableState>,
    closed: watch::Sender<bool>,
    armed_count: Arc<AtomicU64>,
}

impl Default for RouteTable {
    fn default() -> Self {
        Self::counting(Arc::new(AtomicU64::new(0)))
    }
}

impl RouteTable {
    /// An empty route table whose activations increment `armed_count`.
    pub(super) fn counting(armed_count: Arc<AtomicU64>) -> Self {
        Self {
            state: Mutex::new(RouteTableState::new()),
            closed: watch::Sender::new(false),
            armed_count,
        }
    }

    /// Whether the table holds no live activated routes.
    pub(super) fn is_empty(&self) -> bool {
        !lock(&self.state)
            .routes
            .iter()
            .any(|route| route.is_ready() && !route.is_retired())
    }

    /// An empty route table whose lock notifies `owner` on panic (ADR 0148)
    /// and whose activations increment `armed_count`.
    pub(super) fn owned_counting(
        owner: goodfetch_engine::sync::StateOwner,
        armed_count: Arc<AtomicU64>,
    ) -> Self {
        Self {
            state: Mutex::owned(RouteTableState::new(), owner),
            closed: watch::Sender::new(false),
            armed_count,
        }
    }

    /// Inserts `route` in pending (`ready = false`) state with zero epoch bump
    /// so callers can run an atomic Dekker post-insert challenge-gate recheck
    /// before calling [`PendingArmed::activate`] or [`PendingArmed::abort`].
    pub(super) fn arm_pending(self: &Arc<Self>, route: Route) -> PendingArmed {
        let route = Arc::new(route);
        lock(&self.state).routes.push(Arc::clone(&route));
        PendingArmed {
            table: Arc::clone(self),
            route,
            pending: true,
        }
    }

    /// Its activated, non-retired routes, the latest first.
    pub(super) fn latest_first(&self) -> Vec<Arc<Route>> {
        lock(&self.state)
            .routes
            .iter()
            .rev()
            .filter(|route| route.is_ready() && !route.is_retired())
            .cloned()
            .collect()
    }

    /// Whether any of its activated, non-retired routes answers a request to `url`.
    pub(super) fn matches_any(&self, url: &str) -> bool {
        lock(&self.state)
            .routes
            .iter()
            .any(|route| route.is_ready() && !route.is_retired() && route.matches(url))
    }

    /// Takes `route` out, so no later request reaches it.
    pub(super) fn remove(&self, route: &Arc<Route>) {
        let mut state = lock(&self.state);
        state.routes.retain(|armed| !Arc::ptr_eq(armed, route));
        state.track_dropped_if_in_flight(route);
    }

    /// Closes it, as its page or Session closes: every route's subscription
    /// ends.
    pub(super) fn close(&self) {
        let mut state = lock(&self.state);
        state.routes.clear();
        state.in_flight.clear();
        drop(state);
        self.closed.send_replace(true);
    }

    /// Ends the routes its page's earlier request armed, as its request
    /// part is replaced (ADR 0146): each subscription ends, and the next
    /// request arms its own.
    pub(super) fn replace_request(&self) {
        let (earlier, in_flight) = {
            let mut state = lock(&self.state);
            (
                std::mem::take(&mut state.routes),
                std::mem::take(&mut state.in_flight),
            )
        };
        for route in earlier {
            route.retire();
        }
        for weak in in_flight {
            if let Some(route) = weak.upgrade() {
                route.retire();
            }
        }
    }

    /// Whether this table currently holds any non-retired route (registered or
    /// dropped-while-in-flight) owned by `client`'s Connection (ADR 0033; #4400).
    pub(super) fn has_client_routes(&self, client: &Client) -> bool {
        let mut state = lock(&self.state);
        state.prune_in_flight();
        state
            .routes
            .iter()
            .any(|route| !route.is_retired() && route.client.same_connection(client))
            || state.in_flight.iter().any(|weak| {
                weak.upgrade().is_some_and(|route| {
                    !route.is_retired() && route.client.same_connection(client)
                })
            })
    }

    /// Removes and retires every route (whether pending, activated, or
    /// dropped-while-in-flight) in this table owned by `client`'s Connection
    /// so Step 4 solver routes cannot outlive `solver_scope` (ADR 0033; #4400).
    /// Safe to call from `Drop`; returns how many routes were revoked.
    pub(super) fn revoke_client_routes(&self, client: &Client) -> usize {
        let mut revoked = Vec::new();
        if let Some(mut state) = self.state.lock_on_drop() {
            let mut kept = Vec::with_capacity(state.routes.len());
            for route in state.routes.drain(..) {
                if route.client.same_connection(client) {
                    revoked.push(route);
                } else {
                    kept.push(route);
                }
            }
            state.routes = kept;

            let mut kept_in_flight = Vec::with_capacity(state.in_flight.len());
            for weak in state.in_flight.drain(..) {
                let Some(route) = weak.upgrade() else {
                    continue;
                };
                if route.is_retired() {
                    continue;
                }
                if route.client.same_connection(client) {
                    if !revoked.iter().any(|seen| Arc::ptr_eq(seen, &route)) {
                        revoked.push(route);
                    }
                } else {
                    kept_in_flight.push(weak);
                }
            }
            state.in_flight = kept_in_flight;
        }
        let count = revoked.len();
        for route in revoked {
            route.retire();
        }
        count
    }

    /// Whether it closed.
    pub(super) fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }
}

/// A route inserted into its [`RouteTable`] with `ready = false` awaiting the
/// caller's post-insert Dekker recheck before activation (ADR 0033; #4400).
pub(crate) struct PendingArmed {
    table: Arc<RouteTable>,
    route: Arc<Route>,
    pending: bool,
}

impl PendingArmed {
    /// Activates this pending route if it has not been retired or removed
    /// (e.g. by a racing `ChallengeSolverGuard::drop`), setting `ready = true`
    /// and bumping the Session-wide `routes_armed` counter. Returns `Err(())`
    /// with zero epoch bump if the route was retired before activation.
    pub(crate) fn activate(mut self) -> Result<Armed, ()> {
        self.pending = false;
        let mut state = lock(&self.table.state);
        let present = state
            .routes
            .iter()
            .any(|armed| Arc::ptr_eq(armed, &self.route));
        if !present || self.route.is_retired() {
            state
                .routes
                .retain(|armed| !Arc::ptr_eq(armed, &self.route));
            drop(state);
            self.route.retire();
            return Err(());
        }
        self.route.ready.store(true, Ordering::Release);
        self.table.armed_count.fetch_add(1, Ordering::AcqRel);
        drop(state);
        let ended = self.route.take_ended();
        Ok(Armed {
            table: Arc::clone(&self.table),
            route: Arc::clone(&self.route),
            ended,
            closed: self.table.closed.subscribe(),
        })
    }

    /// Aborts this pending route without bumping the Session-wide
    /// `routes_armed` counter, removing and retiring it.
    pub(crate) fn abort(mut self) {
        self.pending = false;
        self.table.remove(&self.route);
        self.route.retire();
    }
}

impl Drop for PendingArmed {
    fn drop(&mut self) {
        if !self.pending {
            return;
        }
        self.pending = false;
        if let Some(mut state) = self.table.state.lock_on_drop() {
            state
                .routes
                .retain(|armed| !Arc::ptr_eq(armed, &self.route));
        }
        self.route.retire();
    }
}

/// An armed route, as its subscription holds it: dropped, it takes the
/// route out of its table.
pub(crate) struct Armed {
    table: Arc<RouteTable>,
    route: Arc<Route>,
    ended: oneshot::Receiver<CallError>,
    closed: watch::Receiver<bool>,
}

impl Armed {
    /// Waits for the subscription's end: its handler's failure, its page
    /// or Session closing, or its page's request part being replaced.
    ///
    /// # Errors
    ///
    /// The handler's failure, `page_handler_failed`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future, as a `$/cancel` does, removes the route.
    pub(crate) async fn ended(mut self) -> Result<RouteEnded, CallError> {
        tokio::select! {
            failed = &mut self.ended => match failed {
                Ok(error) => Err(error),
                Err(_) => Ok(RouteEnded {}),
            },
            _ = self.closed.wait_for(|closed| *closed) => Ok(RouteEnded {}),
        }
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        if let Some(mut state) = self.table.state.lock_on_drop() {
            state
                .routes
                .retain(|armed| !Arc::ptr_eq(armed, &self.route));
            state.track_dropped_if_in_flight(&self.route);
        }
    }
}
