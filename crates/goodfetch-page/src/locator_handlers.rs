//! A page's locator handlers (spec #577; ADRs 0085 and 0146; pitfall B07),
//! owned by its [`PageOwner`](crate::page_owner::PageOwner)'s request part:
//! each `page.add_locator_handler` call arms a handler synchronously on
//! arrival, keeping its subscription open until cancelled, until its page
//! closes or is reused, or until its `times` budget is exhausted.
//!
//! Before each attempt of a guarded action, the guard checks registered
//! handlers (reusing `check.js` and its kept bundle handle in `PageWorlds`),
//! yields the page's Gesture turn while a triggered handler runs in the
//! program via `locator_handler.handle`, then re-acquires the turn and waits
//! for the handler's locator to become hidden unless `no_wait_after` is true.
//! Handlers run one at a time and their own actions trigger none
//! ([`PageLocatorHandlers::enter_running`]). A handler that throws fails the
//! interrupted action with `page_handler_failed` and stays registered.

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::client::Client;
use goodfetch_protocol::jsonrpc::{ProtocolFailure, RequestId};
use goodfetch_protocol::page::locator_handler::{LocatorHandlerEnded, PageAddLocatorHandlerParams};
use goodfetch_protocol::page::route::{PAGE_HANDLER_FAILED, PageHandler, PageHandlerFailedDetails};
use goodfetch_protocol::page::{Locator, PageId};
use goodfetch_sync::StateOwner;
use tokio::sync::{oneshot, watch};

use crate::errors::page_closed;
use crate::locator::{self, LocatorRef};
use crate::sync::{AtomicBool, AtomicU64, AtomicUsize, Mutex, Ordering};

/// One page's registered locator handlers, held by its `PageOwner`'s request
/// part (ADR 0146). Clones share the same underlying state.
#[derive(Clone)]
pub(crate) struct PageLocatorHandlers {
    page: Arc<OfPage>,
}

struct OfPage {
    /// The Page ID of the request the page serves now.
    page_id: watch::Receiver<PageId>,
    /// Registered handlers in registration (FIFO) order.
    handlers: Mutex<Vec<Arc<LocatorHandler>>>,
    /// Lock-free count of registered handlers so the no-handler fast path
    /// takes zero locks and does zero work (ADR 0140 C2/C3).
    count: AtomicUsize,
    /// Monotonic identifier assigned to each registered handler.
    next_id: AtomicU64,
    /// Monotonic handler epoch (starts `0`; even = idle, odd = active handler
    /// turn including its post-handler hidden wait). Enforces single-handler
    /// execution, suppresses re-entrant triggers from the handler's own
    /// actions, and lets `GestureOrder` defer pre-queued gestures while
    /// allowing handler-issued gestures and `HandlerResume` through.
    epoch: watch::Sender<u64>,
    /// Lock-free mirror of `epoch` updated under `epoch`'s write lock so
    /// synchronous wire-arrival sampling and fast-path checks take zero locks.
    epoch_fast: AtomicU64,
    /// Set to `true` when the page closes permanently.
    closed: watch::Sender<bool>,
}

/// One registered locator handler on a page.
pub(crate) struct LocatorHandler {
    /// Unique identifier within this page.
    pub(crate) id: u64,
    /// Client connection that registered this handler and receives
    /// `locator_handler.handle`.
    pub(crate) client: Client,
    /// Request ID of the originating `page.add_locator_handler` call.
    pub(crate) call: RequestId,
    /// Overlay locator watched before each guarded action attempt.
    pub(crate) locator: Locator,
    /// Whether to skip waiting for `locator` to hide after the handler runs.
    pub(crate) no_wait_after: bool,
    /// Remaining successful runs when `times` was specified.
    remaining: Option<AtomicU64>,
    /// `true` while this handler remains registered on the page.
    armed: AtomicBool,
    /// Completed when the handler is removed by `times` exhaustion or
    /// `replace_request`.
    done: Mutex<Option<oneshot::Sender<()>>>,
}

impl LocatorHandler {
    /// Whether this handler is still registered on its page.
    pub(crate) fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn finish(&self) {
        self.armed.store(false, Ordering::Release);
        if let Some(done) = self.done.lock().take() {
            let _ = done.send(());
        }
    }
}

/// RAII guard marking a locator handler turn active on its page. Dropping it
/// advances the page's handler epoch from odd (`2k + 1`) to even (`2k + 2`),
/// waking deferred gestures and allowing subsequent guarded actions to
/// evaluate locator handlers again.
pub(crate) struct ActiveLocatorHandlerGuard {
    page: Arc<OfPage>,
    epoch: u64,
}

impl ActiveLocatorHandlerGuard {
    /// The odd handler epoch held by this guard.
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch
    }
}

