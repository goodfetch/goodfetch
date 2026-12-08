//! Blocking twins of [`crate::Waiter`] and [`crate::Page`]'s event waiter and
//! `wait_for_timeout` tombstone (ADRs 0080 and 0081).

use std::convert::Infallible;
use std::future::IntoFuture as _;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::blocking::Page;
use crate::blocking::events::{PageEvent, sealed};
use crate::connection::BlockingRuntime;
use crate::error::Error;

/// Blocking twin of [`crate::Waiter`]: arms an app-state wait and blocks the
/// calling thread until it resolves via [`Waiter::send`] or alongside a
/// trigger closure via [`Waiter::during`] (ADR 0080).
#[must_use = "a waiter is sent only by send() or during(...)"]
pub struct Waiter<T, P = Value> {
    waiter: crate::Waiter<T, P>,
    runtime: BlockingRuntime,
}

impl<T, P> Waiter<T, P> {
    /// The blocking face of `waiter`, driven on `runtime`.
    pub(crate) fn new(waiter: crate::Waiter<T, P>, runtime: BlockingRuntime) -> Self {
        Self { waiter, runtime }
    }

    /// Changes the params before they are sent: an option's builder method.
    pub(crate) fn edit(self, edit: impl FnOnce(&mut P)) -> Self {
        Self {
            waiter: self.waiter.edit(edit),
            ..self
        }
    }

    /// Changes the params before they are sent, or fails the waiter with the
    /// error `edit` returns.
    #[expect(
        dead_code,
        reason = "used by generated scope-setting setters if a waiter ever takes settings"
    )]
    pub(crate) fn try_edit(self, edit: impl FnOnce(&mut P) -> Result<(), Error>) -> Self {
        Self {
            waiter: self.waiter.try_edit(edit),
            ..self
        }
    }

    /// Fails the wait if its condition has not been met within `timeout`, as
    /// [`crate::Waiter::timeout`] does.
    pub fn timeout(self, timeout: Duration) -> Self {
        Self {
            waiter: self.waiter.timeout(timeout),
            ..self
        }
    }

    /// Waits without a timeout of its own, as [`crate::Waiter::no_timeout`] does.
    pub fn no_timeout(self) -> Self {
        Self {
            waiter: self.waiter.no_timeout(),
            ..self
        }
    }

    /// Keeps only values for which `predicate` returns `true`, as
    /// [`crate::Waiter::matching`] does.
    pub fn matching(self, predicate: impl Fn(&T) -> bool + Send + Sync + 'static) -> Self
    where
        T: 'static,
    {
        Self {
            waiter: self.waiter.matching(predicate),
            ..self
        }
    }
}

impl<T: Send + 'static, P: Serialize + Send + 'static> Waiter<T, P> {
    /// Sends the waiter and blocks the calling thread until its condition is met.
    ///
    /// # Errors
    ///
    /// As awaiting [`crate::Waiter`].
    pub fn send(self) -> Result<T, Error> {
        self.runtime.wait(self.waiter.into_future())
    }

    /// Arms this waiter on the wire first, then runs `action` on the calling
    /// thread and blocks until the waiter completes, returning `(waited, acted)`
    /// (ADR 0080). If `action` returns an error, the waiter is cancelled
    /// without waiting.
    ///
    /// # Errors
    ///
    /// Any error returned by the waiter or by `action`.
    pub fn during<R>(self, action: impl FnOnce() -> Result<R, Error>) -> Result<(T, R), Error> {
        let (armed_tx, armed_rx) = std::sync::mpsc::sync_channel(1);
        let future = self.waiter.into_blocking_armed(armed_tx);
        self.runtime.wait_during(&armed_rx, future, action)
    }
}

impl Page {
    /// Waits for one matching event of `event` on this page, blocking the
    /// calling thread on [`Waiter::send`] or [`Waiter::during`] (ADRs 0080 and 0081).
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Once driven, as [`crate::Page::wait_for_event`].
    pub fn wait_for_event<E: PageEvent>(&self, event: E) -> Waiter<E::BlockingData> {
        let runtime = self.inner.host.runtime();
        let map_runtime = runtime.clone();
        Waiter::new(
            self.inner
                .wait_for_event(event)
                .map(move |data| <E as sealed::PageEvent>::blocking(data, &map_runtime)),
            runtime,
        )
    }

    /// Removed: a fixed sleep waits for nothing in particular (ADR 0080).
    ///
    /// Use an app-state wait (`wait_for_url`, `wait_for_response`,
    /// `wait_for_request`, `wait_for_request_finished`, `wait_for_load_state`,
    /// `wait_for_function`, `wait_for_event`, `locator.wait_for`, or
    /// `locator.wait_for_count`), or the host's own timer (`std::thread::sleep`)
    /// when a deliberate delay is truly needed.
    #[deprecated(
        note = "Fixed sleeps are removed (ADR 0080): use an app-state wait (`wait_for_url`, `wait_for_response`, `wait_for_request`, `wait_for_request_finished`, `wait_for_load_state`, `wait_for_function`, `wait_for_event`, `locator.wait_for`, `locator.wait_for_count`), or the host's own timer (`std::thread::sleep`)."
    )]
    pub fn wait_for_timeout(&self, never: Infallible) -> ! {
        match never {}
    }
}
