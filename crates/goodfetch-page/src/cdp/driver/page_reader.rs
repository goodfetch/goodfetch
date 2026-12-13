//! A Page's one reader (spec #2256, "One reader per Page"): one
//! subscription of the browser's connection, with one bounded buffer,
//! listed under the page's session and under the session of each
//! out-of-process frame and worker one of its parts reads, whose events one
//! task reads and hands on to each part subscribed to it, by session, as the
//! connection hands its own. A part subscribes to its page's reader, never to
//! the connection, so an event of a page's sessions visits one reader in the
//! connection's table, however many parts read it (ADR 0140's
//! `C1.event_visits`).
//!
//! A part's subscription takes the events the connection took in after it
//! subscribed, though the reader hands them on later, and ends as one of the
//! connection's would: its session's target detached, which the reader reads
//! on the page's or a frame's session for a frame or worker and the
//! connection tells it for the page, its holder fell behind, or the
//! connection ended. A reader that fell behind ends every part's
//! subscription, saying so, as each one's would have.
//!
//! The connection hands an event to its subscribers before it hands over a
//! later answer, which a part that reads its events while a command runs,
//! a navigation's or a Gesture's, counts on (#1766, #1770): the reader
//! answers an ask only once it holds no event unread, so a part that takes
//! a command's answer once its reader answered
//! ([`PageReader::after_events`]) finds in its own subscription every event
//! the browser sent before that answer. The reader is also its page's
//! origins watcher (`carry`): it adds the origin of each document its
//! page's session shows, and answers a capture's ask the same way, so the
//! capture lists every origin the browser reported before an answer the
//! capture already holds.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{Mutex, MutexGuard};

use goodfetch_cdp::generated::{dom, page, target};
use goodfetch_cdp::{
    Connection, Event as _, Handing, Handout, MoreSessions, RawEvent, SessionId as TargetSession,
    Subscription, SubscriptionEnd,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::carry::Watcher;
use crate::page_worlds::PageWorlds;

/// Initial exponential backoff before a post-miss closed-shadow re-sync when no
/// invalidating CDP DOM event arrived.
const INITIAL_MISS_BACKOFF: Duration = Duration::from_millis(150);

/// Maximum exponential backoff between post-miss closed-shadow re-syncs.
const MAX_MISS_BACKOFF: Duration = Duration::from_millis(2_400);

/// Maximum number of `(session, context)` entries retained in a page's
/// closed-shadow cache.
const MAX_CLOSED_SHADOW_ENTRIES: usize = 256;

/// Whether a closed-shadow sync is a normal cached check or a retry after a
/// locator probe missed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncMode {
    /// Reuse cached discovery for the same `(session, context)` unless a CDP
    /// invalidation event arrived.
    Cached,
    /// Caller missed after probing the DOM: immediately re-sync if a CDP
    /// invalidation event arrived, else respect exponential backoff.
    AfterMiss,
}

