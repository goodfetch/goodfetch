//! The pools' rules (ADRs 0006, 0021, 0035, 0059, 0088 and 0093): which
//! Session serves a request, how an attempt's ending scores it, and when
//! it is retired. A crawl keeps the Run's pool, which every Label that sets
//! none of the keys a login rests on shares, and one pool per Label that
//! sets one (`labels`), so a logged-in section of a site and its public
//! section never share a Session. In each pool, under
//! `session.pool.growth: on_demand`, the default (#2178), a request goes to
//! an open Session at its domain's proxy tier that sends from the client it
//! needs, its own HTTP transport or its browser ([`SendsFrom`]), and serves
//! fewer than `session.pool.session_concurrency` requests: one that holds a
//! page first, then, under `session.pool.affinity: host`, one whose last
//! request went to its host, drawn from `Entropy` among those. A new
//! Session opens only when none has room, or when a block left its domain
//! owing one (ADR 0021), and one of the browser client only while a
//! browser-page place can be had, else the request waits. Under `eager`, a
//! request goes to a new Session while the pool has room, as Crawlee's
//! does (#920). Either way a full pool draws among the Sessions open at the
//! tier, and with none open there, a Session drawn among every open one
//! makes room, so `max_size` bounds both clients together.

mod lending;
mod local_addresses;
mod settle;

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use goodfetch_engine::entropy::Entropy;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::page::SessionId;
use rusqlite::Connection;

pub use self::local_addresses::{LocalAddressing, Rotated};
use self::settle::Retirement;
use crate::escalation::Ladder;
pub use crate::escalation::SettleOutcome;
use crate::labels::PoolKey;
use crate::settings::{Affinity, Growth, PoolSettings};
use crate::store::{self, Changes, SendsFrom, StoredSession, StoredTier};

/// Internal lookup key for a Session, avoiding formatted [`SessionId`] strings
/// in hot-path maps and sets.
type SessionKey = (PoolKey, u64);

/// What an attempt's ending says of the Session that served it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Its page succeeded.
    Success,
    /// Its site refused the page, for this Block cause.
    Blocked(BlockCause),
    /// Its site refused the page its own transport sent on the tier its
    /// Label's comparison chose, which the comparison answers by sampling
    /// the Label again before any proxy tier moves (#2419).
    TransportRefused,
    /// Its page failed its Page check.
    PageCheckFailed,
    /// Its Session's login was lost and not recovered (`logged_out`, ADR 0006):
    /// retires a non-exempt Session so its replacement opens fresh.
    LoggedOut,
    /// A Wall allowance refetch was refused by the site (ADR 0052): never
    /// scores down, retires, rotates, or escalates the Session. Wired once
    /// Wall allowance refetch lands (issue 757).
    WallRefetchRefused,
    /// Its ending says nothing of the Session, such as a handler's own
    /// failure or skip.
    Neutral,
}

/// What separates a Label's name from a Session's position in the ID of a
/// Session of that Label's pool, `<label>.session-<n>`; the Run's pool's
/// Sessions are `session-<n>`.
const LABEL_MARK: &str = ".session-";

/// What a Session's ID starts with in the Run's pool.
const RUN_MARK: &str = "session-";

/// An open Session of a pool.
#[derive(Debug)]
struct Open {
    stored: StoredSession,
    /// Whether its next page is its first since the crawl resumed.
    revalidate: bool,
    /// Its 0-based ordinal among browser Sessions opened in its pool, used to
    /// pick its source from `session.pool.sources` (#1081); `None` for
    /// transport-only Sessions.
    source_ordinal: Option<u64>,
    /// The host its last request went to, which `session.pool.affinity:
    /// host` prefers; in memory only.
    last_host: Option<String>,
    /// Whether it keeps a page open between two requests, which a draw
    /// prefers; in memory only.
    holds_page: bool,
}

impl Open {
    fn new(stored: StoredSession, revalidate: bool, source_ordinal: Option<u64>) -> Self {
        Self {
            stored,
            revalidate,
            source_ordinal,
            last_host: None,
            holds_page: false,
        }
    }
}

