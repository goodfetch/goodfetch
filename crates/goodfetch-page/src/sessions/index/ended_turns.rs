//! Bounded FIFO cache of recently ended Attended Session turns (ADR 0151).
//!
//! Retains ended [`SessionTurn`] instances across `session.close` and
//! `run.stop`/`run.finish` so between-poll `session.control(after)` followers
//! cleanly observe the terminal `last: true` state without unbounded memory
//! growth across long-running Daemons.

use std::collections::{BTreeMap, VecDeque};

use goodfetch_protocol::page::SessionId;

use crate::sessions::turn::SessionTurn;

/// Maximum number of ended Attended Session turns retained across
/// `session.close` and `run.stop`/`run.finish`.
const ENDED_TURNS_CAP: usize = 256;

/// Bounded FIFO cache of ended Attended Session turns.
#[derive(Default)]
pub(super) struct EndedTurns {
    by_session: BTreeMap<SessionId, SessionTurn>,
    order: VecDeque<SessionId>,
}

impl EndedTurns {
    pub(super) fn record(&mut self, session: SessionId, turn: SessionTurn) -> Vec<SessionTurn> {
        let mut evicted = Vec::new();
        if let Some(prev) = self.by_session.insert(session.clone(), turn) {
            evicted.push(prev);
            self.order.retain(|id| id != &session);
        }
        self.order.push_back(session);
        while self.by_session.len() > ENDED_TURNS_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            if let Some(turn) = self.by_session.remove(&oldest) {
                evicted.push(turn);
            }
        }
        evicted
    }

    pub(super) fn remove(&mut self, session: &SessionId) -> Option<SessionTurn> {
        let removed = self.by_session.remove(session)?;
        self.order.retain(|id| id != session);
        Some(removed)
    }

    pub(super) fn get(&self, session: &SessionId) -> Option<SessionTurn> {
        self.by_session.get(session).cloned()
    }
}
