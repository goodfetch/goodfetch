//! Shared LIFO/FIFO storage, cancel-safe take guard, and idle-release watcher
//! for kept pages held by a Session between requests (program Spare pages in
//! `spare.rs` and hidden browser-fetch hop pages in `hop.rs`; ADR 0143,
//! #2182, #3266).

use std::future::Future;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_protocol::page::PageId;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::OpenPage;
use crate::cdp::TargetId;
use crate::cdp::driver::PageDriver;
use crate::page_value::SparePageMode;

/// Monotonic order shared by kept pages across a Session so reuse pops the
/// newest page (LIFO) and eviction/cleanup identifies a specific page by order.
pub(super) fn next_kept_order() -> u64 {
    #[expect(
        clippy::disallowed_types,
        reason = "single monotonic counter for kept page release order, never paired with any lock (ADR 0060)"
    )]
    static NEXT_KEPT_ORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT_KEPT_ORDER.fetch_add(1, Ordering::Relaxed)
}

/// Metadata shared by every kept page stored in a [`KeptPageStack`].
pub(super) trait KeptPage {
    fn order(&self) -> u64;
    fn cancel(&self) -> &CancellationToken;
    fn ready(&self) -> &watch::Receiver<Option<bool>>;
    fn is_lost(&self) -> bool;
    fn is_recycled(&self) -> bool;
}

/// LIFO stack of kept pages belonging to one Session, rejecting pushes once
/// the Session has ended.
pub(super) struct KeptPageStack<T> {
    inner: crate::sync::Mutex<KeptStackInner<T>>,
}

struct KeptStackInner<T> {
    pages: Vec<T>,
    ended: bool,
}

impl<T> Default for KeptPageStack<T> {
    fn default() -> Self {
        Self {
            inner: crate::sync::Mutex::default(),
        }
    }
}

impl<T> Default for KeptStackInner<T> {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            ended: false,
        }
    }
}

impl<T> KeptPageStack<T> {
    /// An empty stack whose lock notifies `owner` on panic (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            inner: crate::sync::Mutex::owned(KeptStackInner::default(), owner),
        }
    }

    /// Pushes `page` unless the Session already ended; returns `Err(page)`
    /// when ended so the caller closes it immediately outside the lock.
    pub(super) fn push(&self, page: T) -> Result<(), Box<T>> {
        let mut inner = self.inner.lock();
        if inner.ended {
            drop(inner);
            return Err(Box::new(page));
        }
        inner.pages.push(page);
        Ok(())
    }

    /// Pops the newest kept page (LIFO) for reuse (ADR 0143).
    pub(super) fn take_newest(&self) -> Option<T> {
        self.inner.lock().pages.pop()
    }

    /// Removes and returns the first kept page matching `predicate`.
    pub(super) fn take_where(&self, predicate: impl FnMut(&T) -> bool) -> Option<T> {
        let mut inner = self.inner.lock();
        let position = inner.pages.iter().position(predicate)?;
        Some(inner.pages.remove(position))
    }

    /// Drains all kept pages without marking the Session ended (e.g. on memory
    /// pressure).
    pub(super) fn take_all(&self) -> Vec<T> {
        std::mem::take(&mut self.inner.lock().pages)
    }

    /// Marks the Session ended so no future kept page is accepted and drains
    /// all held pages.
    pub(super) fn end(&self) -> Vec<T> {
        let mut inner = self.inner.lock();
        inner.ended = true;
        std::mem::take(&mut inner.pages)
    }
}

impl<T: KeptPage> KeptPageStack<T> {
    /// Returns the release order of the oldest kept page held by this Session,
    /// if any, without removing it.
    pub(super) fn oldest_order(&self) -> Option<u64> {
        self.inner.lock().pages.first().map(KeptPage::order)
    }

    /// Removes and returns the kept page with release order `order`, if still
    /// present.
    pub(super) fn take_by_order(&self, order: u64) -> Option<T> {
        self.take_where(|page| page.order() == order)
    }