/// What a request a pool's Session serves wants of it: the domain key its
/// proxy tier and blocks are kept under, the host it goes to, and the
/// client it sends from.
#[derive(Clone, Copy, Debug)]
pub struct Wanted<'a> {
    /// Its domain key.
    pub domain_key: &'a str,
    /// Its URL's host.
    pub host: &'a str,
    /// The client it sends from.
    pub sends_from: SendsFrom,
}

/// What a pool holds open for a draw: the proxy tier the draw's domain is
/// at, whether the pool has room for one Session more, its open Sessions
/// of the draw's client at that tier and every open Session, by their
/// positions.
struct Drawable {
    tier: ProxyTier,
    room: bool,
    at_tier: Vec<u64>,
    every: Vec<u64>,
}

/// The Sessions of one pool.
#[derive(Debug, Default)]
struct Sessions {
    open: BTreeMap<u64, Open>,
    /// How many it ever opened.
    opened: u64,
    /// How many browser Sessions it ever opened, for round-robin
    /// `session.pool.sources` rotation (#1081).
    browser_opened: u64,
}

/// Lifecycle notices recorded by pool transitions since the last call to
/// [`SessionPool::drain_notices`]: retired Sessions ready to close, and
/// Sessions that rotated within a blocked local-address block.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolNotices {
    /// Retired Sessions no attempt holds any more, whose browser contexts
    /// and HTTP transports may close.
    pub closable: Vec<SessionId>,
    /// Sessions that rotated within a blocked local-address block, for the
    /// Run report.
    pub rotated: Vec<Rotated>,
}

/// A crawl's Session pools: each pool's open Sessions, each domain's proxy
/// tier and whether it moved to the browser tier, the attempts each
/// Session serves, and what changed since run state last took it.
#[derive(Debug)]
pub struct SessionPool {
    entropy: Entropy,
    pools: BTreeMap<PoolKey, Sessions>,
    tiers: BTreeMap<String, StoredTier>,
    /// How many attempts each Session drawn serves now.
    serving: BTreeMap<SessionKey, u64>,
    /// Attach requests waiting for the other work items on their Session.
    reservations: BTreeSet<SessionKey>,
    /// Keep a retired row while a holder can still lend its Page. A peer's
    /// settlement may have taken its score for a write that is still queued.
    retiring: BTreeMap<SessionKey, StoredSession>,
    /// The retired Sessions no attempt holds, not yet taken.
    closable: Vec<SessionId>,
    /// Sessions opened, served, scored, or retired since the last write.
    changed_sessions: BTreeMap<SessionKey, StoredSession>,
    /// Domain tier and escalation changes since the last write.
    changed_tiers: BTreeMap<String, StoredTier>,
    /// Local-address blocks newly blocked since the last write, by domain key.
    changed_blocked: BTreeSet<(String, String)>,
    /// How its Sessions take local addresses, if they do.
    local: Option<LocalAddressing>,
    /// The rotation's next position.
    next_ordinal: u64,
    /// The address blocks a block retired a Session of, by domain key.
    blocked: BTreeMap<String, BTreeSet<String>>,
    /// The position of the Session a block retired, by domain key, which
    /// its replacement keeps through a proxy.
    replaced: BTreeMap<String, u64>,
    /// The Sessions that rotated within a block, not yet taken.
    rotated: Vec<Rotated>,
    /// The domain keys a block that retired a Session left owing a new
    /// one, which their next on-demand draw opens (ADR 0021); in memory
    /// only.
    owed: BTreeSet<String>,
    /// The Run's configured proxy-tier escalation ladder (ADR 0021; spec
    /// #600): empty when no paid proxy pool is configured.
    ladder: Ladder,
    /// When each escalated domain's next periodic trial on the cheaper kind
    /// is due (spec #600; ADR 0021); in memory only.
    next_trial_at: BTreeMap<String, SystemTime>,
    /// The active trial Session for each domain currently in
    /// [`crate::escalation::State::Trialing`]; in memory only.
    trial_sessions: BTreeMap<String, SessionKey>,
    /// Pools whose browser Sessions are exempt from rotation, retirement,
    /// and proxy-tier escalation (ADR 0056: a Profile directory used in place
    /// or a Borrowed browser); in memory only.
    exempt: BTreeSet<PoolKey>,
}

