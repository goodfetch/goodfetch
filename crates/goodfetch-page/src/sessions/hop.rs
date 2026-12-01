//! Kept hidden browser-fetch hop pages held by a Session between HTTP hops
//! under `fetch.tier: auto` (ADR 0143; #3266).
//!
//! Each Session holds its own LIFO stack of kept hop pages ([`SessionHopPages`]),
//! completely separate from program Spare pages (`SessionSpares`): a program's
//! browser-tier page never takes a kept hop page, and a hop never takes a
//! program's Spare page.
//!
//! Under `crawl.browser.page_reuse: true`, a Session keeps one hidden hop page
//! per concurrent hop in flight, set up once (`isolate_opening`) and navigated
//! directly by subsequent hops (`Page.navigate` + `Fetch.continueRequest` +
//! `Fetch.getResponseBody` + `Fetch.continueResponse` = 4 commands, 2 pauses).
//! Under `crawl.browser.spare_page: blank`, clean release navigates the kept
//! hop page to `about:blank` off the hop's return path (counted in
//! `C7.release_commands`). A hop that fails, gets a cut body, or is aborted /
//! dropped closes its page instead of keeping it. A kept hop page closes when
//! its Session retires, when its browser is recycled, or after
//! `crawl.browser.spare_page_idle` with no hop.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::page::SessionId;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::{EnginePage, EngineWork, Session, Sessions, lease_holds};
use crate::cdp::driver::{PageDriver, counted_as_releasing};
use crate::page_value::{PageValue, ReleaseOptions, SparePageMode};
use crate::pool::InBrowser;

/// Monotonic order assigned to each kept hop page as it enters its Session's
/// stack, used to identify one kept page across async idle/cleanup tasks.
fn next_hop_order() -> u64 {
    #[expect(
        clippy::disallowed_types,
        reason = "monotonic atomic sequence for kept hop pages, never locked (ADR 0060)"
    )]
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One hidden browser-fetch hop page kept idle in its Session between HTTP hops.
pub(super) struct KeptHopPage {
    pub(super) order: u64,
    pub(super) driver: PageDriver,
    pub(super) in_browser: InBrowser,
    pub(super) owner: TaskStarter,
    pub(super) document_continued: bool,
    pub(super) cancel: CancellationToken,
    pub(super) ready: watch::Receiver<Option<bool>>,
}

/// LIFO stack of kept hidden hop pages belonging to one Session, completely
/// separate from program Spare pages.
#[derive(Default)]
pub(super) struct SessionHopPages {
    held: crate::sync::Mutex<HeldHopPages>,
}

#[derive(Default)]
struct HeldHopPages {
    pages: Vec<KeptHopPage>,
    ended: bool,
}

impl SessionHopPages {
    /// An empty hop-page stack whose lock notifies `owner` on panic (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            held: crate::sync::Mutex::owned(HeldHopPages::default(), owner),
        }
    }

    /// Pushes `kept` unless the Session has already ended.
    pub(super) fn push(&self, kept: KeptHopPage) -> Result<(), Box<KeptHopPage>> {
        let mut held = self.held.lock();
        if held.ended {
            drop(held);
            return Err(Box::new(kept));
        }
        held.pages.push(kept);
        Ok(())
    }

    /// Pops the newest kept hop page (LIFO) for reuse.
    pub(super) fn take_newest(&self) -> Option<KeptHopPage> {
        self.held.lock().pages.pop()
    }

    /// Removes a specific kept hop page by its `order`.
    pub(super) fn take_by_order(&self, order: u64) -> Option<KeptHopPage> {
        let mut held = self.held.lock();
        let pos = held.pages.iter().position(|page| page.order == order)?;
        Some(held.pages.remove(pos))
    }

    /// Drains all kept hop pages whose browser has been recycled.
    pub(super) fn take_recycled(&self) -> Vec<KeptHopPage> {
        let mut held = self.held.lock();
        let mut taken = Vec::new();
        let mut idx = 0;
        while idx < held.pages.len() {
            if held.pages[idx].in_browser.is_recycled() {
                taken.push(held.pages.remove(idx));
            } else {
                idx += 1;
            }
        }
        taken
    }

    /// Drains all kept hop pages (e.g. on governor memory pressure; #3267).
    pub(super) fn take_all(&self) -> Vec<KeptHopPage> {
        std::mem::take(&mut self.held.lock().pages)
    }

    /// Marks the Session ended so no hop page is kept after, returning every
    /// kept hop page currently held.
    pub(super) fn end(&self) -> Vec<KeptHopPage> {
        let mut held = self.held.lock();
        held.ended = true;
        std::mem::take(&mut held.pages)
    }
}

/// Cancels a kept hop page's idle/cleanup timer before closing or dropping it.
pub(super) fn cancel_kept_hop(kept: &KeptHopPage) {
    kept.cancel.cancel();
}

/// Closes a popped [`KeptHopPage`] if `hop_engine_page` is cancelled while
/// awaiting its release task, preventing target and `InBrowser` leaks.
struct PendingHopTake<'a> {
    open: &'a Arc<Session>,
    kept: Option<KeptHopPage>,
}

impl Drop for PendingHopTake<'_> {
    fn drop(&mut self) {
        if let Some(kept) = self.kept.take() {
            Sessions::close_kept_hop_page(self.open, kept);
        }
    }
}

