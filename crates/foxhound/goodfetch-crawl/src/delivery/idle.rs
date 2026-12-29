//! Idle, keep-alive, wait, and drain lifecycle handling when a crawl's
//! delivery driver has no attempts in flight (RT-12, ADRs 0102, 0139 and 0142).

use std::time::Duration;

use goodfetch_engine::runs::Ending;
use goodfetch_protocol::foxhound::continuous::CRAWL_CONTINUOUS;
use goodfetch_protocol::foxhound::crawl::CRAWL_KEEP_ALIVE;
use goodfetch_protocol::run::StopReason;
use tokio::time::Instant;

use super::continuous::next_websub_event;
use super::failure::AttemptFailure;
use super::{
    Driver, Halt, Serving, effective_resolved, failed, is_memory_pressure, sleep_until, wall_ms,
};
use crate::policy::CrawlPolicy;
use crate::progress::{self, Room};
use crate::run_state::{StateError, Unkeyed};
use crate::work_items::Failure;

/// What the delivery driver does once no page is open and no settlement
/// is being written.
pub(super) enum Idled {
    /// The Run ended: the loop returns.
    Ended,
    /// The loop looks for work again.
    Again,
    /// The loop waits for its next event.
    Waits,
}

/// What a crawl with nothing to deliver now does next.
enum Waited {
    /// It ended the Run, or the Run stopped at once.
    Ended,
    /// The Run is asked to stop at its next safe point.
    Stop(StopReason),
    /// A Sink failed under `crawl.on_sink_failure: stop` while idle.
    SinkFailed(String),
    /// `run.finish` let it finish, a Connection joined to serve it, a `WebSub`
    /// event arrived, or a seed was added: look for work once more.
    Again,
}

/// What a crawl with no attempt in flight does next.
enum Idle {
    /// Admit the work items its queues now hold.
    Admit,
    /// Wait until its admission is ready or the Run stops.
    Wait,
    /// Finish: no work item is pending.
    Done,
}

impl Driver {
    /// Handles a turn with nothing in flight: ends a stopped Run, waits for a
    /// Connection while none serves, and otherwise asks the work items whether
    /// to admit more, wait, or drain the Run.
    pub(super) async fn idled(&mut self, starved: bool) -> Idled {
        self.resolve_ready_drains().await;
        match self.halt.take() {
            Some(Halt::Stop(reason)) => {
                self.end(Ending::Stopped(reason)).await;
                return Idled::Ended;
            }
            Some(Halt::SinkFailed(reason)) => {
                self.end(failed(self.run.identity(), &reason)).await;
                return Idled::Ended;
            }
            None => {}
        }
        if !self.servers.iter_mut().any(Serving::serves) {
            let waited = self.waited(false, None).await;
            return self.after_waited(waited);
        }
        if self.handoffs.is_busy() {
            return Idled::Waits;
        }
        let continuous: bool = effective_resolved(&self.settings, self.tightened_resolved.as_ref())
            .get(&CRAWL_CONTINUOUS);
        match self.when_idle(continuous).await {
            Ok(Idle::Admit) if !starved => Idled::Again,
            Ok(Idle::Admit | Idle::Wait) => Idled::Waits,
            Ok(Idle::Done) => {
                let waited = self.drained().await;
                self.after_waited(waited)
            }
            Err(error) => {
                tracing::error!(%error, run_id = %self.run.identity().id(), "the crawl's work items could not be read");
                self.end(failed(self.run.identity(), &error)).await;
                Idled::Ended
            }
        }
    }

    fn after_waited(&mut self, waited: Waited) -> Idled {
        match waited {
            Waited::Ended => Idled::Ended,
            Waited::Stop(reason) => {
                self.halt = Some(Halt::Stop(reason));
                Idled::Again
            }
            Waited::SinkFailed(reason) => {
                self.halt = Some(Halt::SinkFailed(reason));
                Idled::Again
            }
            Waited::Again => Idled::Again,
        }
    }