    /// Drains all kept pages sitting in browsers that are no longer `Serving`.
    pub(super) fn take_recycled(&self) -> Vec<T> {
        let mut inner = self.inner.lock();
        let mut recycled = Vec::new();
        let mut keep = Vec::with_capacity(inner.pages.len());
        for page in inner.pages.drain(..) {
            if page.is_recycled() {
                recycled.push(page);
            } else {
                keep.push(page);
            }
        }
        inner.pages = keep;
        recycled
    }
}

/// Closes a popped kept page if the caller is cancelled while awaiting its
/// release cleanup or post-take setup, preventing target and owner leaks.
pub(super) struct PendingKeptTake<T, F: FnOnce(T)> {
    item: Option<T>,
    on_drop: Option<F>,
}

impl<T, F: FnOnce(T)> PendingKeptTake<T, F> {
    pub(super) fn new(item: T, on_drop: F) -> Self {
        Self {
            item: Some(item),
            on_drop: Some(on_drop),
        }
    }

    pub(super) fn as_ref(&self) -> &T {
        self.item
            .as_ref()
            .expect("invariant: kept page held while PendingKeptTake is armed")
    }

    pub(super) fn take(mut self) -> T {
        self.on_drop = None;
        self.item
            .take()
            .expect("invariant: kept page held until PendingKeptTake::take")
    }
}

impl<T, F: FnOnce(T)> Drop for PendingKeptTake<T, F> {
    fn drop(&mut self) {
        if let (Some(item), Some(on_drop)) = (self.item.take(), self.on_drop.take()) {
            on_drop(item);
        }
    }
}

/// Pops the newest healthy kept page from `stack`, cancelling its idle watcher
/// and awaiting its release task under a cancel-safe [`PendingKeptTake`] guard.
pub(super) async fn take_ready_kept<T, P, D, U>(
    stack: &KeptPageStack<T>,
    serves: impl Fn() -> bool,
    mut on_pop: P,
    on_drop: D,
    mut close_unhealthy: U,
) -> Option<PendingKeptTake<T, D>>
where
    T: KeptPage,
    P: FnMut(&T),
    D: FnOnce(T) + Copy,
    U: FnMut(T),
{
    while let Some(kept) = stack.take_newest() {
        kept.cancel().cancel();
        on_pop(&kept);
        let pending = PendingKeptTake::new(kept, on_drop);
        let ready = {
            let mut rx = pending.as_ref().ready().clone();
            rx.wait_for(Option::is_some).await.ok().and_then(|v| *v)
        };
        let item = pending.as_ref();
        if ready != Some(true) || item.is_lost() || item.is_recycled() || !serves() {
            close_unhealthy(pending.take());
            continue;
        }
        return Some(pending);
    }
    None
}

/// Navigates `driver` to `about:blank` when `mode` is [`SparePageMode::Blank`],
/// returning `true` if no navigation was needed or it succeeded.
pub(super) async fn navigate_blank_if_configured(driver: &PageDriver, mode: SparePageMode) -> bool {
    mode != SparePageMode::Blank || driver.navigate_blank().await.is_ok()
}

/// Parameters for the post-cleanup readiness signal and idle-timeout watch
/// shared by Spare pages and kept hop pages.
pub(super) struct KeptReleaseWatch<'a, T> {
    pub(super) stack: &'a KeptPageStack<T>,
    pub(super) order: u64,
    pub(super) cancel: &'a CancellationToken,
    pub(super) ready_tx: watch::Sender<Option<bool>>,
    pub(super) idle_timeout: Option<Duration>,
    pub(super) clock: Clock,
}

