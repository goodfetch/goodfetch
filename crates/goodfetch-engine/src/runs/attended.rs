//! Per-Run tracking for Attended Sessions that outlive their owning
//! Connection on a Daemon (ADRs 0078 and 0151).
//!
//! Each live Run owns one [`RunAttended`]. Open Attended Sessions register
//! themselves with their resolved `session.attended.unwatched_stop` setting
//! and push changes to their control-lock holder, Live view watcher count, and
//! Automation activity. Active watchers (`session.control(after)`, Run-scoped
//! `events.subscribe`) and armed program handlers (`page.route`,
//! `session.route`, `page.on_dialog`, `session.on_login`) hold RAII guards so
//! teardown and cancellation never leak state.

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::page::SessionId;
use tokio::sync::watch;

use super::ConnectionId;
use crate::sync::{Mutex, StateOwner};

/// Branded identifier for the Daemon Connection that owns a Run's lifecycle
/// (`Runs::on_connection`), kept distinct from transport/RPC connection IDs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunConnectionId(pub(super) ConnectionId);

/// Snapshot of a Run's Attended Session outliving & watching state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct UnwatchedStatus {
    /// Whether anyone is currently watching, holding control, or running
    /// Automation on the Run.
    pub(super) active: bool,
    /// Effective `session.attended.unwatched_stop` across open Attended
    /// Sessions (`None` means `null`, never stop unwatched).
    pub(super) unwatched_stop: Option<Duration>,
    /// Monotonic counter bumped on any watching, control, or read activity so
    /// an armed unwatched-stop timer resets cleanly.
    pub(super) activity: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AttendedSessionEntry {
    unwatched_stop: Option<Duration>,
    held: bool,
    live_view_watchers: usize,
    automation_running: bool,
}

#[derive(Debug, Default)]
struct State {
    sessions: BTreeMap<SessionId, AttendedSessionEntry>,
    last_unwatched_stop: Option<Duration>,
    run_watchers: usize,
    activity: u64,
    active_handlers: BTreeMap<ConnectionId, usize>,
    handlers_at_close: BTreeSet<ConnectionId>,
}

#[derive(Debug)]
struct Inner {
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

impl Inner {
    fn notify(&self) {
        self.changes.send_modify(|rev| *rev = rev.wrapping_add(1));
    }
}

/// Per-Run handle tracking open Attended Sessions, watchers, control-lock
/// activity, and armed program handlers (ADRs 0078, 0145, and 0151). Clones
/// share state.
#[derive(Clone, Debug)]
pub struct RunAttended {
    inner: Arc<Inner>,
}

/// RAII guard keeping one open Attended Session registered on its Run.
/// Dropping it unregisters the Session and notifies the unwatched-stop watcher.
#[derive(Debug)]
pub struct AttendedSessionGuard {
    inner: Arc<Inner>,
    session_id: SessionId,
}

impl Drop for AttendedSessionGuard {
    fn drop(&mut self) {
        let Some(mut state) = self.inner.state.lock_on_drop() else {
            return;
        };
        if let Some(removed) = state.sessions.remove(&self.session_id) {
            state.last_unwatched_stop = removed.unwatched_stop;
            state.activity = state.activity.wrapping_add(1);
            drop(state);
            self.inner.notify();
        }
    }
}

/// RAII guard keeping a Run-level watcher (`session.control(after)` or
/// Run-scoped `events.subscribe`) registered while active.
#[derive(Debug)]
pub struct AttendedWatchGuard {
    inner: Arc<Inner>,
}

impl Drop for AttendedWatchGuard {
    fn drop(&mut self) {
        let Some(mut state) = self.inner.state.lock_on_drop() else {
            return;
        };
        state.run_watchers = state.run_watchers.saturating_sub(1);
        state.activity = state.activity.wrapping_add(1);
        drop(state);
        self.inner.notify();
    }
}

/// RAII guard tracking an armed program handler (`page.route`, `session.route`,
/// `page.on_dialog`, `session.on_login`) owned by one Daemon Connection.
#[derive(Debug)]
pub struct ProgramHandlerGuard {
    inner: Arc<Inner>,
    connection: ConnectionId,
}

impl Drop for ProgramHandlerGuard {
    fn drop(&mut self) {
        let Some(mut state) = self.inner.state.lock_on_drop() else {
            return;
        };
        if let Some(count) = state.active_handlers.get_mut(&self.connection) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_handlers.remove(&self.connection);
            }
        }
    }
}

impl RunAttended {
    /// Creates an empty [`RunAttended`] whose lock notifies `owner` on panic
    /// (ADR 0148).
    pub(super) fn owned(owner: StateOwner) -> Self {
        let (changes, _) = watch::channel(0);
        Self {
            inner: Arc::new(Inner {
                state: Mutex::owned(State::default(), owner),
                changes,
            }),
        }
    }