    /// Finishes a crawl with no work item left, with what its bounds and caps
    /// cut as its Completeness reasons, unless `crawl.keep_alive`, one of the
    /// settings the Run resolved as it opened, holds it until `run.finish`
    /// lets it finish: until then it waits for new work, as the Run's own
    /// timeout and a stop still end it (RT-12). Before it finishes, it closes
    /// its intake in a job of the Run state's writer that looks once more for
    /// a pending work item: a re-admission or a seed added since its last look
    /// is delivered, and one coming later is refused (#914, #1005). That job
    /// first gives back each work item still leased, whose attempt ended with
    /// its outcome unwritten: retried, it is delivered, and the crawl does not
    /// finish over it. That job, or a batch of its own while the crawl is kept
    /// alive, also writes the tier choices' counts `state` holds that the run
    /// file has not heard of: no lease follows the last draws to carry them
    /// (ADR 0142). A crawl kept alive seals the open batch before it waits, so
    /// what it did is in the file while it waits (ADR 0142). What that job
    /// changed of the crawl's requests by state is counted and shown with the
    /// requests `in_flight`.
    async fn drained(&mut self) -> Waited {
        let resolved = effective_resolved(&self.settings, self.tightened_resolved.as_ref());
        let continuous: bool = resolved.get(&CRAWL_CONTINUOUS);
        let keeps_alive = resolved.get::<bool>(&CRAWL_KEEP_ALIVE) || continuous;
        let retry_max = CrawlPolicy::of(resolved).retry_max;
        if keeps_alive && !self.run.is_let_finish() {
            return self.wait_kept_alive(continuous).await;
        }
        let counted = self.state.counted();
        let lost = AttemptFailure::outcome_not_written("its attempt ended and left it leased");
        let unwritten = Failure {
            code: lost.code,
            message: lost.message,
            details: lost.details,
        };
        let ended_at = self.run.identity().point_in_time();
        // Its answer promises nothing outside (#2117): the Run's end, which
        // follows it, syncs, and so does a later call's refusal, as its own
        // write commits after the close.
        let closed = self
            .state
            .close_if_drained(counted, (unwritten, retry_max), ended_at)
            .await;
        let ending = match closed {
            Ok((short, changed)) => {
                self.state.changed(changed);
                self.show_counted([]).await;
                match short {
                    Some(reasons) => Ending::Finished(reasons),
                    // A work item it gave back is pending in a batch the
                    // next reads must see (ADR 0142), and memory missed it.
                    None => match self.state.spill().seal().await {
                        Ok(()) => return Waited::Again,
                        Err(error) => failed(self.run.identity(), &error),
                    },
                }
            }
            Err(error) => {
                tracing::error!(%error, run_id = %self.run.identity().id(), "the crawl's work items could not be read");
                failed(self.run.identity(), &error)
            }
        };
        self.end(ending).await;
        Waited::Ended
    }

    async fn wait_kept_alive(&mut self, continuous: bool) -> Waited {
        let counted = self.state.counted();
        if !counted.is_empty()
            && let Err(error) = self.state.flush_counted(counted).await
        {
            tracing::warn!(%error, run_id = %self.run.identity().id(), "the tier choices' counts were not written");
        }
        // It waits for new work, for as long as none comes: what it did is
        // sealed into the file first, so a reader sees it now rather than
        // once the open batch's interval passed (ADR 0142).
        if let Err(error) = self.state.seal().await {
            tracing::warn!(%error, run_id = %self.run.identity().id(), "the open batch was not sealed");
        }
        let next_due = if continuous && let Some(due_ms) = self.state.next_revisit_due_at() {
            if due_ms <= wall_ms(self.run.identity()) {
                return Waited::Again;
            }
            let wall = std::time::UNIX_EPOCH + Duration::from_millis(due_ms);
            let instant = self.due_instant(self.run.identity().clock().now(), due_ms);
            Some((wall, instant))
        } else {
            None
        };
        let mut wake_at = self.wake_with_websub(next_due.map(|(_, instant)| instant));
        if let Some(maint) = &self.maintenance {
            let sweep_wake = self.due_instant(
                self.run.identity().clock().now(),
                maint.next_idle_sweep_at_ms(),
            );
            wake_at = Some(wake_at.map_or(sweep_wake, |w| w.min(sweep_wake)));
        }
        let resolved = effective_resolved(&self.settings, self.tightened_resolved.as_ref());
        progress::show_waits(
            &self.run,
            &[],
            resolved,
            self.run.identity().clock().now(),
            Room::None,
            &[],
            &self.fetching.in_flight,
        )
        .await;
        progress::show_idle(&self.run, true, next_due.map(|(wall, _)| wall));
        self.waited(true, wake_at).await
    }