impl Drop for ActiveLocatorHandlerGuard {
    fn drop(&mut self) {
        self.page.epoch.send_modify(|epoch| {
            let next = epoch.wrapping_add(1);
            *epoch = next;
            self.page.epoch_fast.store(next, Ordering::Release);
        });
    }
}

/// An armed locator handler held by its `page.add_locator_handler`
/// subscription; dropping it (as on `$/cancel`) removes the handler.
pub(crate) struct ArmedLocatorHandler {
    handlers: PageLocatorHandlers,
    handler: Arc<LocatorHandler>,
    ended: oneshot::Receiver<()>,
    closed: watch::Receiver<bool>,
}

impl ArmedLocatorHandler {
    /// Waits until the subscription ends because the page closed, was reused,
    /// or the handler exhausted its `times` limit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future (as a `$/cancel` does) removes the handler.
    pub(crate) async fn ended(mut self) -> Result<LocatorHandlerEnded, CallError> {
        tokio::select! {
            _ = &mut self.ended => Ok(LocatorHandlerEnded {}),
            _ = self.closed.wait_for(|closed| *closed) => Ok(LocatorHandlerEnded {}),
        }
    }
}

impl Drop for ArmedLocatorHandler {
    fn drop(&mut self) {
        self.handler.armed.store(false, Ordering::Release);
        if let Some(mut handlers) = self.handlers.page.handlers.lock_on_drop() {
            handlers.retain(|armed| !Arc::ptr_eq(armed, &self.handler));
            self.handlers
                .page
                .count
                .store(handlers.len(), Ordering::Release);
        }
    }
}

impl PageLocatorHandlers {
    /// Creates an empty locator-handler registry for a page.
    pub(crate) fn new(page_id: watch::Receiver<PageId>, state_owner: StateOwner) -> Self {
        Self {
            page: Arc::new(OfPage {
                page_id,
                handlers: Mutex::owned(Vec::new(), state_owner),
                count: AtomicUsize::new(0),
                next_id: AtomicU64::new(1),
                epoch: watch::Sender::new(0),
                epoch_fast: AtomicU64::new(0),
                closed: watch::Sender::new(false),
            }),
        }
    }

    /// Arms a locator handler synchronously on call arrival after validating
    /// page match, `times >= 1`, and locator syntax.
    pub(crate) fn arm(
        &self,
        params: PageAddLocatorHandlerParams,
        client: &Client,
        call: &RequestId,
    ) -> Result<ArmedLocatorHandler, CallError> {
        if params.locator.page_id != params.page_id {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                format!(
                    "locator page `{}` does not match `page_id` `{}`",
                    params.locator.page_id.0, params.page_id.0
                ),
            ));
        }
        if params.times == Some(0) {
            return Err(CallError::protocol(
                ProtocolFailure::InvalidParams,
                "`times` must be at least 1 when given".to_owned(),
            ));
        }
        locator::validate(LocatorRef::of(&params.locator))?;

        let (done, ended) = oneshot::channel();
        let id = self.page.next_id.fetch_add(1, Ordering::Relaxed);
        let handler = Arc::new(LocatorHandler {
            id,
            client: client.clone(),
            call: call.clone(),
            locator: params.locator,
            no_wait_after: params.no_wait_after.unwrap_or(false),
            remaining: params.times.map(AtomicU64::new),
            armed: AtomicBool::new(true),
            done: Mutex::new(Some(done)),
        });
        let closed = self.page.closed.subscribe();
        {
            let mut handlers = self.page.handlers.lock();
            if *closed.borrow() {
                return Err(page_closed(&self.page.page_id.borrow()));
            }
            handlers.push(Arc::clone(&handler));
            self.page.count.store(handlers.len(), Ordering::Release);
        }
        Ok(ArmedLocatorHandler {
            handlers: self.clone(),
            handler,
            ended,
            closed,
        })
    }

    /// Lock-free check whether any locator handler is currently registered.
    pub(crate) fn has_handlers(&self) -> bool {
        self.page.count.load(Ordering::Acquire) > 0
    }

    /// Lock-free read of the page's monotonic locator-handler epoch
    /// (even = idle, odd = active handler).
    pub(crate) fn epoch(&self) -> u64 {
        self.page.epoch_fast.load(Ordering::Acquire)
    }

    /// Subscribes to the page's monotonic locator-handler epoch so
    /// `GestureOrder` and concurrent gestures observe handler start/end.
    pub(crate) fn epoch_watch(&self) -> watch::Receiver<u64> {
        self.page.epoch.subscribe()
    }

    /// Whether a locator handler turn is currently executing on this page.
    pub(crate) fn is_running(&self) -> bool {
        self.epoch() & 1 == 1
    }

    /// Returns a snapshot of currently armed handlers in registration order,
    /// or an empty `Vec` without taking any lock when none are registered or
    /// a handler is already running on this page.
    pub(crate) fn snapshot(&self) -> Vec<Arc<LocatorHandler>> {
        if !self.has_handlers() || self.is_running() || *self.page.closed.borrow() {
            return Vec::new();
        }
        self.page
            .handlers
            .lock()
            .iter()
            .filter(|handler| handler.is_armed())
            .cloned()
            .collect()
    }

    /// Enters the single-handler-at-a-time execution guard for this page,
    /// advancing the epoch from even `2k` to odd `2k + 1`, or returning `None`
    /// if another locator handler is already active.
    pub(crate) fn enter_running(&self) -> Option<ActiveLocatorHandlerGuard> {
        let mut entered = None;
        self.page.epoch.send_if_modified(|epoch| {
            if *epoch & 1 == 1 {
                false
            } else {
                let next = epoch.wrapping_add(1);
                *epoch = next;
                self.page.epoch_fast.store(next, Ordering::Release);
                entered = Some(next);
                true
            }
        });
        entered.map(|epoch| ActiveLocatorHandlerGuard {
            page: Arc::clone(&self.page),
            epoch,
        })
    }

    /// Records one successful run of `handler`, removing it and ending its
    /// subscription if its `times` budget just reached zero.
    pub(crate) fn record_success(&self, handler: &Arc<LocatorHandler>) {
        let Some(remaining) = &handler.remaining else {
            return;
        };
        // One handler runs at a time on a page (`enter_running`), so no two
        // successes race on the same budget.
        if handler.is_armed() && remaining.fetch_sub(1, Ordering::AcqRel) <= 1 {
            self.remove(handler);
        }
    }

    /// Removes `handler` from this page and ends its subscription cleanly.
    pub(crate) fn remove(&self, handler: &Arc<LocatorHandler>) {
        handler.finish();
        let mut handlers = self.page.handlers.lock();
        handlers.retain(|armed| !Arc::ptr_eq(armed, handler));
        self.page.count.store(handlers.len(), Ordering::Release);
    }

    /// Clears all handlers when a pooled page is handed to a new request
    /// (ADR 0146), ending each subscription cleanly.
    pub(crate) fn replace_request(&self) {
        let earlier = {
            let mut handlers = self.page.handlers.lock();
            let earlier = std::mem::take(&mut *handlers);
            self.page.count.store(0, Ordering::Release);
            earlier
        };
        for handler in &earlier {
            handler.finish();
        }
    }

    /// Marks the page closed and clears all registered handlers.
    pub(crate) fn close(&self) {
        self.page.closed.send_replace(true);
        self.replace_request();
    }
}

