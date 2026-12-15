//! The driver's rate limit (ADR 0027): at most one send a second to each
//! destination after a burst of five. Each sender reserves its turn at
//! the steady rate, then uses the burst allowance to send early.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification::NotificationTurns;

#[cfg(test)]
mod tests;

/// The steady spacing of sends to one destination.
pub const INTERVAL: Duration = Duration::from_secs(1);

/// How many sends to one destination may go at once after a quiet spell.
pub const BURST: u32 = 5;

/// The limit applied to the turns of each Notification destination.
#[derive(Debug)]
pub struct RateLimit {
    turns: Arc<NotificationTurns>,
}

impl RateLimit {
    /// An independent rate limit on `clock`, every destination quiet.
    pub fn new(clock: Clock) -> Self {
        Self {
            turns: Arc::new(NotificationTurns::new(clock)),
        }
    }

    /// A driver limit using the same turns as the engine's other senders.
    #[must_use]
    pub fn shared(turns: Arc<NotificationTurns>) -> Arc<Self> {
        Arc::new(Self { turns })
    }

    /// Waits for this sender's turn to send to `destination`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future gives up the turn it took, which stays taken:
    /// the senders after it wait as if it had sent.
    pub async fn wait_turn(&self, destination: &str) {
        let next = self.turns.reserve(destination, INTERVAL);
        let clock = self.turns.clock();
        let now = clock.now();
        let turn = next
            .checked_sub(INTERVAL * (BURST - 1))
            .map_or(now, |turn| turn.max(now));
        clock.sleep_until(turn).await;
    }
}
