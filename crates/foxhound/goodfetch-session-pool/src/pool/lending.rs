//! Attach reservations and lending of pool Sessions (ADRs 0017 and 0056):
//! reserves a serving browser Session for an attach request while peer
//! attempts finish, builds the single-row run-state update committed before
//! granting a loan, and tracks pinned exempt Sessions that cannot serve new
//! draws once lent or reserved.

use std::collections::{BTreeMap, BTreeSet};

use goodfetch_protocol::foxhound::session_pool::{ProxyTier, ServingSession};
use goodfetch_protocol::page::SessionId;

use super::settle::Retirement;
use super::{SessionKey, SessionPool, id, key};
use crate::labels::PoolKey;
use crate::store::{Changes, SendsFrom, StoredSession};

impl SessionPool {
    /// Reserves a serving Session immediately, including one already
    /// retiring while its attempts finish. A second request never waits.
    pub fn reserve_for_lend(&mut self, session: &SessionId) -> bool {
        let session_key = key(session);
        self.serving.contains_key(&session_key)
            && self
                .lend_row(&session_key)
                .is_some_and(|row| row.sends_from == SendsFrom::Browser && !row.was_lent)
            && self.reservations.insert(session_key)
    }

    fn lend_row(&self, (pool, position): &SessionKey) -> Option<&StoredSession> {
        self.retiring.get(&(pool.clone(), *position)).or_else(|| {
            self.pools
                .get(pool)?
                .open
                .get(position)
                .map(|open| &open.stored)
        })
    }

    /// A single hold is exclusive only after the caller has checked its owner.
    pub fn ready_to_lend(&self, session: &SessionId) -> bool {
        let session_key = key(session);
        self.reservations.contains(&session_key) && self.serving.get(&session_key) == Some(&1)
    }

    /// Whether `session` is already permanently withdrawn by a prior lend,
    /// not currently reserved for a pending lend, and exclusively held by one
    /// active attempt so that same holder may lend it again sequentially.
    pub fn already_lent_by_sole_holder(&self, session: &SessionId) -> bool {
        let session_key = key(session);
        !self.reservations.contains(&session_key)
            && self.serving.get(&session_key) == Some(&1)
            && self
                .lend_row(&session_key)
                .is_some_and(|row| row.sends_from == SendsFrom::Browser && row.was_lent)
    }

    /// The one row the writer must commit before the loan is granted. Leave
    /// both the reservation and unrelated staged pool changes intact.
    pub fn lend_changes(&self, session: &SessionId) -> Option<Changes> {
        let session_key = key(session);
        if !self.reservations.contains(&session_key) {
            return None;
        }
        let mut row = self.lend_row(&session_key)?.clone();
        row.was_lent = true;
        if !self.is_exempt(&session_key.0) {
            row.retired_because.get_or_insert(Retirement::Lent.as_str());
        }
        Some(Changes::from_parts(
            BTreeMap::from([(session_key, row)]),
            BTreeMap::new(),
            BTreeSet::new(),
        ))
    }

    /// Releases an abandoned request, or withdraws a granted attach from
    /// future draws. A pinned browser must stay open in place (ADR 0056).
    pub fn finish_reservation(&mut self, session: &SessionId, granted: bool) {
        let session_key = key(session);
        if !self.reservations.remove(&session_key) || !granted {
            return;
        }
        if let Some(retired) = self.retiring.get_mut(&session_key) {
            retired.was_lent = true;
        } else if let Some(open) = self.open_mut(&session_key.0, session_key.1) {
            open.stored.was_lent = true;
            self.retire(&session_key.0, session_key.1, Retirement::Lent);
        }
        // The writer already committed the row, including its latest draw.
        self.changed_sessions.remove(&session_key);
    }

    /// The position and proxy tier of a pinned exempt browser Session that
    /// cannot serve a new request because it is lent or reserved.
    fn reserved_position(&self, pool: &PoolKey) -> Option<(u64, ProxyTier)> {
        if !self.is_exempt(pool) {
            return None;
        }
        self.pools
            .get(pool)?
            .open
            .iter()
            .find_map(|(&position, open)| {
                if open.stored.sends_from != SendsFrom::Browser {
                    return None;
                }
                let reserved = open.stored.was_lent
                    || (!self.reservations.is_empty()
                        && self.reservations.contains(&(pool.clone(), position)));
                reserved.then_some((position, open.stored.proxy_tier))
            })
    }

    /// A pinned browser that cannot serve a new request. The crawl reports
    /// `session_reserved` for it instead of waiting for a browser-page place.
    pub fn reserved_session(&self, pool: &PoolKey) -> Option<ServingSession> {
        let (position, proxy_tier) = self.reserved_position(pool)?;
        Some(ServingSession {
            id: id(pool, position),
            proxy_tier,
            revalidate: false,
        })
    }

    /// A refusal still goes through attempt settlement. Balance its release
    /// without counting a use or letting it release a peer's hold instead.
    pub fn hold_refusal(&mut self, pool: &PoolKey) -> Option<ServingSession> {
        let (position, proxy_tier) = self.reserved_position(pool)?;
        *self.serving.entry((pool.clone(), position)).or_default() += 1;
        Some(ServingSession {
            id: id(pool, position),
            proxy_tier,
            revalidate: false,
        })
    }
}