/// Builds `page_handler_failed` (`handler: "locator"`) when a locator handler
/// throws while interrupting a guarded action (ADR 0085).
pub(crate) fn handler_failed(url: &str, message: &str) -> CallError {
    CallError::new(
        &PAGE_HANDLER_FAILED,
        format!("a locator handler failed on {url}: {message}"),
        &PageHandlerFailedDetails {
            handler: PageHandler::Locator,
            url: url.to_owned(),
            failure: message.to_owned(),
        },
    )
}

#[cfg(test)]
mod tests {
    use goodfetch_engine::client::Client;
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::page::locator_handler::PageAddLocatorHandlerParams;
    use goodfetch_protocol::page::{Locator, PageId, SELECTOR_INVALID};
    use goodfetch_test_support::TestEnv;
    use tokio::sync::watch;

    use super::{PageLocatorHandlers, handler_failed};
    use crate::live_run::LiveRun;

    /// A registry on a page of a Run the test holds, and the Run's Client,
    /// which `page.add_locator_handler`'s caller would be.
    async fn registry(
        env: &TestEnv,
    ) -> (PageLocatorHandlers, Client, watch::Sender<PageId>, LiveRun) {
        let (live, _served) = LiveRun::start(env).await;
        let (page_tx, page_rx) = watch::channel(PageId("page-1".to_owned()));
        let registry = PageLocatorHandlers::new(page_rx, live.run.identity.owner().state_owner());
        (registry, live.client.clone(), page_tx, live)
    }

    fn params(
        selector: &str,
        times: Option<u64>,
        no_wait_after: Option<bool>,
    ) -> PageAddLocatorHandlerParams {
        let page_id = PageId("page-1".to_owned());
        PageAddLocatorHandlerParams {
            page_id: page_id.clone(),
            locator: Locator::new(page_id, selector),
            times,
            no_wait_after,
        }
    }

    fn selectors(registry: &PageLocatorHandlers) -> Vec<String> {
        registry
            .snapshot()
            .into_iter()
            .map(|handler| handler.locator.selector.clone())
            .collect()
    }

