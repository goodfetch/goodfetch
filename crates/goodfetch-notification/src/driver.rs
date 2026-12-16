//! The Notification channel driver (ADR 0129): what every channel shares.
//! A channel fills [`Channel::send`] and its translation point,
//! [`Channel::map_failure`]; the driver waits for the destination's turn,
//! claims the attempt in the delivery ledger, sends, and on a transient
//! failure sends again on the Standard Webhooks schedule, honouring the
//! destination's `Retry-After`, until the attempts run out. A permanent
//! failure fails the delivery at once. Each failure is logged at `warn`,
//! with its name and never the party's text, and counted in the Run trace
//! (`trace/notifications.jsonl`) when a [`RunTrace`] is attached.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::run_state::RunStateError;
use goodfetch_engine::run_trace::{NotificationFailure, RunTrace};

use crate::failure::Failure;
use crate::ledger::{Claim, Entry, Ledger, Settled};
use crate::message::Message;
use crate::rate_limit::RateLimit;

#[cfg(test)]
mod tests;

/// The wait before each attempt, after the previous one failed: the
/// Standard Webhooks schedule. The first attempt goes at once; after the
/// last, the delivery fails.
pub const SCHEDULE: [Duration; 10] = [
    Duration::ZERO,
    Duration::from_secs(5),
    Duration::from_mins(5),
    Duration::from_mins(30),
    Duration::from_hours(2),
    Duration::from_hours(5),
    Duration::from_hours(10),
    Duration::from_hours(14),
    Duration::from_hours(20),
    Duration::from_hours(24),
];

/// The longest `Retry-After` the driver honours: a longer one waits this.
pub const RETRY_AFTER_CAP: Duration = Duration::from_hours(24);

/// One configured Notification channel, such as a `webhook`.
pub trait Channel: Send + Sync {
    /// Why its party did not take a message, before translation.
    type Failure: Send;

    /// Its name in configuration, the delivery ledger's key with the event.
    fn name(&self) -> &str;

    /// Where it sends, the rate limit's key, such as the webhook's host.
    fn destination(&self) -> &str;

    /// Sends `message` once.
    ///
    /// # Errors
    ///
    /// Its party's failure, which [`Self::map_failure`] translates.
    fn send(&self, message: &Message) -> impl Future<Output = Result<(), Self::Failure>> + Send;

    /// The translation point (ADR 0127): `failure` in the failure enum,
    /// [`Failure::Unrecognized`] for one it does not know.
    fn map_failure(&self, failure: Self::Failure) -> Failure;
}

/// The driver of one Run's Notifications.
#[derive(Clone, Debug)]
pub struct Driver {
    ledger: Ledger,
    rate_limit: Arc<RateLimit>,
    clock: Clock,
    trace: Option<RunTrace>,
}

impl Driver {
    /// A driver writing `ledger`, the Run's, spacing sends by `rate_limit`,
    /// which every Run of the engine shares.
    pub fn new(ledger: Ledger, rate_limit: Arc<RateLimit>, clock: Clock) -> Self {
        Self {
            ledger,
            rate_limit,
            clock,
            trace: None,
        }
    }

    /// Attaches `trace` so each failed delivery attempt is counted in the Run's
    /// Notification failure log (`trace/notifications.jsonl`, ADRs 0027 and
    /// 0129; issue 3892).
    #[must_use]
    pub fn with_trace(mut self, trace: RunTrace) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Attaches `trace` when present so each failed delivery attempt is counted
    /// in the Run's Notification failure log (`trace/notifications.jsonl`).
    #[must_use]
    pub fn with_trace_opt(mut self, trace: Option<RunTrace>) -> Self {
        self.trace = trace;
        self
    }

    async fn record_failure(
        &self,
        channel: &str,
        message: &Message,
        attempt: u32,
        failure: &Failure,
    ) {
        let Some(trace) = &self.trace else {
            return;
        };
        let record = NotificationFailure {
            channel: channel.to_owned(),
            failure: failure.name().to_owned(),
            event_id: message.event_id.as_str().to_owned(),
            event: message.event.as_str().to_owned(),
            attempt,
            transient: failure.is_transient(),
            occurred_at: self.clock.wall(),
        };
        if let Err(error) = trace.notification_failure(&record).await {
            tracing::warn!(
                %error,
                channel,
                event = message.event_id.as_str(),
                attempt,
                failure = failure.name(),
                "a Notification delivery failure could not be written to the Run trace"
            );
        }
    }

