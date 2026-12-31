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
//! `Fetch.continueResponse` + `Network.getResponseBody` = 4 commands, 2 pauses).
//! Under `crawl.browser.spare_page: blank`, clean release navigates the kept
//! hop page to `about:blank` off the hop's return path (counted in
//! `C7.release_commands`). A hop that fails, gets a cut body, or is aborted /
//! dropped closes its page instead of keeping it. A kept hop page closes when
//! its Session retires, when its browser is recycled, or after
//! `crawl.browser.spare_page_idle` with no hop.

use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::tasks::TaskStarter;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::Instrument as _;

use super::spare_store::{
    KeptPage, KeptPageStack, KeptReleaseWatch, navigate_blank_if_configured, next_kept_order,
    take_ready_kept,
};
use super::{EnginePage, EngineWork, Session, lease_holds};
use crate::cdp::driver::{PageDriver, counted_as_releasing};
use crate::page_value::{PageValue, ReleaseOptions, SparePageMode};
use crate::pool::InBrowser;

/// Bounded cumulative decoded body-byte ceiling after which a reused hidden hop
/// page closes on release so Chromium drops its target-scoped durable message
/// buffer instead of retaining prior hops indefinitely (#4467).
const MAX_HOP_RETAINED_BYTES: u64 = 16 * 1024 * 1024;

fn hop_retained_ceiling(max_body_size: u64) -> u64 {
    max_body_size.min(MAX_HOP_RETAINED_BYTES)
}

/// One hidden browser-fetch hop page kept idle in its Session between HTTP hops.
pub(super) struct KeptHopPage {
    pub(super) order: u64,
    pub(super) driver: PageDriver,
    pub(super) in_browser: InBrowser,
    pub(super) owner: TaskStarter,
    pub(super) document_continued: bool,
    pub(super) retained_body_bytes: u64,
    pub(super) cancel: CancellationToken,
    pub(super) ready: watch::Receiver<Option<bool>>,
}

impl KeptPage for KeptHopPage {
    fn order(&self) -> u64 {
        self.order
    }

    fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    fn ready(&self) -> &watch::Receiver<Option<bool>> {
        &self.ready
    }

    fn is_lost(&self) -> bool {
        self.driver.is_lost()
    }

    fn is_recycled(&self) -> bool {
        self.in_browser.is_recycled()
    }
}

/// LIFO stack of kept hidden hop pages belonging to one Session, completely
/// separate from program Spare pages.
pub(super) type SessionHopPages = KeptPageStack<KeptHopPage>;

/// Cancels a kept hop page's idle/cleanup timer before closing or dropping it.
pub(super) fn cancel_kept_hop(kept: &KeptHopPage) {
    kept.cancel.cancel();
}

/// Returns a hidden engine page for a browser-fetch HTTP hop on `open`,
/// reusing a kept hop page from `open.hop_pages` when `reuse` is true and
/// one is healthy, or opening a fresh hidden engine page otherwise
/// (ADR 0143; #3266).
///
/// A kept hop page holds no governor `browser_page` admission, as engine
/// pages hold none.
pub(super) async fn hop_engine_page(
    open: &Arc<Session>,
    value: &PageValue,
    reuse: bool,
) -> Result<EnginePage, CallError> {
    if let Some(failed) = open.reopen_failed.get() {
        return Err(failed.clone());
    }
    open.life.call().await?;
    lease_holds(value)?;
    if reuse
        && let Some(pending) = take_ready_kept(
            &open.hop_pages,
            || open.life.serves(),
            |_| {},
            |kept| close_kept_hop_page(open, kept),
            |kept| close_kept_hop_page(open, kept),
        )
        .await
    {
        let kept = pending.take();
        kept.driver.replace_value(value.clone());
        kept.in_browser.record_request_served();
        return Ok(EnginePage {
            driver: kept.driver,
            in_browser: Some(kept.in_browser),
            owner: kept.owner,
            document_continued: kept.document_continued,
            isolated: true,
            retained_body_bytes: kept.retained_body_bytes,
        });
    }
    let page = open.open_engine_page(value, EngineWork::Request).await?;
    page.driver().work().count(Row::HopPagesOpened);
    Ok(page)
}

/// Releases a hidden hop page after a browser-fetch HTTP hop finished
/// cleanly with a whole body: keeps it on `open`'s `hop_pages` when
/// `options.reuse` is true and the page, Session, and browser are healthy,
/// or closes it detached otherwise (ADR 0143; #3266).
pub(super) fn release_hop_page(
    open: &Arc<Session>,
    mut engine_page: EnginePage,
    options: ReleaseOptions,
) {
    let (level, source) = *open.run.governor.share().sample_pressure().borrow();
    let memory_pressured = super::is_memory_pressure(level, source);
    let max_body_size = Limits::of_run(open.run.identity.settings()).max_body_size;
    let within_retained_budget = engine_page.retained_body_bytes == 0
        || engine_page.retained_body_bytes < hop_retained_ceiling(max_body_size);
    let healthy = options.reuse
        && options.healthy
        && !memory_pressured
        && within_retained_budget
        && engine_page.isolated
        && open.life.serves()
        && !engine_page.driver.is_lost()
        && engine_page
            .in_browser
            .as_ref()
            .is_some_and(|b| !b.is_recycled());
    if !healthy {
        drop(engine_page);
        return;
    }
    let Some(in_browser) = engine_page.in_browser.take() else {
        return;
    };
    let driver = engine_page.driver.clone();
    let owner = TaskStarter::clone(&engine_page.owner);
    let document_continued = engine_page.document_continued;
    let retained_body_bytes = engine_page.retained_body_bytes;
    driver.replace_value(PageValue::empty());
    let order = next_kept_order();
    let cancel = CancellationToken::new();
    let (ready_tx, ready_rx) = watch::channel(None);
    let kept = KeptHopPage {
        order,
        driver: driver.clone(),
        in_browser,
        owner,
        document_continued,
        retained_body_bytes,
        cancel: cancel.clone(),
        ready: ready_rx,
    };
    if let Err(kept) = open.hop_pages.push(kept) {
        close_kept_hop_page(open, *kept);
        return;
    }
    let open_session = Arc::clone(open);
    let clock = open.run.identity.clock();
    let span = open.run.identity.span().clone();
    // Release work (`about:blank` under `blank`, plus idle timeout watch)
    // runs off the hop's return path on the Session's owner (ADR 0143, 0146).
    open.owner.spawn(
        async move {
            let cleaned = if options.spare_page == SparePageMode::Blank {
                counted_as_releasing(navigate_blank_if_configured(&driver, options.spare_page))
                    .await
            } else {
                true
            };
            KeptReleaseWatch {
                stack: &open_session.hop_pages,
                order,
                cancel: &cancel,
                ready_tx,
                idle_timeout: options.idle_timeout,
                clock,
            }
            .finish_and_watch(
                cleaned && !driver.is_lost(),
                None,
                std::future::pending::<()>(),
                (),
                |kept, _| close_kept_hop_page(&open_session, kept),
            )
            .await;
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
