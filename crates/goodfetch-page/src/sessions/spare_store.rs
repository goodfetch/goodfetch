//! Storage for Spare browser pages held by a Session between crawl requests
//! (ADR 0143; #2182): LIFO reuse, FIFO eviction, and synchronous teardown of
//! a Spare page's owner parts.

use goodfetch_protocol::page::PageId;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::OpenPage;
use crate::cdp::TargetId;

/// One Spare page held by its Session until its next request reuses it or an
/// eviction, idle timeout, self-navigation, recycle, or retirement closes it.
pub(super) struct SparePage {
    pub(super) order: u64,
    pub(super) last_page_id: PageId,
    pub(super) page: OpenPage,
    pub(super) cancel: CancellationToken,
    pub(super) ready: watch::Receiver<Option<bool>>,
}

/// The Spare pages a Session holds, newest at the back (LIFO reuse, FIFO
/// eviction).
#[derive(Default)]
pub(super) struct SessionSpares {
    inner: crate::sync::Mutex<SparesInner>,
}

#[derive(Default)]
struct SparesInner {
    pages: Vec<SparePage>,
    ended: bool,
}

impl SessionSpares {
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            inner: crate::sync::Mutex::owned(SparesInner::default(), owner),
        }
    }

    /// Pushes `spare` unless the Session already ended; returns `Err(spare)`
    /// when ended so the caller closes it immediately outside the lock.
    pub(super) fn push(&self, spare: SparePage) -> Result<(), Box<SparePage>> {
        let mut inner = self.inner.lock();
        if inner.ended {
            return Err(Box::new(spare));
        }
        inner.pages.push(spare);
        Ok(())
    }

    /// Pops the newest Spare page (LIFO) for reuse by its Session's next
    /// request (ADR 0143).
    pub(super) fn take_newest(&self) -> Option<SparePage> {
        self.inner.lock().pages.pop()
    }

    /// Returns the release order of the oldest Spare page held by this Session,
    /// if any, without removing it.
    pub(super) fn oldest_order(&self) -> Option<u64> {
        self.inner.lock().pages.first().map(|spare| spare.order)
    }

    /// Removes and returns the Spare page with release order `order`, if still
    /// present.
    pub(super) fn take_by_order(&self, order: u64) -> Option<SparePage> {
        let mut inner = self.inner.lock();
        let position = inner.pages.iter().position(|spare| spare.order == order)?;
        Some(inner.pages.remove(position))
    }

    /// Removes and returns the Spare page driving `target`, if still present
    /// (used when a Spare page's target crashes or is destroyed in the browser).
    fn take_by_target(&self, target: &TargetId) -> Option<SparePage> {
        let mut inner = self.inner.lock();
        let position = inner
            .pages
            .iter()
            .position(|spare| spare.page.driver.target() == *target)?;
        Some(inner.pages.remove(position))
    }

    /// Drains and closes any Spare page matching `target` (used when a Spare
    /// page's target crashes or is destroyed in the browser).
    pub(super) fn drop_dead_target(&self, target: &TargetId) {
        if let Some(spare) = self.take_by_target(target) {
            close_spare_parts(&spare);
            drop(spare);
        }
    }

    /// Drains all Spare pages sitting in browsers that are no longer `Serving`.
    pub(super) fn take_recycled(&self) -> Vec<SparePage> {
        let mut inner = self.inner.lock();
        let mut recycled = Vec::new();
        let mut keep = Vec::with_capacity(inner.pages.len());
        for spare in inner.pages.drain(..) {
            if spare.page.in_browser.is_recycled() {
                recycled.push(spare);
            } else {
                keep.push(spare);
            }
        }
        inner.pages = keep;
        recycled
    }

    /// Drains all Spare pages without marking the Session ended (used on
    /// memory pressure).
    pub(super) fn take_all(&self) -> Vec<SparePage> {
        std::mem::take(&mut self.inner.lock().pages)
    }

    /// Marks the Session ended so no future Spare page is accepted and drains
    /// all held Spare pages.
    pub(super) fn end(&self) -> Vec<SparePage> {
        let mut inner = self.inner.lock();
        inner.ended = true;
        std::mem::take(&mut inner.pages)
    }
}

/// Closes a Spare page's owner parts synchronously (without touching the open
/// `PageOwners` table, which already dropped its old ID at release).
pub(super) fn close_spare_parts(spare: &SparePage) {
    spare.cancel.cancel();
    let owner = &spare.page.owner;
    owner.consent_walls().new_document();
    owner.events().close();
    owner.dialogs().close();
    owner.interception().close();
}