    /// Registers an open Attended Session on this Run with its resolved
    /// `session.attended.unwatched_stop` (`None` for `null`, never stop).
    #[must_use]
    pub fn register_session(
        &self,
        session_id: SessionId,
        unwatched_stop: Option<Duration>,
    ) -> AttendedSessionGuard {
        {
            let mut state = self.inner.state.lock();
            state.last_unwatched_stop = unwatched_stop;
            state.sessions.insert(
                session_id.clone(),
                AttendedSessionEntry {
                    unwatched_stop,
                    held: false,
                    live_view_watchers: 0,
                    automation_running: false,
                },
            );
            state.activity = state.activity.wrapping_add(1);
        }
        self.inner.notify();
        AttendedSessionGuard {
            inner: Arc::clone(&self.inner),
            session_id,
        }
    }

    /// Updates a registered Attended Session's control-lock holder, Live view
    /// watcher count, and Automation activity.
    pub fn update_session_turn(
        &self,
        session_id: &SessionId,
        held: bool,
        live_view_watchers: usize,
        automation_running: bool,
    ) {
        let changed = {
            let mut state = self.inner.state.lock();
            let Some(entry) = state.sessions.get_mut(session_id) else {
                return;
            };
            let changed = entry.held != held
                || entry.live_view_watchers != live_view_watchers
                || entry.automation_running != automation_running;
            if changed {
                entry.held = held;
                entry.live_view_watchers = live_view_watchers;
                entry.automation_running = automation_running;
                state.activity = state.activity.wrapping_add(1);
            }
            changed
        };
        if changed {
            self.inner.notify();
        }
    }

    /// Acquires an active watcher guard (e.g., while `session.control(after)`
    /// or Run-scoped `events.subscribe` is in flight), keeping an outliving
    /// Attended Run alive until dropped.
    #[must_use]
    pub fn watch(&self) -> AttendedWatchGuard {
        {
            let mut state = self.inner.state.lock();
            state.run_watchers += 1;
            state.activity = state.activity.wrapping_add(1);
        }
        self.inner.notify();
        AttendedWatchGuard {
            inner: Arc::clone(&self.inner),
        }
    }

    /// Records a point-in-time read or control interaction (such as a one-shot
    /// `session.control` read) so any armed unwatched-stop timer resets.
    pub fn touch_activity(&self) {
        {
            let mut state = self.inner.state.lock();
            state.activity = state.activity.wrapping_add(1);
        }
        self.inner.notify();
    }

    /// Arms a program handler guard for `connection` (`None` on Attached
    /// engines, where Runs always end with the engine).
    #[must_use]
    pub fn arm_program_handler(
        &self,
        connection: Option<RunConnectionId>,
    ) -> Option<ProgramHandlerGuard> {
        let connection = connection?.0;
        {
            let mut state = self.inner.state.lock();
            *state.active_handlers.entry(connection).or_insert(0) += 1;
        }
        Some(ProgramHandlerGuard {
            inner: Arc::clone(&self.inner),
            connection,
        })
    }

    /// Latches whether `connection` holds any active program handler right
    /// before `rpc::serve` cancels in-flight calls on disconnect.
    pub(super) fn mark_connection_closing(&self, connection: ConnectionId) {
        let mut state = self.inner.state.lock();
        if state.active_handlers.get(&connection).copied().unwrap_or(0) > 0 {
            state.handlers_at_close.insert(connection);
        }
    }

    /// Whether `connection` held an active program handler on this Run when it
    /// closed (or still holds one).
    pub(super) fn had_program_handler_on(&self, connection: ConnectionId) -> bool {
        let mut state = self.inner.state.lock();
        state.handlers_at_close.remove(&connection)
            || state.active_handlers.get(&connection).copied().unwrap_or(0) > 0
    }

    /// Whether at least one Attended Session is currently open on this Run.
    pub(super) fn has_open_sessions(&self) -> bool {
        !self.inner.state.lock().sessions.is_empty()
    }

    /// Computes the current unwatched-stop status synchronously.
    pub(super) fn unwatched_status(&self) -> UnwatchedStatus {
        let state = self.inner.state.lock();
        let active = state.run_watchers > 0
            || state
                .sessions
                .values()
                .any(|s| s.held || s.live_view_watchers > 0 || s.automation_running);
        let unwatched_stop = if state.sessions.is_empty() {
            state.last_unwatched_stop
        } else if state.sessions.values().any(|s| s.unwatched_stop.is_none()) {
            None
        } else {
            state
                .sessions
                .values()
                .filter_map(|s| s.unwatched_stop)
                .max()
        };
        UnwatchedStatus {
            active,
            unwatched_stop,
            activity: state.activity,
        }
    }

    /// Subscribes to state changes that may affect the unwatched-stop timer.
    pub(super) fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.changes.subscribe()
    }
}