impl SessionPool {
    /// The pools of the run file `connection` reads: empty for a crawl that
    /// starts, and for one that resumes its Sessions as they were, each
    /// revalidated on its first page (ADR 0006).
    ///
    /// # Errors
    ///
    /// When the run file cannot be read.
    pub fn open(connection: &Connection, entropy: Entropy) -> rusqlite::Result<Self> {
        let stored = store::read(connection)?;
        let mut pools: BTreeMap<PoolKey, Sessions> = BTreeMap::new();
        for (pool, opened) in stored.opened {
            pools.entry(pool).or_default().opened = opened;
        }
        for (pool, browser_opened) in stored.browser_opened {
            pools.entry(pool).or_default().browser_opened = browser_opened;
        }
        for ((pool, position), session) in stored.open {
            let source_ordinal = stored
                .browser_ordinals
                .get(&(pool.clone(), position))
                .copied();
            pools
                .entry(pool)
                .or_default()
                .open
                .insert(position, Open::new(session, true, source_ordinal));
        }
        Ok(Self {
            entropy,
            pools,
            tiers: stored.tiers,
            serving: BTreeMap::new(),
            reservations: BTreeSet::new(),
            retiring: BTreeMap::new(),
            closable: Vec::new(),
            changed_sessions: BTreeMap::new(),
            changed_tiers: BTreeMap::new(),
            changed_blocked: BTreeSet::new(),
            local: None,
            next_ordinal: stored.next_ordinal,
            blocked: stored.blocked,
            replaced: BTreeMap::new(),
            rotated: Vec::new(),
            owed: BTreeSet::new(),
            ladder: Ladder::default(),
            next_trial_at: BTreeMap::new(),
            trial_sessions: BTreeMap::new(),
            exempt: BTreeSet::new(),
        })
    }

    /// Marks `exempt` pools as exempt from rotation, retirement, and
    /// proxy-tier escalation (ADR 0056: a Profile directory used in place
    /// or a Borrowed browser).
    #[must_use]
    pub fn with_exempt_pools(self, exempt: BTreeSet<PoolKey>) -> Self {
        Self { exempt, ..self }
    }

    /// Whether `pool` is exempt from rotation, retirement, and proxy-tier
    /// escalation (ADR 0056).
    #[must_use]
    pub fn is_exempt(&self, pool: &PoolKey) -> bool {
        self.exempt.contains(pool)
    }

    /// Whether a browser Session in `pool` is exempt from rotation and
    /// retirement (ADR 0056); transport-only site-file readers on `PoolKey::Run`
    /// stay outside the exemption while never evicting the exempt browser
    /// Session.
    fn is_exempt_session(&self, pool: &PoolKey, sends_from: SendsFrom) -> bool {
        sends_from == SendsFrom::Browser && self.exempt.contains(pool)
    }

    /// The 0-based ordinal of the open browser Session `session` among
    /// browser Sessions opened in its pool, used for round-robin
    /// `session.pool.sources` rotation (#1081); `None` for transport-only
    /// Sessions or closed Sessions.
    pub fn source_ordinal(&self, session: &SessionId) -> Option<u64> {
        let (pool, position) = key(session);
        self.pools.get(&pool)?.open.get(&position)?.source_ordinal
    }

    /// The Session of `pool` that serves a request `wanted` at `now`, as
    /// `settings.growth` draws it, which counts as one of its uses, and as
    /// one attempt it serves until [`SessionPool::settle`]. It is never a
    /// Session of the other client. On demand, a Session of the browser
    /// client opens only once `place` says a browser-page place can be had,
    /// asked only then; otherwise none is drawn, `None`, and the request
    /// waits for a Session with room or a place. Eager never asks.
    pub fn draw(
        &mut self,
        pool: &PoolKey,
        wanted: &Wanted<'_>,
        settings: &PoolSettings,
        now: SystemTime,
        place: impl FnOnce() -> bool,
    ) -> Option<ServingSession> {
        if self.is_exempt_session(pool, wanted.sends_from) {
            if self.reserved_session(pool).is_some() {
                return None;
            }
            let position = self.draw_exempt(pool, wanted, settings, now, place)?;
            return Some(self.serving(pool, position, Some(wanted.host)));
        }
        let position = match settings.growth {
            Growth::Eager => self.eager(pool, wanted, settings, now),
            Growth::OnDemand => self.on_demand(pool, wanted, settings, now, place)?,
        };
        Some(self.serving(pool, position, Some(wanted.host)))
    }