    /// Delivers `message` on `channel`, or carries on its delivery after a
    /// resume, and answers what the ledger then holds: delivered, failed,
    /// uncertain (in flight when an earlier engine stopped), or sending,
    /// when this engine is already delivering it.
    ///
    /// # Errors
    ///
    /// When the run file cannot be read or written: nothing is sent past a
    /// claim that was not committed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future while it waits leaves the ledger as it was: a
    /// resumed Run carries on. Dropping it while it sends leaves the attempt
    /// claimed, settled `uncertain` by the next run epoch.
    pub async fn deliver<C: Channel>(
        &self,
        channel: &C,
        message: &Message,
    ) -> Result<Entry, RunStateError> {
        self.deliver_inner(channel, message, true).await
    }

    /// Delivers `message` on `channel` for any immediately-due attempt without
    /// waiting through multi-second or multi-hour retry backoffs (ADR 0027).
    ///
    /// On a transient failure, records the scheduled `RetryAt` in the delivery
    /// ledger and returns `Ok(Entry::Waiting { .. })` so Run end does not stall
    /// on retry schedules while keeping the ledger state durable across resume.
    ///
    /// # Errors
    ///
    /// As [`Self::deliver`].
    ///
    /// # Cancel safety
    ///
    /// As [`Self::deliver`].
    pub async fn deliver_now<C: Channel>(
        &self,
        channel: &C,
        message: &Message,
    ) -> Result<Entry, RunStateError> {
        self.deliver_inner(channel, message, false).await
    }

    async fn deliver_inner<C: Channel>(
        &self,
        channel: &C,
        message: &Message,
        wait_for_retries: bool,
    ) -> Result<Entry, RunStateError> {
        let (event, name) = (&message.event_id, channel.name());
        loop {
            let entry = self.ledger.entry(event, name).await?;
            if self.ledger.queued_only()
                && !matches!(entry, Some(Entry::Waiting { attempt: 0, .. }))
            {
                return entry.ok_or(RunStateError::Closed);
            }
            let attempt = match entry {
                None => 0,
                Some(Entry::Waiting { attempt, at }) => {
                    let wait = at.duration_since(self.clock.wall()).unwrap_or_default();
                    if !wait_for_retries && !wait.is_zero() {
                        return Ok(Entry::Waiting { attempt, at });
                    }
                    self.clock.sleep(wait).await;
                    attempt
                }
                Some(Entry::Sending { attempt, .. }) => attempt,
                Some(settled) => return Ok(settled),
            };
            self.rate_limit.wait_turn(channel.destination()).await;
            let claim = match self.ledger.claim(event, name, attempt).await? {
                Claim::Held(entry) => return Ok(entry),
                Claim::Claimed(claim) => claim,
            };
            let failure = match channel.send(message).await {
                Ok(()) => {
                    self.ledger.settle(claim, Settled::Delivered).await?;
                    return Ok(Entry::Delivered { attempt });
                }
                Err(failure) => channel.map_failure(failure),
            };
            if matches!(failure, Failure::Uncertain) {
                tracing::warn!(
                    channel = name,
                    event = event.as_str(),
                    attempt,
                    failure = failure.name(),
                    "a Notification attempt was abandoned and is uncertain"
                );
                self.ledger.settle(claim, Settled::Uncertain).await?;
                return Ok(Entry::Uncertain { attempt });
            }
            tracing::warn!(
                channel = name,
                event = event.as_str(),
                attempt,
                failure = failure.name(),
                "a Notification was not delivered"
            );
            let next = attempt + 1;
            let wait = usize::try_from(next)
                .ok()
                .and_then(|next| SCHEDULE.get(next));
            match wait {
                Some(wait) if failure.is_transient() => {
                    let asked = failure.retry_after().unwrap_or_default();
                    let delay = (*wait).max(asked.min(RETRY_AFTER_CAP));
                    let at = self.clock.point_in_time_after(delay);
                    let retry = Settled::RetryAt { attempt: next, at };
                    self.ledger.settle(claim, retry).await?;
                    self.record_failure(name, message, attempt, &failure).await;
                    if !wait_for_retries && !delay.is_zero() {
                        return Ok(Entry::Waiting { attempt: next, at });
                    }
                }
                _ => {
                    let failed = Settled::Failed(failure.name());
                    self.ledger.settle(claim, failed).await?;
                    self.record_failure(name, message, attempt, &failure).await;
                    return Ok(Entry::Failed {
                        attempt,
                        failure: failure.name().to_owned(),
                    });
                }
            }
        }
    }
}
