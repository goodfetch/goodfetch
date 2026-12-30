//! The main-frame navigations pending on a Session's pages (ADR 0121; spec
//! #577's second recognition rule): a request a service worker of the
//! Session sends to the URL, fragment removed, of one of them, in
//! `navigate` mode or any other, carries that navigation, so it takes the
//! navigation's permit from the page's navigation gate, once, and holds it
//! until the page's `load` event or its end. The navigation stays its
//! page's: the wait for its permit is the page's, and its refusal raises
//! from the page's navigation call. A navigation the worker answers from
//! its own cache sends no request, so it takes none.
//!
//! Each page holds its own pending navigation, in its side of the
//! interception, which its owner holds (ADR 0146); the Session lists its
//! pages, which its service workers' pipelines search.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use crate::sync::Mutex;

use super::{PageState, lock};
use crate::cdp::driver::{AttachedTarget, BrowserId, PageDriver, WeakBrowser};
use crate::page_events::Refusals;
use crate::page_value::Permit;
use crate::proxy::ProxyPermit;

/// A Session's pages, whose pending navigations its service workers'
/// pipelines take: each page's own pipeline records its own.
#[derive(Default)]
pub(super) struct Pending {
    pages: Mutex<Vec<Weak<PageState>>>,
    /// Weak handles to browsers whose pages run in this Session, keyed by
    /// [`BrowserId`], for wrapping attached service and shared workers on the
    /// browser that owns them without retaining evicted or stopped browsers.
    worker_browsers: Mutex<BTreeMap<BrowserId, WeakBrowser>>,
}

/// One page's main-frame navigation, while one is pending.
#[derive(Default)]
pub(super) struct PendingNavigation(Mutex<Option<Entry>>);

struct Entry {
    /// The navigation's URL, fragment removed.
    url: String,
    /// Whether a worker's request took it already.
    taken: bool,
    /// The permit it took, held until the page's `load`.
    permit: Option<Permit>,
    /// The mandatory proxy Permit it took, held until the page's `load` or refusal.
    proxy_permit: Option<ProxyPermit>,
}

/// What a page's navigations are admitted and refused through when a
/// service worker's request carries one: the page's driver, whose gate,
/// permit waits and navigation calls are the navigation's, and the
/// refusals its requests and waiters read.
pub(crate) struct NavigatingPage {
    pub(super) driver: PageDriver,
    pub(super) refusals: Refusals,
}

/// `url` without its fragment.
fn without_fragment(url: &str) -> &str {
    url.split_once('#').map_or(url, |(url, _)| url)
}

impl Pending {
    /// Lists `page`, one of the Session's pages, whose navigations its
    /// service workers' requests may carry; a page gone leaves the list.
    pub(super) fn join(&self, page: &Arc<PageState>) {
        let mut pages = lock(&self.pages);
        pages.retain(|page| page.strong_count() > 0);
        pages.push(Arc::downgrade(page));
    }

    /// The Session's pages that are still held.
    pub(super) fn pages(&self) -> Vec<Arc<PageState>> {
        lock(&self.pages).iter().filter_map(Weak::upgrade).collect()
    }

    /// As [`Self::pages`], safe to call from `Drop` without panicking on a
    /// poisoned lock.
    pub(super) fn pages_on_drop(&self) -> Vec<Arc<PageState>> {
        self.pages
            .lock_on_drop()
            .map(|pages| pages.iter().filter_map(Weak::upgrade).collect())
            .unwrap_or_default()
    }

    /// Records a browser handle used to wrap this Session's attached service
    /// and shared workers, pruning entries for browsers that have already been
    /// dropped.
    pub(super) fn record_worker_browser(&self, (id, browser): (BrowserId, WeakBrowser)) {
        let mut browsers = lock(&self.worker_browsers);
        browsers.retain(|_, existing| existing.is_alive());
        browsers.insert(id, browser);
    }