    /// The single browser Session of an exempt pool (ADR 0056): reuses the
    /// open browser Session whenever one exists, never opening a second or
    /// retiring on uses/age/concurrency/eager/owed; opens one at the ladder's
    /// base tier on first draw.
    fn draw_exempt(
        &mut self,
        pool: &PoolKey,
        wanted: &Wanted<'_>,
        settings: &PoolSettings,
        now: SystemTime,
        place: impl FnOnce() -> bool,
    ) -> Option<u64> {
        if let Some(position) = self.pools.get(pool).and_then(|sessions| {
            sessions
                .open
                .iter()
                .find(|(_, open)| open.stored.sends_from == SendsFrom::Browser)
                .map(|(position, _)| *position)
        }) {
            return Some(position);
        }
        if settings.growth == Growth::OnDemand && !place() {
            return None;
        }
        let tier = self.ladder.base_tier();
        Some(self.open_session(pool, tier, SendsFrom::Browser, now, wanted.domain_key))
    }

    /// The position an eager draw takes (#920): a new Session while the
    /// pool has room; else one drawn among those open at the domain's
    /// proxy tier; else, with none open there, one drawn among every open
    /// Session makes room for a new one.
    fn eager(
        &mut self,
        pool: &PoolKey,
        wanted: &Wanted<'_>,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> u64 {
        let Wanted {
            domain_key,
            sends_from,
            ..
        } = *wanted;
        let decision = self.draw_decision(domain_key, settings, now);
        let Drawable {
            tier,
            room,
            at_tier,
            every,
        } = self.drawable_at(pool, decision.tier, sends_from, (settings, now));
        let position = if room {
            self.open_session(pool, tier, sends_from, now, domain_key)
        } else if at_tier.is_empty() {
            if !every.is_empty() {
                let making_room = self.pick(&every);
                self.retire(pool, making_room, Retirement::PoolFull);
            }
            self.open_session(pool, tier, sends_from, now, domain_key)
        } else {
            self.pick(&at_tier)
        };
        self.commit_draw_decision(domain_key, decision, (pool.clone(), position));
        position
    }

    /// The position an on-demand draw takes (#2178), `None` when the
    /// request waits: an open Session at the domain's proxy tier of the
    /// client wanted, outside every address block blocked on the domain,
    /// that has room under `session_concurrency`, unless the domain is owed
    /// a new Session; else a new Session, once a place can be had for one
    /// of the browser client, while the pool has room, the domain is owed
    /// one or none is open at the tier, one drawn among every open Session
    /// making room in a full pool; else, in a full pool, one of the busy
    /// Sessions at the tier.
    fn on_demand(
        &mut self,
        pool: &PoolKey,
        wanted: &Wanted<'_>,
        settings: &PoolSettings,
        now: SystemTime,
        place: impl FnOnce() -> bool,
    ) -> Option<u64> {
        let Wanted {
            domain_key,
            host,
            sends_from,
        } = *wanted;
        let decision = self.draw_decision(domain_key, settings, now);
        let Drawable {
            tier,
            room,
            mut at_tier,
            every,
        } = self.drawable_at(pool, decision.tier, sends_from, (settings, now));
        at_tier.retain(|position| !self.in_blocked_block(pool, *position, domain_key));
        let free: Vec<u64> = at_tier
            .iter()
            .copied()
            .filter(|position| {
                settings.session_concurrency.is_none_or(|concurrency| {
                    let serving = self
                        .serving
                        .get(&(pool.clone(), *position))
                        .copied()
                        .unwrap_or_default();
                    serving < concurrency
                })
            })
            .collect();
        let owed = self.owed.contains(domain_key);
        let position = if !owed && !free.is_empty() {
            self.prefer(pool, &free, host, settings.affinity)
        } else if !(room || owed || at_tier.is_empty()) {
            self.prefer(pool, &at_tier, host, settings.affinity)
        } else {
            if sends_from == SendsFrom::Browser && !place() {
                return None;
            }
            if !room && !every.is_empty() {
                let making_room = self.pick(&every);
                self.retire(pool, making_room, Retirement::PoolFull);
            }
            self.owed.remove(domain_key);
            self.open_session(pool, tier, sends_from, now, domain_key)
        };
        self.commit_draw_decision(domain_key, decision, (pool.clone(), position));
        Some(position)
    }

