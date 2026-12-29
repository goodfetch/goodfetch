//! Each Session's table of currently open pages and shared login-held marker
//! (ADR 0006, ADR 0146, ADR 0148).
//!
//! Protected by its own `StateOwner`-guarded synchronous lock so page-level
//! lookups never nest inside or around the engine-wide membership lock
//! (`Index`).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_protocol::page::PageId;

use super::OpenPage;

/// The pages a Session holds, by ID, until it ends.
pub(super) struct HeldPages {
    held: crate::sync::Mutex<Held>,
    /// Whether this Session holds a login for ADR 0006's built-in detector
    /// (ticket #2447), shared by every page of the Session.
    login: Arc<crate::recovery::LoginState>,
}

#[derive(Default)]
struct Held {
    pages: BTreeMap<PageId, OpenPage>,
    /// Open page IDs in insertion order (oldest first, newest last).
    order: Vec<PageId>,
    /// Set once the Session ended: it takes in no page after.
    ended: bool,
}

impl HeldPages {
    /// An empty table of a Session's pages whose lock notifies `owner` on
    /// panic (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            held: crate::sync::Mutex::owned(Held::default(), owner),
            login: Arc::default(),
        }
    }

    /// Marks that the Session holds a login, for ADR 0006's built-in
    /// detector.
    pub(super) fn mark_login_held(&self) {
        self.login.mark_held();
    }

    /// Whether the Session currently holds a login (#4784).
    pub(super) fn holds_login(&self) -> bool {
        self.login.holds_login()
    }

    /// The Session's shared login state for one page's built-in detector,
    /// marked held first when `held`.
    pub(super) fn login_for_page(&self, held: bool) -> Arc<crate::recovery::LoginState> {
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
    pub(super) fn open(&self) -> bool {
        !self.held().ended
    }

    /// Holds the page `page`, `opened`, unless the Session ended: whether
    /// it did.
    #[must_use]
    pub(super) fn hold(&self, page: PageId, opened: OpenPage) -> bool {
        let mut held = self.held();
        if held.ended {
            drop(held);
            // Dropped outside the lock, as a page that goes is.
            drop(opened);
            return false;
        }
        if held.pages.insert(page.clone(), opened).is_none() {
            held.order.push(page);
        }
        true
    }

    /// The page `page`.
    pub(super) fn get(&self, page: &PageId) -> Option<OpenPage> {
        self.held().pages.get(page).cloned()
    }

    /// The most recently opened page still held, in insertion order.
    pub(super) fn newest(&self) -> Option<(PageId, OpenPage)> {
        let held = self.held();
        held.order
            .iter()
            .rev()
            .find_map(|id| held.pages.get(id).map(|page| (id.clone(), page.clone())))
    }

    /// Every page, by ID.
    pub(super) fn all(&self) -> Vec<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
            .collect()
    }

    /// Every page's ID.
    pub(super) fn ids(&self) -> Vec<PageId> {
        self.held().pages.keys().cloned().collect()
    }

    /// The first page `found` finds, by ID.
    pub(super) fn find(&self, found: impl Fn(&OpenPage) -> bool) -> Option<(PageId, OpenPage)> {
        self.held()
            .pages
            .iter()
            .find(|(_, page)| found(page))
            .map(|(page_id, page)| (page_id.clone(), page.clone()))
    }

    /// The page `page` goes.
    pub(super) fn remove(&self, page: &PageId) -> Option<OpenPage> {
        let mut held = self.held();
        held.order.retain(|id| id != page);
        held.pages.remove(page)
    }

    /// The Session ends: it takes in no page after, and every page it held
    /// goes, returned to the caller so Page-parts teardown and handle drops
    /// (`Permit`, `InBrowser`) run strictly outside every lock.
    pub(super) fn end(&self) -> Vec<(PageId, OpenPage)> {
        let pages = {
            let mut held = self.held();
            held.ended = true;
            held.order.clear();
            std::mem::take(&mut held.pages)
        };
        pages.into_iter().collect()
    }
}