    /// Wraps an attached worker target in a [`PageDriver`] on the browser that
    /// attached it, returning `None` if that browser is unknown or already
    /// dropped.
    pub(super) fn worker_driver(&self, attached: AttachedTarget) -> Option<PageDriver> {
        let browser = {
            let mut browsers = lock(&self.worker_browsers);
            browsers.retain(|_, existing| existing.is_alive());
            browsers.get(&attached.browser_id()).cloned()
        }?;
        PageDriver::service_worker(&browser, attached)
    }

    /// Whether any navigation is pending.
    pub(super) fn any(&self) -> bool {
        self.pages()
            .iter()
            .any(|page| lock(&page.navigation.0).is_some())
    }

    /// Takes the pending navigation that a request to `url` carries, once:
    /// the page it is pending on.
    pub(super) fn take(&self, url: &str) -> Option<Arc<PageState>> {
        let url = without_fragment(url);
        self.pages()
            .into_iter()
            .find(|page| page.navigation.take(url))
    }
}

impl PendingNavigation {
    /// The page's main frame started a navigation to `url`: one before it
    /// ended, its permit released.
    pub(super) fn started(&self, url: &str) {
        let entry = Entry {
            url: without_fragment(url).to_owned(),
            taken: false,
            permit: None,
            proxy_permit: None,
        };
        let before = lock(&self.0).replace(entry);
        drop(before);
    }

    /// The pending navigation ended with the page's `load`, or with the
    /// page: its permit is released.
    pub(super) fn ended(&self) {
        let ended = lock(&self.0).take();
        drop(ended);
    }

    /// Takes the pending navigation when a request to `url`, fragment
    /// removed, carries it and no request took it before: whether it did.
    fn take(&self, url: &str) -> bool {
        let mut pending = lock(&self.0);
        match pending.as_mut() {
            Some(entry) if !entry.taken && entry.url == url => {
                entry.taken = true;
                true
            }
            _ => false,
        }
    }

    /// Holds `permit` for the pending navigation until the page's `load`;
    /// released at once when it is no longer pending.
    pub(super) fn hold(&self, permit: Permit) {
        let mut pending = lock(&self.0);
        if let Some(entry) = pending.as_mut() {
            entry.permit = Some(permit);
        } else {
            drop(pending);
            drop(permit);
        }
    }

    /// Holds `permit`, the mandatory proxy Permit of a service-worker-carried
    /// navigation, until the page's `load` or proxy refusal; released at once
    /// when it is no longer pending.
    pub(super) fn hold_proxy(&self, permit: ProxyPermit) {
        let mut pending = lock(&self.0);
        if let Some(entry) = pending.as_mut() {
            entry.proxy_permit = Some(permit);
        } else {
            drop(pending);
            drop(permit);
        }
    }

    /// Takes the mandatory proxy Permit held for the pending navigation, if
    /// any (for example when the proxy itself refuses the carried response).
    pub(super) fn take_proxy(&self) -> Option<ProxyPermit> {
        lock(&self.0)
            .as_mut()
            .and_then(|entry| entry.proxy_permit.take())
    }

    /// Releases the current hop's site gate and mandatory proxy Permits while
    /// keeping the pending navigation active for any redirect hop.
    pub(super) fn release_hop(&self) {
        let released = lock(&self.0)
            .as_mut()
            .map(|entry| (entry.permit.take(), entry.proxy_permit.take()));
        drop(released);
    }

    /// Marks the pending navigation taken for a carried redirect hop and
    /// releases any prior hop's permits before the redirect hop is admitted.
    pub(super) fn mark_taken(&self) {
        let released = lock(&self.0).as_mut().map(|entry| {
            entry.taken = true;
            (entry.permit.take(), entry.proxy_permit.take())
        });
        drop(released);
    }