    /// The position drawn among `positions` of `pool`, which hold at least
    /// one: among those that hold a page if any does, then, under
    /// `affinity: host`, among those whose last request went to `host` if
    /// any did.
    fn prefer(&mut self, pool: &PoolKey, positions: &[u64], host: &str, affinity: Affinity) -> u64 {
        let open = self.pools.get(pool).map(|sessions| &sessions.open);
        let narrowed = |positions: &[u64], keeps: &dyn Fn(&Open) -> bool| -> Vec<u64> {
            let kept: Vec<u64> = positions
                .iter()
                .copied()
                .filter(|position| open.and_then(|open| open.get(position)).is_some_and(keeps))
                .collect();
            if kept.is_empty() {
                positions.to_vec()
            } else {
                kept
            }
        };
        let mut drawn = narrowed(positions, &|open| open.holds_page);
        if affinity == Affinity::Host {
            drawn = narrowed(&drawn, &|open| open.last_host.as_deref() == Some(host));
        }
        self.pick(&drawn)
    }

    /// Notes whether the open Session `session` keeps a page open between
    /// two requests, which a draw prefers among those with room; one no
    /// longer open changes nothing.
    pub fn holds_page(&mut self, session: &SessionId, holds: bool) {
        let (pool, position) = key(session);
        if let Some(open) = self.open_mut(&pool, position) {
            open.holds_page = holds;
        }
    }

    /// As [`SessionPool::draw`], for a Session that only reads a site's
    /// files for an attempt, a robots.txt, an AI-use signal file or an RSL
    /// license (#2422): an open Session of `sends_from`'s client at the
    /// domain's proxy tier serves even while the pool has room, one opens
    /// only while none is open and the pool has room, and none is drawn,
    /// `None`, rather than retire a Session to make room.
    pub fn draw_reusing(
        &mut self,
        pool: &PoolKey,
        domain_key: &str,
        sends_from: SendsFrom,
        settings: &PoolSettings,
        now: SystemTime,
    ) -> Option<ServingSession> {
        if sends_from == SendsFrom::Browser && self.reserved_session(pool).is_some() {
            return None;
        }
        let Drawable {
            tier,
            room,
            at_tier,
            ..
        } = self.drawable(pool, domain_key, sends_from, (settings, now));
        let position = if !at_tier.is_empty() {
            self.pick(&at_tier)
        } else if room {
            self.open_session(pool, tier, sends_from, now, domain_key)
        } else {
            return None;
        };
        Some(self.serving(pool, position, None))
    }

    /// What `pool` holds open for a draw on `domain_key` at `now`, sent
    /// from `sends_from`, once the Sessions spent by then are retired.
    fn drawable(
        &mut self,
        pool: &PoolKey,
        domain_key: &str,
        sends_from: SendsFrom,
        (settings, now): (&PoolSettings, SystemTime),
    ) -> Drawable {
        let tier = self.tier_of(domain_key);
        self.drawable_at(pool, tier, sends_from, (settings, now))
    }

    /// What `pool` holds open at `tier` at `now`, sent from `sends_from`,
    /// once the Sessions spent by then are retired.
    fn drawable_at(
        &mut self,
        pool: &PoolKey,
        tier: ProxyTier,
        sends_from: SendsFrom,
        (settings, now): (&PoolSettings, SystemTime),
    ) -> Drawable {
        self.retire_spent(pool, settings, now);
        let pool_exempt = self.exempt.contains(pool);
        let sessions = self.pools.entry(pool.clone()).or_default();
        let at_tier = sessions
            .open
            .iter()
            .filter(|(position, open)| {
                open.stored.proxy_tier == tier
                    && open.stored.sends_from == sends_from
                    && (self.reservations.is_empty()
                        || !self.reservations.contains(&(pool.clone(), **position)))
            })
            .map(|(position, _)| *position)
            .collect();
        Drawable {
            tier,
            room: sessions.open.len() < settings.max_size,
            at_tier,
            every: sessions
                .open
                .iter()
                .filter(|(_, open)| !(pool_exempt && open.stored.sends_from == SendsFrom::Browser))
                .map(|(position, _)| *position)
                .collect(),
        }
    }