    /// Waits, with nothing to deliver now, until the Run stops at once, is
    /// asked to stop at its next safe point, a Connection joins to serve it, a
    /// seed is added or failures are re-admitted, a Continuous crawl's next
    /// revisit becomes due (`wake_at`), or, `until_finish`, `run.finish` lets
    /// it finish; meanwhile it answers what other tasks ask of the crawl's Run
    /// state, serves what they send its admission's Politeness, and shows what
    /// a write it waited for changed of the crawl's requests by state.
    async fn waited(&mut self, until_finish: bool, wake_at: Option<Instant>) -> Waited {
        let has_websub = self.websub.is_some();
        loop {
            let per_attempt = self.state.per_attempt();
            tokio::select! {
                biased;
                () = self.run.identity().owner().cancelled() => {
                    self.state.close_admission().await;
                    self.release().await;
                    return Waited::Ended;
                }
                reason = self.run.identity().stopping() => return Waited::Stop(reason),
                reason = self.run.sink_failed() => return Waited::SinkFailed(reason),
                Ok(()) = self.pressure.changed(), if !per_attempt => {
                    let (level, source) = *self.pressure.borrow_and_update();
                    self.apply_memory_pressure(is_memory_pressure(level, source)).await;
                }
                Some(event) = next_websub_event(self.websub.as_deref_mut()), if has_websub => {
                    self.handle_websub_event(event).await;
                    return Waited::Again;
                }
                () = self.run.let_finish(), if until_finish => return Waited::Again,
                () = sleep_until(self.run.identity().clock(), wake_at), if wake_at.is_some() => return Waited::Again,
                Some(server) = self.arrivals.joined.recv() => {
                    self.servers.push(Serving::joined(server));
                    return Waited::Again;
                }
                Some(ask) = self.arrivals.asked.next() => {
                    if self.answered(ask).await {
                        return Waited::Again;
                    }
                }
                () = self.state.serve_politeness() => {}
            }
        }
    }

    /// What a crawl with no attempt in flight does next: its queues filled
    /// again from the pending work items when they hold none ready, once any
    /// work item an admission left with no domain key is keyed, which lets
    /// the pending work items go from memory (#2169). Its reads decide with no
    /// seal, knowing in memory each change of the open batch (ADR 0142).
    async fn when_idle(&mut self, continuous: bool) -> Result<Idle, StateError> {
        if self
            .state
            .ready_at(self.run.identity().clock().now())
            .is_some()
        {
            return Ok(Idle::Wait);
        }
        if self.state.key_unkeyed(Unkeyed::Running).await? {
            self.state.spill();
        }
        let let_finish = self.run.is_let_finish();
        let now_ms = wall_ms(self.run.identity());
        self.state.fill(None, now_ms, !let_finish).await?;
        if continuous && !let_finish {
            self.state.enqueue_due_revisits(now_ms).await?;
        }
        if self
            .state
            .ready_at(self.run.identity().clock().now())
            .is_some()
        {
            return Ok(Idle::Admit);
        }
        Ok(if self.state.any_pending().await? {
            Idle::Wait
        } else {
            Idle::Done
        })
    }
}
