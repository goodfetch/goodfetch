//! The engine's index of its Sessions and of their pages, from ID to
//! handle (ADR 0146; spec #578's shape of 2026-10-16), and the pages each
//! Session holds itself. The index is written when a Session opens or
//! ends, and when a page is kept or goes; a Session's pages are its own,
//! so no lock holds every Session of the engine with what it holds. It
//! also keeps, until their Run ends, what a call on a Session a panic
//! closed raises once the Session is gone (ADR 0148).
//!
//! Neither lock is ever taken under the other, nor held across an
//! `.await`: a page is kept in its Session before the index names it, and
//! a Session's end takes it out of the index before its pages go, so a
//! page the index names is always found in its Session, or has just gone.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use goodfetch_engine::CallError;
use goodfetch_engine::live_view::{ControlTimings, LiveViewControlObserver};
use goodfetch_engine::settings::{RunSettings, value_as};
use goodfetch_protocol::live_view::{
    CONTROL_IDLE_RELEASE, CONTROL_IDLE_WARNING, CONTROL_REQUEST_TIMEOUT,
};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;

use super::{OpenPage, Session};
use crate::access_mode::SessionSettings;
use crate::cdp::live_view::WatchedTabs;

/// The engine's Sessions and their pages, each by its ID, to the Session's
/// handle. Clones share them.
#[derive(Clone, Default)]
pub(super) struct Index {
    entries: Arc<crate::sync::Mutex<Entries>>,
    /// Each open Session's tabs, as the Live view watches them, changed
    /// with the entries, once their lock is released.
    watched: WatchedTabs,
}

/// What the index holds.
#[derive(Default)]
struct Entries {
    sessions: BTreeMap<SessionId, Arc<Session>>,
    /// Each page, by its Session, which holds it.
    pages: BTreeMap<PageId, Arc<Session>>,
    /// What a call on a Session a panic of one of its owner's tasks closed
    /// raises, by its ID with its Run's, until its Run ends (ADR 0148).
    panicked: BTreeMap<SessionId, (RunId, CallError)>,
}