    /// The open Session at `position` of `pool`, drawn for a request to
    /// `host`, if it says: one use more, and one attempt more it serves.
    fn serving(&mut self, pool: &PoolKey, position: u64, host: Option<&str>) -> ServingSession {
        let open = self
            .pools
            .get_mut(pool)
            .and_then(|sessions| sessions.open.get_mut(&position))
            .expect("invariant: the drawn Session is open");
        open.stored.uses += 1;
        if let Some(host) = host {
            open.last_host = Some(host.to_owned());
        }
        let revalidate = std::mem::take(&mut open.revalidate);
        let serving = ServingSession {
            id: id(pool, position),
            proxy_tier: open.stored.proxy_tier,
            revalidate,
        };
        let session_key = (pool.clone(), position);
        self.changed_sessions
            .insert(session_key.clone(), open.stored.clone());
        *self.serving.entry(session_key).or_default() += 1;
        serving
    }

    /// Drains every lifecycle notice recorded since the last call: retired
    /// Sessions ready to close, and Sessions that rotated within a blocked
    /// local-address block.
    pub fn drain_notices(&mut self) -> PoolNotices {
        if self.closable.is_empty() && self.rotated.is_empty() {
            return PoolNotices::default();
        }
        PoolNotices {
            closable: std::mem::take(&mut self.closable),
            rotated: std::mem::take(&mut self.rotated),
        }
    }

    /// What changed since the last call, for the run-state writer.
    pub fn changes(&mut self) -> Changes {
        Changes::from_parts(
            std::mem::take(&mut self.changed_sessions),
            std::mem::take(&mut self.changed_tiers),
            std::mem::take(&mut self.changed_blocked),
        )
    }

    fn open_mut(&mut self, pool: &PoolKey, position: u64) -> Option<&mut Open> {
        self.pools
            .get_mut(pool)
            .and_then(|sessions| sessions.open.get_mut(&position))
    }

    /// Opens a Session of `pool` at `tier`, sending from `sends_from`, for
    /// a request on `domain_key` and answers its position.
    fn open_session(
        &mut self,
        pool: &PoolKey,
        tier: ProxyTier,
        sends_from: SendsFrom,
        now: SystemTime,
        domain_key: &str,
    ) -> u64 {
        let position = self.pools.get(pool).map_or(0, |sessions| sessions.opened) + 1;
        let address_ordinal = self.opening_ordinal(pool, position, domain_key);
        let sessions = self.pools.entry(pool.clone()).or_default();
        sessions.opened = position;
        let source_ordinal = match sends_from {
            SendsFrom::Browser => {
                let ordinal = sessions.browser_opened;
                sessions.browser_opened += 1;
                Some(ordinal)
            }
            SendsFrom::Transport => None,
        };
        let stored = StoredSession {
            proxy_tier: tier,
            sends_from,
            opened_at: now,
            uses: 0,
            error_score: 0.0,
            retired_because: None,
            was_lent: false,
            address_ordinal,
        };
        sessions
            .open
            .insert(position, Open::new(stored, false, source_ordinal));
        position
    }

    /// The position drawn among `positions`, which hold at least one.
    fn pick(&mut self, positions: &[u64]) -> u64 {
        let count = u64::try_from(positions.len()).unwrap_or(u64::MAX);
        let drawn = usize::try_from(self.entropy.next_u64() % count).unwrap_or_default();
        positions[drawn]
    }
}

/// The ID of the Session at `position` of `pool`.
fn id(pool: &PoolKey, position: u64) -> SessionId {
    match pool {
        PoolKey::Run => SessionId(format!("{RUN_MARK}{position}")),
        PoolKey::Label(label) => SessionId(format!("{label}{LABEL_MARK}{position}")),
    }
}

/// The pool and the position a Session's ID names; position 0, which
/// names none, for an ID the pool never gave.
fn key(id: &SessionId) -> SessionKey {
    let parsed = |position: &str| position.parse().unwrap_or_default();
    match id.0.rsplit_once(LABEL_MARK) {
        Some((label, position)) => (PoolKey::Label(label.to_owned()), parsed(position)),
        None => (
            PoolKey::Run,
            id.0.strip_prefix(RUN_MARK).map(parsed).unwrap_or_default(),
        ),
    }
}

#[cfg(test)]
mod tests;