impl<T: KeptPage> KeptReleaseWatch<'_, T> {
    /// Signals readiness to any waiting reuser, or removes and closes the page
    /// immediately if release cleanup found it unhealthy; once ready, waits
    /// until cancelled, `extra_trigger` fires, or `idle_timeout` elapses.
    pub(super) async fn finish_and_watch<Reason>(
        self,
        healthy: bool,
        unhealthy_reason: Option<Reason>,
        extra_trigger: impl Future<Output = Reason>,
        idle_reason: Reason,
        close: impl FnOnce(T, Option<Reason>),
    ) {
        if !healthy {
            let _ = self.ready_tx.send_replace(Some(false));
            if let Some(kept) = self.stack.take_by_order(self.order) {
                close(kept, unhealthy_reason);
            }
            return;
        }
        let _ = self.ready_tx.send_replace(Some(true));
        let idle = async {
            match self.idle_timeout {
                Some(timeout) => self.clock.sleep(timeout).await,
                None => std::future::pending().await,
            }
        };
        let reason = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return,
            reason = extra_trigger => reason,
            () = idle => idle_reason,
        };
        if let Some(kept) = self.stack.take_by_order(self.order) {
            close(kept, Some(reason));
        }
    }
}

/// One Spare page held by its Session until its next request reuses it or an
/// eviction, idle timeout, self-navigation, recycle, or retirement closes it.
pub(super) struct SparePage {
    pub(super) order: u64,
    pub(super) last_page_id: PageId,
    pub(super) page: OpenPage,
    pub(super) cancel: CancellationToken,
    pub(super) ready: watch::Receiver<Option<bool>>,
}

impl KeptPage for SparePage {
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
        self.page.driver.is_lost()
    }

    fn is_recycled(&self) -> bool {
        self.page.in_browser.is_recycled()
    }
}

/// The Spare pages a Session holds, newest at the back (LIFO reuse, FIFO
/// eviction).
#[derive(Default)]
pub(super) struct SessionSpares {
    stack: KeptPageStack<SparePage>,
}

impl SessionSpares {
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            stack: KeptPageStack::owned(owner),
        }
    }

    pub(super) fn as_stack(&self) -> &KeptPageStack<SparePage> {
        &self.stack
    }

    /// Pushes `spare` unless the Session already ended; returns `Err(spare)`
    /// when ended so the caller closes it immediately outside the lock.
    pub(super) fn push(&self, spare: SparePage) -> Result<(), Box<SparePage>> {
        self.stack.push(spare)
    }

    /// Returns the release order of the oldest Spare page held by this Session,
    /// if any, without removing it.
    pub(super) fn oldest_order(&self) -> Option<u64> {
        self.stack.oldest_order()
    }

    /// Removes and returns the Spare page with release order `order`, if still
    /// present.
    pub(super) fn take_by_order(&self, order: u64) -> Option<SparePage> {
        self.stack.take_by_order(order)
    }

    /// Drains and closes any Spare page matching `target` (used when a Spare
    /// page's target crashes or is destroyed in the browser).
    pub(super) fn drop_dead_target(&self, target: &TargetId) {
        if let Some(spare) = self
            .stack
            .take_where(|spare| spare.page.driver.target() == *target)
        {
            close_spare_parts(&spare);
            drop(spare);
        }
    }

    /// Drains all Spare pages sitting in browsers that are no longer `Serving`.
    pub(super) fn take_recycled(&self) -> Vec<SparePage> {
        self.stack.take_recycled()
    }

    /// Drains all Spare pages without marking the Session ended (used on
    /// memory pressure).
    pub(super) fn take_all(&self) -> Vec<SparePage> {
        self.stack.take_all()
    }

    /// Marks the Session ended so no future Spare page is accepted and drains
    /// all held Spare pages.
    pub(super) fn end(&self) -> Vec<SparePage> {
        self.stack.end()
    }
}

/// Closes a Spare page's owner parts synchronously (without touching the open
/// page membership table, which already dropped its old ID at release).
pub(super) fn close_spare_parts(spare: &SparePage) {
    spare.cancel.cancel();
    spare.page.owner.close_parts();
}