impl Index {
    /// An empty index whose lock notifies `owner` on panic (ADR 0148).
    pub(super) fn owned(owner: goodfetch_engine::sync::StateOwner) -> Self {
        Self {
            entries: Arc::new(crate::sync::Mutex::owned(Entries::default(), owner)),
            watched: WatchedTabs::default(),
        }
    }
    /// The entries, for one operation.
    fn entries(&self) -> crate::sync::MutexGuard<'_, Entries> {
        self.entries.lock()
    }

    /// The open Session `session`.
    pub(super) fn session(&self, session: &SessionId) -> Option<Arc<Session>> {
        self.entries().sessions.get(session).cloned()
    }

    /// Its open Sessions' tabs, as the Live view watches them.
    pub(super) fn watched(&self) -> WatchedTabs {
        self.watched.clone()
    }

    /// Names the Session `open` `session`.
    pub(super) fn opened(&self, session: &SessionId, open: Arc<Session>) {
        let run_id = open.run.identity.id().clone();
        let settings = SessionSettings::new(
            &open.settings,
            open.run.identity.settings().map(RunSettings::resolved),
        );
        let timings = ControlTimings {
            idle_warning: value_as(
                &CONTROL_IDLE_WARNING,
                settings.scoped(&CONTROL_IDLE_WARNING).0,
            ),
            idle_release: value_as(
                &CONTROL_IDLE_RELEASE,
                settings.scoped(&CONTROL_IDLE_RELEASE).0,
            ),
            request_timeout: value_as(
                &CONTROL_REQUEST_TIMEOUT,
                settings.scoped(&CONTROL_REQUEST_TIMEOUT).0,
            ),
        };
        let observer: Arc<dyn LiveViewControlObserver> =
            Arc::new(SessionControlObserver(Arc::downgrade(&open)));
        self.entries().sessions.insert(session.clone(), open);
        self.watched
            .session_opened_with(session, Some(run_id), Some(timings), Some(observer));
    }

    /// A panic of one of the Session `session`'s owner's tasks closes it:
    /// a call that no longer finds it raises `error`, until its Run ends.
    pub(super) fn panicked(&self, session: &SessionId, open: &Session, error: CallError) {
        self.entries()
            .panicked
            .insert(session.clone(), (open.run.identity.id().clone(), error));
    }

    /// The `engine_panicked` of the panic that closed the Session
    /// `session`, if one did and its Run has not ended.
    pub(super) fn panic_of(&self, session: &SessionId) -> Option<CallError> {
        self.entries()
            .panicked
            .get(session)
            .map(|(_, error)| error.clone())
    }

    /// The Sessions of the Run `run`.
    pub(super) fn sessions_of(&self, run: &RunId) -> Vec<(SessionId, Arc<Session>)> {
        self.entries()
            .sessions
            .iter()
            .filter(|(_, open)| open.run.identity.id() == run)
            .map(|(session, open)| (session.clone(), Arc::clone(open)))
            .collect()
    }

    /// The Session `open`, named `session`, ends: the index no longer
    /// names it nor its pages.
    pub(super) fn ended(&self, session: &SessionId, open: &Session) {
        open.live_view_control.release();
        let removed = {
            let mut entries = self.entries();
            entries
                .pages
                .retain(|_, held| !std::ptr::eq(Arc::as_ptr(held), open));
            if entries
                .sessions
                .get(session)
                .is_some_and(|named| std::ptr::eq(Arc::as_ptr(named), open))
            {
                entries.sessions.remove(session)
            } else {
                None
            }
        };
        if removed.is_some() {
            self.watched.session_closed(session);
        }
        // Dropped outside the lock, should it be the Session's last handle.
        drop(removed);
    }

    /// Every Session of the Run `run` ends with it: the index no longer
    /// names them nor their pages. Answers them.
    pub(super) fn run_ended(&self, run: &RunId) -> Vec<(SessionId, Arc<Session>)> {
        let ended: Vec<(SessionId, Arc<Session>)> = {
            let mut entries = self.entries();
            entries
                .pages
                .retain(|_, held| held.run.identity.id() != run);
            entries.panicked.retain(|_, (of, _)| of != run);
            let ended: Vec<SessionId> = entries
                .sessions
                .iter()
                .filter(|(_, open)| open.run.identity.id() == run)
                .map(|(session, _)| session.clone())
                .collect();
            ended
                .into_iter()
                .filter_map(|session| {
                    let open = entries.sessions.remove(&session)?;
                    Some((session, open))
                })
                .collect()
        };
        for (session, _) in &ended {
            self.watched.session_closed(session);
        }
        ended
    }

    /// Names the page `page`, which `open`, named `session`, holds, while
    /// the index names `open`: whether it did.
    pub(super) fn kept(&self, page: &PageId, (session, open): (&SessionId, &Arc<Session>)) -> bool {
        let mut entries = self.entries();
        let named = entries
            .sessions
            .get(session)
            .is_some_and(|named| Arc::ptr_eq(named, open));
        if named {
            entries.pages.insert(page.clone(), Arc::clone(open));
        }
        drop(entries);
        if named && let Some(held) = open.pages.get(page) {
            self.watched
                .page_opened(session, page, Arc::new(held.driver.clone()));
        }
        named
    }

    /// The Session that holds the page `page`.
    fn holder(&self, page: &PageId) -> Option<Arc<Session>> {
        self.entries().pages.get(page).cloned()
    }

    /// The page `page`, from the Session that holds it.
    pub(super) fn page(&self, page: &PageId) -> Option<OpenPage> {
        self.holder(page)?.pages.get(page)
    }

    /// The pages of the Run `run`, by ID.
    pub(super) fn pages_of(&self, run: &RunId) -> Vec<(PageId, OpenPage)> {
        self.sessions_of(run)
            .into_iter()
            .flat_map(|(_, open)| open.pages.all())
            .collect()
    }

    /// The page `page` serves its next request as `next`, which `renamed`
    /// is now: its Session holds it, and the index names it, by `next`
    /// alone. Whether it did: not for a page that has gone.
    pub(super) fn renamed(&self, page: &PageId, next: PageId, renamed: OpenPage) -> bool {
        let Some(holder) = self.holder(page) else {
            return false;
        };
        if !holder.pages.renamed(page, next.clone(), renamed) {
            return false;
        }
        let mut entries = self.entries();
        entries.pages.remove(page);
        entries.pages.insert(next, holder);
        true
    }

    /// The page `page` goes: its Session no longer holds it, and the index
    /// no longer names it. Answers it, when it was held.
    pub(super) fn remove_page(&self, page: &PageId) -> Option<OpenPage> {
        let holder = self.holder(page)?;
        let removed = holder.pages.remove(page);
        holder.live_view_control.page_closed(page);
        self.entries().pages.remove(page);
        if let Some(held) = &removed {
            self.watched.page_closed(&held.session, page);
        }
        removed
    }
}

/// Forwards Live view control ownership changes to a Session's
/// [`SessionLiveViewControl`] without extending the Session's lifetime.
struct SessionControlObserver(Weak<Session>);

impl LiveViewControlObserver for SessionControlObserver {
    fn control_taken(&self, holder: &str) {
        if let Some(session) = self.0.upgrade() {
            session.live_view_control.take(holder, &session.pages);
        }
    }

    fn control_released(&self) {
        if let Some(session) = self.0.upgrade() {
            session.live_view_control.release();
        }
    }
}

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

    /// The page `page`, still held, is held as `next`, `renamed`, from now
    /// on: whether it was held.
    pub(super) fn renamed(&self, page: &PageId, next: PageId, renamed: OpenPage) -> bool {
        let earlier = {
            let mut held = self.held();
            let Some(earlier) = held.pages.remove(page) else {
                drop(held);
                drop(renamed);
                return false;
            };
            held.pages.insert(next.clone(), renamed);
            if let Some(slot) = held.order.iter_mut().find(|id| *id == page) {
                *slot = next;
            } else {
                held.order.push(next);
            }
            earlier
        };
        // Dropped outside the lock, as a page that goes is.
        drop(earlier);
        true
    }

    /// The page `page` goes.
    pub(super) fn remove(&self, page: &PageId) -> Option<OpenPage> {
        let mut held = self.held();
        held.order.retain(|id| id != page);
        held.pages.remove(page)
    }

    /// The Session ends: it takes in no page after, and every page it held
    /// goes. Answers their IDs.
    pub(super) fn end(&self) -> Vec<PageId> {
        let pages = {
            let mut held = self.held();
            held.ended = true;
            held.order.clear();
            std::mem::take(&mut held.pages)
        };
        // Dropped outside the lock: a page's admission and its place in its
        // browser go back to locks of their own.
        pages.into_keys().collect()
    }
}
