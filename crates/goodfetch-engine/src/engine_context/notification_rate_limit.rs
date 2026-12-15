//! Each engine owns the next turn for every Notification destination.
//! The Notification driver sets the rate and allows the burst (ADR 0027).

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::Instant;

use crate::clock::Clock;
use crate::sync::{Mutex, StateOwner};

/// The turns shared by every Notification sender of one engine.
#[derive(Debug)]
pub struct NotificationTurns {
    clock: Clock,
    /// For each destination, when its next send is due at the steady rate.
    due: Mutex<HashMap<String, Instant>>,
}

impl NotificationTurns {
    /// An independent set of turns on `clock`, every destination quiet.
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            due: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn owned(clock: Clock, owner: StateOwner) -> Self {
        Self {
            clock,
            due: Mutex::owned(HashMap::new(), owner),
        }
    }

    /// The clock that all turns are measured on.
    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// Reserves the next send to `destination` at the driver's steady rate.
    pub fn reserve(&self, destination: &str, interval: Duration) -> Instant {
        let mut due = self.due.lock();
        let now = self.clock.now();
        if let Some(due) = due.get_mut(destination) {
            let next = (*due).max(now);
            *due = next + interval;
            next
        } else {
            due.insert(destination.to_owned(), now + interval);
            now
        }
    }
}
