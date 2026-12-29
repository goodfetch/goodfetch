//! Lease lifecycle signals for raw CDP attaches bound to a crawl work item
//! lease (ADR 0003).

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::lease::{AttachLeaseSignal, LeaseCheck, LeaseEnded};
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::crawl::ATTEMPT_ENDED;
use goodfetch_protocol::page::lend::AttachEndReason;
use tokio::sync::watch;

use super::WorkItemLease;

impl WorkItemLease {
    /// Remaining lease duration on the monotonic clock, or why the lease ended.
    pub(crate) fn remaining(&self) -> Result<Duration, LeaseEnded> {
        self.check()?;
        let expires_at = self.0.state.borrow().lease.expires_at();
        let now = self.0.leases.clock.now();
        Ok(expires_at.saturating_duration_since(now))
    }

    /// Waits until this work item's lease ends (`LeaseEnded::Lost` on expiry
    /// or `LeaseEnded::Released` on attempt release), respecting renewals.
    pub(crate) async fn wait_ended(&self) -> LeaseEnded {
        let mut rx = self.0.state.subscribe();
        let clock = self.0.leases.clock;
        loop {
            if let Err(ended) = self.check() {
                return ended;
            }
            let expires_at = rx.borrow_and_update().lease.expires_at();
            tokio::select! {
                biased;
                changed = rx.changed() => {
                    if changed.is_err() {
                        return LeaseEnded::Released;
                    }
                }
                () = clock.sleep_until(expires_at) => {
                    if let Err(ended) = self.check() {
                        return ended;
                    }
                }
            }
        }
    }

    /// Subscribes a raw CDP attach server (local relay or Browser host) to this
    /// work item's lease: immediately delivers the remaining lease duration on
    /// grant, re-emits the updated remaining duration on every renewal, and
    /// emits `Ended(LeaseLost | LeaseReleased)` as soon as the lease ends
    /// (ADR 0003).
    pub(crate) fn subscribe_attach(
        &self,
        owner: &TaskStarter,
    ) -> Result<watch::Receiver<AttachLeaseSignal>, LeaseEnded> {
        let initial = self.remaining()?;
        let (tx, rx) = watch::channel(AttachLeaseSignal::Active { remaining: initial });
        let lease = self.clone();
        owner.spawn(async move {
            let mut state_rx = lease.0.state.subscribe();
            let clock = lease.0.leases.clock;
            let mut last_expires = state_rx.borrow_and_update().lease.expires_at();
            loop {
                if let Err(ended) = lease.check() {
                    let _ = tx.send(AttachLeaseSignal::Ended(ended.as_attach_reason()));
                    return;
                }
                tokio::select! {
                    biased;
                    () = tx.closed() => return,
                    changed = state_rx.changed() => {
                        if changed.is_err() {
                            let _ = tx.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased));
                            return;
                        }
                        let held = *state_rx.borrow_and_update();
                        if held.released {
                            let _ = tx.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseReleased));
                            return;
                        }
                        let next_expires = held.lease.expires_at();
                        if next_expires > last_expires {
                            last_expires = next_expires;
                            let remaining = next_expires.saturating_duration_since(clock.now());
                            let _ = tx.send(AttachLeaseSignal::Active { remaining });
                        }
                    }
                    () = clock.sleep_until(last_expires) => {
                        if let Err(ended) = lease.check() {
                            let _ = tx.send(AttachLeaseSignal::Ended(ended.as_attach_reason()));
                            return;
                        }
                    }
                }
            }
        });
        Ok(rx)
    }
}

impl LeaseCheck for WorkItemLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        let held = *self.0.state.borrow();
        if held.released {
            return Err(LeaseEnded::Released);
        }
        if held.lease.holds_at(self.0.leases.clock.now()) {
            return Ok(());
        }
        let first = self
            .0
            .state
            .send_if_modified(|held| !std::mem::replace(&mut held.expired, true));
        if first {
            self.discard_with_reason("lease_lost");
            self.trace("expire", &held.lease, None);
        }
        Err(LeaseEnded::Lost)
    }

    /// `attempt_ended`: the handler's page sent nothing more once its
    /// attempt's lease ended (ADRs 0003 and 0087).
    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        let epoch = self.0.state.borrow().lease.epoch();
        let reason = match ended {
            LeaseEnded::Lost => "lease_lost",
            LeaseEnded::Released => self
                .0
                .leases
                .staging
                .ended_reason(&self.0.request.id, epoch),
        };
        CallError::new(
            &ATTEMPT_ENDED,
            format!(
                "the page's attempt ended with its lease ({ended}), so it sent nothing more (`{method}` withheld)"
            ),
            &serde_json::json!({
                "crawl_request_id": &self.0.request.id,
                "reason": reason,
            }),
        )
    }

    /// Its attempt: its work item, the crawl request, under its epoch.
    fn effect_attempt(&self) -> Option<EffectAttempt> {
        Some(EffectAttempt {
            crawl_request_id: self.0.request.id.clone(),
            lease_epoch: self.0.state.borrow().lease.epoch(),
        })
    }
}
