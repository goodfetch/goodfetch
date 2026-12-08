//! Hand-written page wait helpers (ADRs 0080 and 0081): [`Page::wait_for_event`]
//! arms a single-event wait on `page.on` and cancels it once matched, and
//! [`Page::wait_for_timeout`] is the compile-time tombstone pointing callers to
//! app-state waits and the host's own timer.

use std::convert::Infallible;

use goodfetch_protocol::page::events::PageOnParams;

use crate::events::{PageEvent, sealed};
use crate::generated::handles::Page;
use crate::markers;
use crate::waiter::Waiter;

impl Page {
    /// Waits for one matching event of `event` on this page (ADRs 0080 and 0081):
    /// arms `page.on` when driven, cancels it as soon as a matching event
    /// arrives or the wait times out, and supports `.matching(...)`, `.timeout(...)`,
    /// `.no_timeout()`, and `.during(action)`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Once driven, `closed` when the page or Connection is closed,
    /// `setting_invalid` for a zero timeout, `deadline_exceeded` once its
    /// timeout (`timeout.wait` by default) runs out, or the engine's error.
    pub fn wait_for_event<E: PageEvent>(&self, _event: E) -> Waiter<E::Data> {
        markers::warn("page.on", true, None);
        <E as sealed::PageEvent>::warn();
        let host = self.host.clone();
        let params = PageOnParams {
            page_id: self.host.id().clone(),
            event: <E as sealed::PageEvent>::EVENT,
        };
        let handle = self.host.handle();
        Waiter::event(handle, <E as sealed::PageEvent>::NAME, move |on_sent| {
            <E as sealed::PageEvent>::listen_with_sent(&host, params, on_sent)
        })
    }

    /// Removed: a fixed sleep waits for nothing in particular (ADR 0080).
    ///
    /// Use an app-state wait (`wait_for_url`, `wait_for_response`,
    /// `wait_for_request`, `wait_for_request_finished`, `wait_for_load_state`,
    /// `wait_for_function`, `wait_for_event`, `locator.wait_for`, or
    /// `locator.wait_for_count`), or the host's own timer (`tokio::time::sleep`
    /// or `std::thread::sleep`) when a deliberate delay is truly needed.
    #[deprecated(
        note = "Fixed sleeps are removed (ADR 0080): use an app-state wait (`wait_for_url`, `wait_for_response`, `wait_for_request`, `wait_for_request_finished`, `wait_for_load_state`, `wait_for_function`, `wait_for_event`, `locator.wait_for`, `locator.wait_for_count`), or the host's own timer (`tokio::time::sleep` / `std::thread::sleep`)."
    )]
    pub fn wait_for_timeout(&self, never: Infallible) -> ! {
        match never {}
    }
}