impl SyncMode {
    /// First probe uses [`Self::Cached`]; subsequent post-miss retries use
    /// [`Self::AfterMiss`].
    pub(crate) const fn from_probed(already_probed: bool) -> Self {
        if already_probed {
            Self::AfterMiss
        } else {
            Self::Cached
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct ClosedShadowKey {
    pub(super) session: String,
    pub(super) context: i64,
}

#[derive(Debug)]
struct ClosedShadowEntry {
    pairs: BTreeSet<(i64, i64)>,
    found_roots: bool,
    miss_resyncs: u32,
    next_resync_at: Instant,
    last_used: Instant,
}

#[derive(Debug, Default)]
struct ClosedShadowState {
    all_epoch: u64,
    next_epoch: u64,
    session_epochs: BTreeMap<String, u64>,
    entries: BTreeMap<ClosedShadowKey, ClosedShadowEntry>,
}

impl ClosedShadowState {
    fn epoch_for(&self, session: &str) -> (u64, u64) {
        (
            self.all_epoch,
            self.session_epochs.get(session).copied().unwrap_or(0),
        )
    }
}

/// Token carried across an in-flight `DOM.getDocument` closed-shadow discovery
/// so [`ClosedShadowCache::record`] can preserve exponential backoff across
/// unchanged pair sets and discard stale writes if a CDP invalidation arrived.
#[derive(Debug)]
pub(crate) struct ClosedShadowResync {
    prior_miss_resyncs: u32,
    prior_pairs: Option<BTreeSet<(i64, i64)>>,
    start_epoch: (u64, u64),
}

/// Outcome of checking a page's [`ClosedShadowCache`].
#[derive(Debug)]
pub(crate) enum ClosedShadowDecision {
    /// Cached discovery is still valid; carries whether closed roots exist.
    Hit(bool),
    /// Caller must run `DOM.getDocument(depth: -1, pierce: true)` and pass this
    /// token back to [`ClosedShadowCache::record`].
    Resync(ClosedShadowResync),
}

/// Per-page cache of closed author shadow-root discovery keyed by
/// `(session, execution_context_id)` and invalidated directly from [`read`].
#[derive(Debug, Default)]
pub(super) struct ClosedShadowCache {
    state: Mutex<ClosedShadowState>,
}

impl ClosedShadowCache {
    /// Invalidates all cached entries for `session` and advances its epoch so
    /// any in-flight `DOM.getDocument` does not write stale state back.
    pub(super) fn invalidate_session(&self, session: &str) {
        let mut state = lock(&self.state);
        state.entries.retain(|key, _| key.session != session);
        if state.session_epochs.len() >= MAX_CLOSED_SHADOW_ENTRIES
            && !state.session_epochs.contains_key(session)
        {
            state.session_epochs.clear();
            state.all_epoch = state.all_epoch.wrapping_add(1);
        } else {
            state.next_epoch = state.next_epoch.wrapping_add(1);
            let epoch = state.next_epoch;
            state.session_epochs.insert(session.to_owned(), epoch);
        }
    }

    /// Clears all entries and advances the global epoch when the page's event
    /// reader exits.
    pub(super) fn invalidate_all(&self) {
        let mut state = lock(&self.state);
        state.entries.clear();
        state.session_epochs.clear();
        state.all_epoch = state.all_epoch.wrapping_add(1);
    }

    pub(super) fn check(
        &self,
        key: &ClosedShadowKey,
        mode: SyncMode,
        now: Instant,
    ) -> ClosedShadowDecision {
        let mut state = lock(&self.state);
        let start_epoch = state.epoch_for(&key.session);
        let Some(entry) = state.entries.get_mut(key) else {
            return ClosedShadowDecision::Resync(ClosedShadowResync {
                prior_miss_resyncs: 0,
                prior_pairs: None,
                start_epoch,
            });
        };
        entry.last_used = now;

        match mode {
            SyncMode::Cached => ClosedShadowDecision::Hit(entry.found_roots),
            SyncMode::AfterMiss => {
                if now < entry.next_resync_at {
                    ClosedShadowDecision::Hit(entry.found_roots)
                } else {
                    let prior = entry.miss_resyncs;
                    let prior_pairs = Some(entry.pairs.clone());
                    ClosedShadowDecision::Resync(ClosedShadowResync {
                        prior_miss_resyncs: prior.saturating_add(1),
                        prior_pairs,
                        start_epoch,
                    })
                }
            }
        }
    }

    pub(super) fn record(
        &self,
        key: ClosedShadowKey,
        pairs: BTreeSet<(i64, i64)>,
        resync: &ClosedShadowResync,
        now: Instant,
    ) {
        let mut state = lock(&self.state);
        if state.epoch_for(&key.session) != resync.start_epoch {
            return;
        }

        // Evict stale navigation generations for the same session.
        state.entries.retain(|existing, _| {
            existing.session != key.session || existing.context == key.context
        });

        if state.entries.len() >= MAX_CLOSED_SHADOW_ENTRIES
            && !state.entries.contains_key(&key)
            && let Some(oldest_key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
        {
            state.entries.remove(&oldest_key);
        }

        let pairs_changed = resync
            .prior_pairs
            .as_ref()
            .is_some_and(|prev| prev != &pairs);
        let miss_resyncs = if pairs_changed {
            0
        } else {
            resync.prior_miss_resyncs
        };
        let found_roots = !pairs.is_empty();
        let delay = backoff_delay(miss_resyncs);
        state.entries.insert(
            key,
            ClosedShadowEntry {
                pairs,
                found_roots,
                miss_resyncs,
                next_resync_at: now + delay,
                last_used: now,
            },
        );
    }
}

fn backoff_delay(miss_resyncs: u32) -> Duration {
    let shift = miss_resyncs.min(4);
    let factor = 1u32 << shift;
    INITIAL_MISS_BACKOFF
        .saturating_mul(factor)
        .min(MAX_MISS_BACKOFF)
}

/// How many asks a reader holds unread: a page's parts ask one at a time
/// each, a few at once.
const ASKS: usize = 16;

/// An ask of a reader, answered once it holds no event unread.
type Ask = oneshot::Sender<()>;

/// What a reader's task takes in once: its subscription, its handing and
/// its asks.
type Reading = (Subscription, Handing, mpsc::Receiver<Ask>);

/// A page's one reader, which its drivers and the drivers of its children
/// share.
#[derive(Clone, Debug)]
pub(super) struct PageReader(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    /// The page's own session, which its subscription was made for.
    page: TargetSession,
    /// Where its parts subscribe.
    handout: Handout,
    /// What lists its subscription under a child's session.
    more: MoreSessions,
    /// The children's sessions its subscription is listed under.
    listed: Mutex<BTreeSet<TargetSession>>,
    /// How a part asks it whether it handed on every event the connection
    /// took in so far.
    asks: mpsc::Sender<Ask>,
    /// Its subscription, its handing and its asks, until its task takes
    /// them.
    reading: Mutex<Option<Reading>>,
    /// The isolated worlds kept per frame and document on this page and its
    /// out-of-process frames, dropped on `Page.frameNavigated`,
    /// `Page.frameDetached` and `Target.detachedFromTarget`.
    worlds: PageWorlds,
    /// Per-page closed author shadow-root discovery cache, invalidated directly
    /// from [`read`] on DOM mutations, shadow-root pushes, frame navigations,
    /// frame detaches, and target detaches.
    closed_shadow: ClosedShadowCache,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl PageReader {
    /// The reader of the page on `page`, subscribed to `connection` from
    /// now on, whose events wait for its task ([`Self::reading`]).
    pub(super) fn new(connection: &Connection, page: &TargetSession) -> Self {
        let events = connection.subscribe(Some(page));
        let (handout, handing) = connection.handout();
        let (asks, asked) = mpsc::channel(ASKS);
        Self(Arc::new(Shared {
            page: page.clone(),
            handout,
            more: events.more_sessions(),
            listed: Mutex::default(),
            asks,
            reading: Mutex::new(Some((events, handing, asked))),
            worlds: PageWorlds::for_page(page.0.clone()),
            closed_shadow: ClosedShadowCache::default(),
        }))
    }

    /// The isolated worlds registry for this page and its out-of-process
    /// frames.
    pub(super) fn worlds(&self) -> &PageWorlds {
        &self.0.worlds
    }

    /// The closed author shadow-root discovery cache for this page and its
    /// out-of-process frames.
    pub(super) fn closed_shadow(&self) -> &ClosedShadowCache {
        &self.0.closed_shadow
    }

    /// Whether the page's event reader has already stopped (target detached,
    /// browser closed, or reader fell behind).
    pub(super) fn is_ended(&self) -> bool {
        self.0.asks.is_closed()
    }

    /// Ensures the reader is listed under `session`, a child target's
    /// session, so its navigation and detach events reach the reader.
    pub(super) fn watch_session(&self, session: &TargetSession) {
        if *session != self.0.page {
            let mut listed = lock(&self.0.listed);
            if listed.insert(session.clone()) {
                self.0.more.add(Some(session));
            }
        }
    }

    /// The events of `session`, the page's or one of its children's, that
    /// the connection takes in from now on, which the reader hands on; the
    /// reader is listed under a child's session the first time a part asks.
    pub(super) fn events_on(&self, session: &TargetSession) -> Subscription {
        self.watch_session(session);
        self.0.handout.subscribe(Some(session))
    }

    /// Waits until the reader handed on every event the connection took in
    /// before this was asked; at once once it ended. Its task must have
    /// been spawned ([`Self::reading`]).
    pub(super) async fn caught_up(&self) {
        let (answer, answered) = oneshot::channel();
        if self.0.asks.send(answer).await.is_ok() {
            let _ = answered.await;
        }
    }

    /// The answer of `command`, taken once the reader handed on every event
    /// the connection took in before it: a part that reads its events first
    /// whenever both are ready, as a navigation and a Gesture do, has read
    /// each of them once this answers.
    pub(super) async fn after_events<T>(&self, command: impl Future<Output = T>) -> T {
        let answer = command.await;
        self.caught_up().await;
        answer
    }

    /// The reader's task: it reads the page's events until its subscription
    /// ends, adding each origin to `origins` when given and answering asks,
    /// then ends every part's subscription as its own ended. Only the first
    /// call reads; a later one ends at once.
    pub(super) fn reading(&self, origins: Option<Watcher>) -> impl Future<Output = ()> + use<> {
        let taken = lock(&self.0.reading).take();
        let shared = Arc::clone(&self.0);
        async move {
            if let Some((events, handing, asked)) = taken {
                read(&shared, events, handing, asked, origins).await;
            }
        }
    }
}

/// Reads `events`, handing each on with `handing`, until they end: a
/// child's detach ends its parts' subscriptions first, and `origins`, when
/// given, takes each event of the page's session. An ask, `asked`'s or
/// `origins`', is answered only when no event is left unread.
async fn read(
    shared: &Shared,
    mut events: Subscription,
    mut handing: Handing,
    mut asked: mpsc::Receiver<Ask>,
    mut origins: Option<Watcher>,
) {
    loop {
        let event = tokio::select! {
            biased;
            event = events.next() => event,
            Some(answer) = asked.recv() => {
                let _ = answer.send(());
                continue;
            }
            () = watcher_asked(origins.as_mut()) => continue,
        };
        let Some(event) = event else {
            break;
        };
        if let Some(detached) = event.read::<target::DetachedFromTargetEvent>() {
            let gone = TargetSession(detached.session_id);
            lock(&shared.listed).remove(&gone);
            shared.worlds.session_detached(&gone.0);
            shared.closed_shadow.invalidate_session(&gone.0);
            handing.detached(&gone);
        } else if let Some(navigated) = event.read::<page::FrameNavigatedEvent>() {
            if let Some(session) = session_of(shared, &event) {
                shared
                    .worlds
                    .frame_navigated(&session.0, &navigated.frame.id);
                shared.closed_shadow.invalidate_session(&session.0);
            }
        } else if let Some(detached) = event.read::<page::FrameDetachedEvent>()
            && let Some(session) = session_of(shared, &event)
        {
            shared.worlds.frame_detached(&session.0, &detached.frame_id);
            shared.closed_shadow.invalidate_session(&session.0);
        } else if event.is_any(&[
            dom::DocumentUpdatedEvent::METHOD,
            dom::ShadowRootPushedEvent::METHOD,
        ]) && let Some(session) = session_of(shared, &event)
        {
            shared.closed_shadow.invalidate_session(&session.0);
        }
        handing.hand(&event);
        if let Some(watcher) = &origins
            && event.is_on(&shared.page)
        {
            watcher.read(&event);
        }
    }
    shared.closed_shadow.invalidate_all();
    handing.end(events.ended().unwrap_or(SubscriptionEnd::Disconnected));
    asked.close();
    while let Some(answer) = asked.recv().await {
        let _ = answer.send(());
    }
    if let Some(mut watcher) = origins {
        watcher.close().await;
    }
}

/// The session on which `event` arrived: the page's own or one of its
/// listed child sessions.
fn session_of(shared: &Shared, event: &RawEvent) -> Option<TargetSession> {
    if event.is_on(&shared.page) {
        return Some(shared.page.clone());
    }
    lock(&shared.listed)
        .iter()
        .find(|session| event.is_on(session))
        .cloned()
}

/// A capture's ask of `origins`, answered; never without a watcher.
async fn watcher_asked(origins: Option<&mut Watcher>) {
    match origins {
        Some(watcher) => watcher.asked().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;
