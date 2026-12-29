//! A Session's per-Session open-page table ([`HeldPages`]) and shared login
//! detector state (ADRs 0006, 0146, and 0148).
//!
//! `HeldPages`'s lock is owned by its Session's [`StateOwner`](goodfetch_engine::sync::StateOwner),
//! is never nested under [`Index`](super::Index)'s engine-wide membership lock,
//! and drops removed [`OpenPage`] handles strictly outside the lock.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_protocol::page::PageId;

use super::super::OpenPage;

/// The pages a Session holds, by ID, until it ends.
pub(in super::super) struct HeldPages {
    held: crate::sync::Mutex<Held>,
    /// Whether this Session holds a login for ADR 0006's built-in detector
    /// (ticket #2447), shared by every page of the Session.
    login: Arc<crate::recovery::LoginState>,
}

#[derive(Default)]
struct Held {
    pages: BTreeMap<PageId, OpenPage>,
    /// Set once the Session ended: it takes in no page after.
    ended: bool,
}

impl HeldPages {
    /// An empty table of a Session's pages whose lock notifies `owner` on
    /// panic (ADR 0148).
    pub(in super::super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            held: crate::sync::Mutex::owned(Held::default(), owner),
            login: Arc::default(),
        }
    }

    /// Marks that the Session holds a login, for ADR 0006's built-in
    /// detector.
    pub(in super::super) fn mark_login_held(&self) {
        self.login.mark_held();
    }

    /// Whether the Session currently holds a login (#4784).
    pub(in super::super) fn holds_login(&self) -> bool {
        self.login.holds_login()
    }

    /// The Session's shared login state for one page's built-in detector,
    /// marked held first when `held`.
    pub(in super::super) fn login_for_page(&self, held: bool) -> Arc<crate::recovery::LoginState> {
        if held {
            self.login.mark_held();
        }
        Arc::clone(&self.login)
    }

    /// The pages, for one operation.
    fn held(&self) -> crate::sync::MutexGuard<'_, Held> {
        self.held.lock()
    }

    /// Whether the Session has not ended yet.
    pub(in super::super) fn open(&self) -> bool {
        !self.held().ended
    }

    /// Holds the page `page`, `opened`, unless the Session ended: whether
    /// it did.
    #[must_use]
    pub(in super::super) fn hold(&self, page: PageId, opened: OpenPage) -> bool {
        let mut held = self.held();
        if held.ended {
            drop(held);
            // Dropped outside the lock, as a page that goes is.
            drop(opened);
            return false;
        }
        held.pages.insert(page, opened);
        true
    }

    /// The page `page`.
    pub(in super::super) fn get(&self, page: &PageId) -> Option<OpenPage> {
        self.held().pages.get(page).cloned()
    }

    /// Every page, by ID.
    pub(in super::super) fn all(&self) -> Vec<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
            .collect()
    }

    /// Every page's ID.
    pub(in super::super) fn ids(&self) -> Vec<PageId> {
        self.held().pages.keys().cloned().collect()
    }

    /// The first page `found` finds, by ID.
    pub(in super::super) fn find(
        &self,
        found: impl Fn(&OpenPage) -> bool,
    ) -> Option<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .find(|(_, page)| found(page))
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
    }

    /// The page `page` goes.
    pub(in super::super) fn remove(&self, page: &PageId) -> Option<OpenPage> {
        self.held().pages.remove(page)
    }

    /// The Session ends: it takes in no page after, and every page it held
    /// goes, returned to the caller so Page-parts teardown and handle drops
    /// (`Permit`, `InBrowser`) run strictly outside every lock.
    pub(in super::super) fn end(&self) -> Vec<(PageId, OpenPage)> {
        let pages = {
            let mut held = self.held();
            held.ended = true;
            std::mem::take(&mut held.pages)
        };
        pages.into_iter().collect()
    }
}
