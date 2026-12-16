//! Each engine owns the next turn for every Notification destination.
//! The Notification driver sets the rate and allows the burst (ADR 0027).

use std::collections::HashMap;
use std::time::Duration;

use goodfetch_protocol::governor::WorkKind;
use tokio::time::Instant;

use crate::clock::Clock;
use crate::governor::Governor;
use crate::settings::catalog_default;
use crate::sync::{Mutex, StateOwner};

/// The turns shared by every Notification sender of one engine.
#[derive(Debug)]
pub struct NotificationTurns {
    clock: Clock,
    http_ceiling: usize,
    /// For each destination, when its next send is due at the steady rate.
    due: Mutex<HashMap<String, Instant>>,
}

impl NotificationTurns {
    /// An independent set of turns on `clock`, every destination quiet.
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            http_ceiling: default_ceiling(),
            due: Mutex::new(HashMap::new()),
        }
    }

    pub(super) fn owned(clock: Clock, owner: StateOwner, governor: &Governor) -> Self {
        let http_ceiling = governor
            .system_info()
            .borrow()
            .as_ref()
            .map_or_else(default_ceiling, |info| {
                usize::try_from(info.concurrency.http.ceiling).unwrap_or(usize::MAX)
            });
        Self {
            clock,
            http_ceiling,
            due: Mutex::owned(HashMap::new(), owner),
        }
    }

    /// The clock that all turns are measured on.
    pub fn clock(&self) -> Clock {
        self.clock
    }

    /// Reserves the next send to `destination` at the driver's steady rate.
    /// Allow one destination per channel plus the governor's HTTP ceiling
    /// for turnover. At capacity, wait for the first full refill.
    ///
    /// # Cancel safety
    ///
    /// Waiting for space takes no turn. A completed reservation stays taken.
    pub async fn reserve(&self, destination: &str, interval: Duration, channels: usize) -> Instant {
        let capacity = self.http_ceiling.saturating_add(channels);
        loop {
            match self.try_reserve(destination, interval, capacity) {
                Ok(turn) => return turn,
                Err(refill) => self.clock.sleep_until(refill).await,
            }
        }
    }

    fn try_reserve(
        &self,
        destination: &str,
        interval: Duration,
        capacity: usize,
    ) -> Result<Instant, Instant> {
        let mut due = self.due.lock();
        let now = self.clock.now();
        if let Some(due) = due.get_mut(destination) {
            let next = (*due).max(now);
            *due = next + interval;
            return Ok(next);
        }
        if due.len() >= capacity {
            due.retain(|_, refill| *refill > now);
            if due.len() >= capacity {
                return Err(*due
                    .values()
                    .min()
                    .expect("invariant: HTTP ceiling is positive"));
            }
        }
        due.insert(destination.to_owned(), now + interval);
        Ok(now)
    }
}

fn default_ceiling() -> usize {
    usize::try_from(catalog_default::<u64>(WorkKind::Http.ceiling())).unwrap_or(usize::MAX)
}