    /// Releases the current hop's permits after a carried 3xx response and,
    /// when `url` is known, advances the pending URL with `taken = false` so a
    /// service worker following redirects manually (`redirect: "manual"`) is
    /// still matched on its next request.
    pub(super) fn redirect_to(&self, url: Option<&str>) {
        let released = lock(&self.0).as_mut().map(|entry| {
            if let Some(next) = url {
                without_fragment(next).clone_into(&mut entry.url);
                entry.taken = false;
            }
            (entry.permit.take(), entry.proxy_permit.take())
        });
        drop(released);
    }
}

#[cfg(test)]
mod tests {
    use goodfetch_cdp::SessionId as TargetSession;
    use goodfetch_cdp::generated::runtime;
    use goodfetch_test_support::runtime as test_runtime;
    use serde_json::json;

    use super::*;
    use crate::cdp::driver::replay;

    impl Pending {
        fn recorded_browser_ids(&self) -> Vec<BrowserId> {
            lock(&self.worker_browsers).keys().copied().collect()
        }
    }

    fn attached_worker(browser_id: BrowserId, session: &str) -> AttachedTarget {
        AttachedTarget::played(
            browser_id,
            TargetSession(session.to_owned()),
            format!("ctx-{session}"),
            format!("target-{session}"),
        )
    }

    async fn answer_sessions(mut played: replay::Played, expected_sessions: &[&str]) {
        for &expected_session in expected_sessions {
            let cmd = played.command().await;
            assert_eq!(cmd["sessionId"], expected_session);
            played
                .send(&[json!({
                    "id": cmd["id"],
                    "sessionId": cmd["sessionId"],
                    "result": {},
                })])
                .await;
        }
        drop(played);
    }

    #[test]
    fn worker_driver_routes_concurrent_browsers_and_prunes_dropped_ones() {
        test_runtime().block_on(async {
            let ((conn1, io1), played1) = replay::connected();
            let ((conn2, io2), played2) = replay::connected();
            let page1 = PageDriver::played(conn1);
            let page2 = PageDriver::played(conn2);

            let (id1, weak1) = page1.worker_browser();
            let (id2, weak2) = page2.worker_browser();
            assert_ne!(id1, id2);

            let pending = Pending::default();
            pending.record_worker_browser((id1, weak1.clone()));
            pending.record_worker_browser((id2, weak2.clone()));

            let sw1 = pending
                .worker_driver(attached_worker(id1, "sw-1"))
                .expect("browser 1 is live");
            let sw2 = pending
                .worker_driver(attached_worker(id2, "sw-2"))
                .expect("browser 2 is live");

            let (_, _, (), (), ()) = tokio::join!(
                io1.run(),
                io2.run(),
                answer_sessions(played1, &["sw-1"]),
                answer_sessions(played2, &["sw-2", "sw-2b"]),
                async {
                    sw1.command(&runtime::RunIfWaitingForDebuggerParams {})
                        .await
                        .expect("sw1 command routes to browser 1");
                    sw2.command(&runtime::RunIfWaitingForDebuggerParams {})
                        .await
                        .expect("sw2 command routes to browser 2");

                    drop(sw1);
                    drop(page1);
                    assert!(
                        !weak1.is_alive(),
                        "Pending must not retain a dropped browser"
                    );
                    assert!(weak2.is_alive());

                    assert!(
                        pending
                            .worker_driver(attached_worker(id1, "sw-1-late"))
                            .is_none(),
                        "dropped browser 1 must not resolve"
                    );
                    assert_eq!(pending.recorded_browser_ids(), vec![id2]);

                    let sw2_after = pending
                        .worker_driver(attached_worker(id2, "sw-2b"))
                        .expect("browser 2 still resolves after browser 1 dropped");
                    sw2_after
                        .command(&runtime::RunIfWaitingForDebuggerParams {})
                        .await
                        .expect("sw2_after command routes to browser 2");

                    drop(sw2);
                    drop(sw2_after);
                    drop(page2);
                    assert!(!weak2.is_alive());
                },
            );
        });
    }
}
