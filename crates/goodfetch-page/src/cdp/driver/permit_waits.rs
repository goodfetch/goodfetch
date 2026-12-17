//! A page's waits for its navigation gate's permits, which count against
//! no timeout (ADRs 0080 and 0093): while any is under way, the deadline of
//! each navigation or `page.request` of the page moves on by as long.

use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::runs::Progress;
use tokio::sync::watch;

/// The waits of one page, on its Run's clock: permit waits and (when attached)
/// active Human pauses on its Run, neither of which counts against the page's
/// navigation or request deadlines (ADRs 0080, 0092 and 0093).
pub(super) struct PermitWaits {
    clock: Clock,
    state: watch::Sender<Waits>,
    progress: Option<Progress>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Waits {
    /// How many are under way.
    pending: u32,
    /// Cumulative permit-wait duration completed so far on the page's clock.
    excluded: Duration,
    /// Start instant of the current non-zero permit-wait interval, if active.
    since: Option<tokio::time::Instant>,
}

/// One wait under way, which ends when dropped.
pub(super) struct Waiting(Arc<PermitWaits>);

impl Drop for Waiting {
    fn drop(&mut self) {
        let now = self.0.clock.now();
        self.0.state.send_modify(|waits| {
            waits.pending = waits.pending.saturating_sub(1);
            if waits.pending == 0
                && let Some(since) = waits.since.take()
            {
                waits.excluded = waits
                    .excluded
                    .saturating_add(now.saturating_duration_since(since));
            }
        });
    }
}

/// A deadline that passed.
#[derive(Debug)]
pub(super) struct Elapsed;

impl PermitWaits {
    /// The waits of a page whose Run reads time from `clock`.
    pub(super) fn new(clock: Clock) -> Arc<Self> {
        Self::with_progress(clock, None)
    }

    /// The Run's clock.
    pub(super) fn clock(&self) -> Clock {
        self.clock
    }

    /// The waits of a page whose Run reads time from `clock` and whose Human
    /// pauses suspend enclosing deadlines through `progress`.
    pub(super) fn with_progress(clock: Clock, progress: Option<Progress>) -> Arc<Self> {
        Arc::new(Self {
            clock,
            state: watch::Sender::new(Waits::default()),
            progress,
        })
    }

    /// Starts a wait, under way until the answer drops.
    pub(super) fn begin(self: &Arc<Self>) -> Waiting {
        let now = self.clock.now();
        self.state.send_modify(|waits| {
            if waits.pending == 0 {
                waits.since = Some(now);
            }
            waits.pending += 1;
        });
        Waiting(Arc::clone(self))
    }

    /// Total elapsed permit-wait duration excluded from this page's deadlines
    /// so far on the page's clock (#4914).
    pub(super) fn excluded_elapsed(&self) -> Duration {
        let waits = *self.state.borrow();
        match waits.since {
            Some(since) => waits
                .excluded
                .saturating_add(self.clock.now().saturating_duration_since(since)),
            None => waits.excluded,
        }
    }

    /// Runs `future` within `limit`, counting neither permit waits nor active
    /// Human pauses on the page's Run (ADRs 0080, 0092 and 0093).
    ///
    /// # Errors
    ///
    /// [`Elapsed`] once `limit` passed outside permit waits and Human pauses.
    pub(super) async fn within<F: Future>(
        &self,
        limit: Duration,
        future: F,
    ) -> Result<F::Output, Elapsed> {
        let mut remaining = limit;
        let mut future = std::pin::pin!(future);
        let mut changes = self.state.subscribe();
        let mut pause_watcher = self.progress.as_ref().map(Progress::pause_watcher);
        loop {
            changes.borrow_and_update();
            let waiting_permit = self.state.borrow().pending > 0;
            let waiting_pause = pause_watcher
                .as_mut()
                .is_some_and(goodfetch_engine::runs::PauseWatcher::is_paused);
            let waiting = waiting_permit || waiting_pause;
            if !waiting && remaining.is_zero() {
                return Err(Elapsed);
            }
            if waiting {
                tokio::select! {
                    biased;
                    output = &mut future => return Ok(output),
                    _ = changes.changed() => {}
                    () = async {
                        match &mut pause_watcher {
                            Some(watcher) => {
                                let _ = watcher.changed().await;
                            }
                            None => std::future::pending::<()>().await,
                        }
                    } => {}
                }
                continue;
            }
            let started = self.clock.now();
            tokio::select! {
                biased;
                output = &mut future => return Ok(output),
                () = self.clock.sleep(remaining) => return Err(Elapsed),
                _ = changes.changed() => {
                    remaining = remaining.saturating_sub(
                        self.clock.now().saturating_duration_since(started),
                    );
                }
                () = async {
                    match &mut pause_watcher {
                        Some(watcher) => {
                            let _ = watcher.changed().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    remaining = remaining.saturating_sub(
                        self.clock.now().saturating_duration_since(started),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