    #[test]
    fn arm_preserves_registration_order_and_drop_unregisters() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let (registry, client, _tx, _live) = registry(&env).await;
            assert!(!registry.has_handlers());
            assert!(registry.snapshot().is_empty());

            let first = registry
                .arm(params("#first", None, None), &client, &RequestId::Number(1))
                .expect("first armed");
            let second = registry
                .arm(
                    params("#second", Some(2), Some(true)),
                    &client,
                    &RequestId::Number(2),
                )
                .expect("second armed");
            assert_eq!(selectors(&registry), vec!["#first", "#second"]);

            drop(first);
            assert_eq!(selectors(&registry), vec!["#second"]);
            drop(second);
            assert!(!registry.has_handlers());
            assert!(registry.snapshot().is_empty());
        });
    }

    #[test]
    fn enter_running_suppresses_reentrant_triggers_until_dropped() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let (registry, client, _tx, _live) = registry(&env).await;
            let _armed = registry
                .arm(params("#modal", None, None), &client, &RequestId::Number(1))
                .expect("armed");
            assert_eq!(registry.snapshot().len(), 1);

            let epoch_watch = registry.epoch_watch();
            assert_eq!(registry.epoch(), 0);
            assert_eq!(*epoch_watch.borrow(), 0);
            assert!(!registry.is_running());

            let guard = registry.enter_running().expect("first enter succeeds");
            assert_eq!(guard.epoch(), 1);
            assert_eq!(registry.epoch(), 1);
            assert!(registry.is_running());
            assert_eq!(*epoch_watch.borrow(), 1);
            assert!(registry.enter_running().is_none());
            assert!(registry.snapshot().is_empty());

            drop(guard);
            assert_eq!(registry.epoch(), 2);
            assert!(!registry.is_running());
            assert_eq!(*epoch_watch.borrow(), 2);
            assert_eq!(registry.snapshot().len(), 1);

            // `replace_request` must never reset `epoch`.
            registry.replace_request();
            assert_eq!(registry.epoch(), 2);
            assert_eq!(*epoch_watch.borrow(), 2);
        });
    }

    #[test]
    fn times_budget_auto_removes_and_completes_subscription() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let (registry, client, _tx, _live) = registry(&env).await;
            let armed = registry
                .arm(
                    params("#modal", Some(2), None),
                    &client,
                    &RequestId::Number(1),
                )
                .expect("armed");
            let handler = registry.snapshot().pop().expect("handler present");

            registry.record_success(&handler);
            assert!(handler.is_armed());
            assert!(registry.has_handlers());

            registry.record_success(&handler);
            assert!(!handler.is_armed());
            assert!(!registry.has_handlers());
            assert!(armed.ended().await.is_ok());
        });
    }

    #[test]
    fn validation_rejects_mismatched_page_zero_times_and_invalid_selector() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let (registry, client, _tx, _live) = registry(&env).await;
            let code = |result: Result<_, goodfetch_engine::CallError>| {
                result.err().map(|error| error.code().to_owned())
            };

            let wrong_page = PageAddLocatorHandlerParams {
                page_id: PageId("page-1".to_owned()),
                locator: Locator::new(PageId("page-2".to_owned()), "#modal"),
                times: None,
                no_wait_after: None,
            };
            assert_eq!(
                code(registry.arm(wrong_page, &client, &RequestId::Number(1))),
                Some("invalid_params".to_owned())
            );
            assert_eq!(
                code(registry.arm(
                    params("#modal", Some(0), None),
                    &client,
                    &RequestId::Number(2)
                )),
                Some("invalid_params".to_owned())
            );
            assert_eq!(
                code(registry.arm(
                    params("text=Close", None, None),
                    &client,
                    &RequestId::Number(3)
                )),
                Some(SELECTOR_INVALID.name.to_owned())
            );
            assert!(!registry.has_handlers());
        });
    }

    #[test]
    fn replace_request_and_close_end_subscriptions_cleanly() {
        goodfetch_test_support::runtime().block_on(async {
            let env = TestEnv::new();
            let (registry, client, _tx, _live) = registry(&env).await;
            let armed = registry
                .arm(params("#modal", None, None), &client, &RequestId::Number(1))
                .expect("armed");
            registry.replace_request();
            assert!(!registry.has_handlers());
            assert!(armed.ended().await.is_ok());

            let armed2 = registry
                .arm(params("#modal", None, None), &client, &RequestId::Number(2))
                .expect("armed2");
            registry.close();
            assert!(armed2.ended().await.is_ok());
            assert_eq!(
                registry
                    .arm(params("#modal", None, None), &client, &RequestId::Number(3))
                    .err()
                    .map(|error| error.code().to_owned()),
                Some("closed".to_owned())
            );

            let failed = handler_failed("http://2.actionability.test/", "boom");
            assert_eq!(failed.code(), "page_handler_failed");
        });
    }
}