impl Sessions {
    /// Returns a hidden engine page for a browser-fetch HTTP hop on `session`,
    /// reusing a kept hop page from `open.hop_pages` when `reuse` is true and
    /// one is healthy, or opening a fresh hidden engine page otherwise
    /// (ADR 0143; #3266).
    ///
    /// A kept hop page holds no governor `browser_page` admission, as engine
    /// pages hold none.
    pub(crate) async fn hop_engine_page(
        &self,
        session: &SessionId,
        value: &PageValue,
        reuse: bool,
    ) -> Result<EnginePage, CallError> {
        let open = self
            .index
            .session(session)
            .ok_or_else(|| self.closed_session(session))?;
        if let Some(failed) = &open.reopen_failed {
            return Err(failed.clone());
        }
        open.life.call().await?;
        lease_holds(value)?;
        if reuse {
            while let Some(kept) = open.hop_pages.take_newest() {
                kept.cancel.cancel();
                let mut pending = PendingHopTake {
                    open: &open,
                    kept: Some(kept),
                };
                let ready = {
                    let mut rx = pending
                        .kept
                        .as_ref()
                        .expect("invariant: kept hop held across wait")
                        .ready
                        .clone();
                    rx.wait_for(Option::is_some).await.ok().and_then(|v| *v)
                };
                let kept = pending
                    .kept
                    .take()
                    .expect("invariant: kept hop still held after wait");
                if ready != Some(true)
                    || kept.driver.is_lost()
                    || kept.in_browser.is_recycled()
                    || !open.life.serves()
                {
                    Self::close_kept_hop_page(&open, kept);
                    continue;
                }
                kept.driver.replace_value(value.clone());
                kept.in_browser.record_request_served();
                return Ok(EnginePage {
                    driver: kept.driver,
                    in_browser: Some(kept.in_browser),
                    owner: kept.owner,
                    document_continued: kept.document_continued,
                    isolated: true,
                });
            }
        }
        let page = self
            .engine_page(session, value, EngineWork::Request)
            .await?;
        page.driver().work().count(Row::HopPagesOpened);
        Ok(page)
    }

    /// Releases a hidden hop page after a browser-fetch HTTP hop finished
    /// cleanly with a whole body: keeps it on `session`'s `hop_pages` when
    /// `options.reuse` is true and the page, Session, and browser are healthy,
    /// or closes it detached otherwise (ADR 0143; #3266).
    pub(crate) fn release_hop_page(
        &self,
        session: &SessionId,
        mut engine_page: EnginePage,
        options: ReleaseOptions,
    ) {
        let Some(open) = self.index.session(session) else {
            engine_page.close_detached();
            return;
        };
        let (level, source) = *open.run.governor.share().sample_pressure().borrow();
        let memory_pressured = super::is_memory_pressure(level, source);
        let healthy = options.reuse
            && options.healthy
            && !memory_pressured
            && engine_page.isolated
            && open.life.serves()
            && !engine_page.driver.is_lost()
            && engine_page
                .in_browser
                .as_ref()
                .is_some_and(|b| !b.is_recycled());
        if !healthy {
            engine_page.close_detached();
            return;
        }
        let Some(in_browser) = engine_page.in_browser.take() else {
            return;
        };
        let driver = engine_page.driver.clone();
        let owner = TaskStarter::clone(&engine_page.owner);
        let document_continued = engine_page.document_continued;
        driver.replace_value(PageValue::empty());
        let order = next_hop_order();
        let cancel = CancellationToken::new();
        let (ready_tx, ready_rx) = watch::channel(None);
        let kept = KeptHopPage {
            order,
            driver: driver.clone(),
            in_browser,
            owner,
            document_continued,
            cancel: cancel.clone(),
            ready: ready_rx,
        };
        if let Err(kept) = open.hop_pages.push(kept) {
            Self::close_kept_hop_page(&open, *kept);
            return;
        }
        let open_session = Arc::clone(&open);
        let clock = open.run.identity.clock();
        let span = open.run.identity.span().clone();
        // Release work (`about:blank` under `blank`, plus idle timeout watch)
        // runs off the hop's return path on the Session's owner (ADR 0143, 0146).
        open.owner.spawn(
            async move {
                let cleaned = if options.spare_page == SparePageMode::Blank {
                    counted_as_releasing(async { driver.navigate_blank().await.is_ok() }).await
                } else {
                    true
                };
                if !cleaned || driver.is_lost() {
                    let _ = ready_tx.send_replace(Some(false));
                    if let Some(kept) = open_session.hop_pages.take_by_order(order) {
                        Self::close_kept_hop_page(&open_session, kept);
                    }
                    return;
                }
                let _ = ready_tx.send_replace(Some(true));
                let idle = async {
                    match options.idle_timeout {
                        Some(timeout) => clock.sleep(timeout).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = idle => {}
                }
                if let Some(kept) = open_session.hop_pages.take_by_order(order) {
                    Self::close_kept_hop_page(&open_session, kept);
                }
            }
            .instrument(span),
        );
    }

    /// Closes a kept hop page that was already removed from its Session's
    /// `hop_pages`, on a task of its Session's owner so retirement and Run
    /// end wait for it cleanly.
    pub(super) fn close_kept_hop_page(open: &Arc<Session>, kept: KeptHopPage) {
        cancel_kept_hop(&kept);
        let KeptHopPage {
            driver,
            in_browser,
            document_continued,
            ..
        } = kept;
        let span = open.run.identity.span().clone();
        open.owner.spawn(
            async move {
                if document_continued {
                    crate::cdp::CdpPage::of(&driver).stop_subresources().await;
                }
                driver.close().await;
                drop(in_browser);
            }
            .instrument(span),
        );
    }
}
