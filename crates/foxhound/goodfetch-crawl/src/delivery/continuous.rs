//! Continuous-crawl maintenance sweeps, due-revisit admission, and `WebSub`
//! event/wakeup coordination for a crawl's delivery driver (ADR 0139).

use std::time::{Duration, SystemTime};

use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS_FORGET_AFTER, CRAWL_CONTINUOUS_RETENTION,
};
use goodfetch_protocol::foxhound::report::{CONTINUOUS_NO_SINK, REVISIT_DOMAIN_BEHIND};
use goodfetch_protocol::foxhound::sink::SINKS;
use goodfetch_protocol::run::RunWarning;
use tokio::time::Instant;

use super::websub;
use super::{Driver, failed, now_ms_of, wall_ms};
use crate::crawl_run::CrawlRun;

/// Periodic retention and identity-forgetting state for a Continuous crawl
/// (ADR 0139).
pub(super) struct ContinuousMaintenance {
    has_sinks: bool,
    retention: Duration,
    forget_after_ms: Option<u64>,
    shortest_ms: u64,
    sweep_interval_ms: u64,
    last_sweep_ms: u64,
}

impl ContinuousMaintenance {
    fn of(run: &CrawlRun, resolved: &Resolved) -> Option<Self> {
        let has_sinks = !resolved
            .value(&SINKS)
            .as_object()
            .is_none_or(serde_json::Map::is_empty);
        let retention: Duration = resolved.get(&CRAWL_CONTINUOUS_RETENTION);
        let forget_after_ms = resolved
            .get::<Option<Duration>>(&CRAWL_CONTINUOUS_FORGET_AFTER)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if !has_sinks && forget_after_ms.is_none() {
            return None;
        }
        let retention_ms = u64::try_from(retention.as_millis()).unwrap_or(u64::MAX);
        let shortest = match (has_sinks, forget_after_ms) {
            (true, Some(f)) => retention_ms.min(f),
            (true, None) => retention_ms,
            (false, Some(f)) => f,
            (false, None) => unreachable!(),
        };
        let sweep_interval_ms = shortest.clamp(100, 60_000);
        Some(Self {
            has_sinks,
            retention,
            forget_after_ms,
            shortest_ms: shortest,
            sweep_interval_ms,
            last_sweep_ms: now_ms_of(run),
        })
    }

    pub(super) const fn next_idle_sweep_at_ms(&self) -> u64 {
        self.last_sweep_ms
            .saturating_add(if self.shortest_ms < 100 {
                100
            } else {
                self.shortest_ms
            })
    }

    async fn prepare(&self, run: &CrawlRun) {
        if self.forget_after_ms.is_some() {
            ensure_forget_indexes_logged(run.state(), run.identity().id()).await;
        }
    }

    /// Runs the retention prune step if the sweep interval has elapsed,
    /// returning `Some(forget_after_ms)` when identity forgetting should also
    /// run for this sweep.
    async fn maybe_prune(&mut self, run: &CrawlRun) -> Option<u64> {
        let now = run.identity().point_in_time();
        let now_ms = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if now_ms.saturating_sub(self.last_sweep_ms) < self.sweep_interval_ms {
            return None;
        }
        self.last_sweep_ms = now_ms;
        if self.has_sinks
            && let Some(cutoff) = now.checked_sub(self.retention)
        {
            prune_acknowledged_logged(run.state(), run.identity().id(), cutoff).await;
        }
        self.forget_after_ms
    }
}

pub(super) async fn ensure_forget_indexes_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
) {
    if let Err(error) = run_state
        .write(|connection| {
            goodfetch_frontier::VisitedStore::new(connection).ensure_forget_indexes()
        })
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            "failed to create visited-identity forget indexes"
        );
    }
}

pub(super) async fn prune_acknowledged_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
    cutoff: SystemTime,
) {
    if let Err(error) = run_state
        .write(move |connection| goodfetch_dataset::prune_acknowledged(connection, cutoff))
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            "failed to prune acknowledged dataset records"
        );
    }
}

pub(super) async fn stamp_unseen_logged(
    run_state: &goodfetch_engine::run_state::RunState,
    run_id: &goodfetch_protocol::run::RunId,
    now_ms: u64,
    phase: &'static str,
) {
    if let Err(error) = run_state
        .write(move |connection| {
            goodfetch_frontier::VisitedStore::new(connection).stamp_unseen(now_ms)
        })
        .await
    {
        tracing::warn!(
            %error,
            run_id = %run_id,
            phase,
            "failed to stamp unseen visited identities"
        );
    }
}

/// Starts Continuous-crawl housekeeping: emits `continuous_no_sink` when no
/// Sink is configured, builds the periodic maintenance state if needed, and
/// initializes the `WebSub` manager (emitting `websub_listener_unavailable` in
/// `auto` mode when no public listener address is configured).
pub(super) async fn start_continuous(
    run: &CrawlRun,
    continuous: bool,
    resolved: &Resolved,
    websub_registry: std::sync::Arc<goodfetch_engine::websub::WebSubRegistry>,
) -> (
    Option<ContinuousMaintenance>,
    Option<Box<websub::WebSubManager>>,
) {
    if !continuous {
        return (None, None);
    }
    warn_continuous_no_sink(run, resolved).await;
    let websub = websub::WebSubManager::of(continuous, resolved, websub_registry);
    if let Some(ws) = &websub {
        ws.warn_if_auto_without_listener(run).await;
    }
    let maintenance = ContinuousMaintenance::of(run, resolved);
    if let Some(maint) = &maintenance {
        maint.prepare(run).await;
    }
    (maintenance, websub)
}

/// Emits `continuous_no_sink` once when a Continuous crawl has no Sink configured
/// (ADR 0139).
async fn warn_continuous_no_sink(run: &CrawlRun, resolved: &Resolved) {
    if !resolved
        .value(&SINKS)
        .as_object()
        .is_none_or(serde_json::Map::is_empty)
    {
        return;
    }
    if let Err(error) = run
        .warnings()
        .warn_once_deferred(RunWarning {
            code: CONTINUOUS_NO_SINK.to_owned(),
            message: "This Continuous crawl has no Sink configured, so committed Records are kept in the run file and it will keep growing until a Sink acknowledges them or the Run ends.".to_owned(),
            sessions: Vec::new(),
            folder: None,
            path: None,
            details: None,
        })
        .await
    {
        tracing::warn!(%error, run_id = %run.identity().id(), "the crawl's continuous_no_sink warning could not be recorded");
    }
}

pub(super) async fn next_websub_event(
    websub: Option<&mut websub::WebSubManager>,
) -> Option<goodfetch_engine::websub::WebSubEvent> {
    match websub {
        Some(ws) => ws.next_event().await,
        None => std::future::pending().await,
    }
}

impl Driver {
    /// Runs periodic Continuous-crawl maintenance sweeps and renews expiring
    /// `WebSub` subscriptions.
    pub(super) async fn run_continuous_housekeeping(&mut self) {
        let forget_ms = if let Some(maint) = &mut self.maintenance {
            maint.maybe_prune(&self.run).await
        } else {
            None
        };
        if let Some(forget_ms) = forget_ms {
            self.forget_stale_identities(forget_ms).await;
        }
        if let Some(ws) = &mut self.websub {
            let http = self.fetching.http.clone().map(std::sync::Arc::new);
            ws.renew_expiring(&self.run, http.as_ref(), now_ms_of(&self.run))
                .await;
        }
    }

    /// Stamps unseen visited identities on the Run's state, logging a
    /// structured warning if the persistence write fails (ADR 0139).
    pub(super) async fn stamp_unseen_visits(&mut self, phase: &'static str) {
        stamp_unseen_logged(
            self.run.state(),
            self.run.identity().id(),
            now_ms_of(&self.run),
            phase,
        )
        .await;
    }

    /// Stamps unseen visited identities and forgets any not seen within
    /// `forget_after_ms`, evicting them from in-memory caches as well
    /// (ADR 0139).
    pub(super) async fn forget_stale_identities(&mut self, forget_after_ms: u64) {
        let now_ms = now_ms_of(&self.run);
        let cutoff_ms = now_ms.saturating_sub(forget_after_ms);
        let forgotten = match self
            .run
            .state()
            .write(move |connection| {
                let store = goodfetch_frontier::VisitedStore::new(connection);
                store.stamp_unseen(now_ms)?;
                store.forget_stale(cutoff_ms)
            })
            .await
        {
            Ok(forgotten) => forgotten,
            Err(error) => {
                tracing::warn!(
                    %error,
                    run_id = %self.run.identity().id(),
                    "failed to forget stale visited identities"
                );
                return;
            }
        };
        if !forgotten.is_empty() {
            let (identities, work_items): (Vec<String>, Vec<String>) =
                forgotten.into_iter().unzip();
            self.state.forget_unwritten_visits(&identities);
            self.state.forget_revisits(&work_items);
        }
    }

    /// Enqueues due revisits (or drops queued revisits after `run.finish()`).
    /// Returns `false` if reading due revisits failed and the Run ended.
    pub(super) async fn advance_revisits(&mut self) -> bool {
        if !self.read.continuous {
            return true;
        }
        if self.run.is_let_finish() {
            if let Err(error) = self.state.drop_unleased_revisits().await {
                self.end(failed(self.run.identity(), &error)).await;
                return false;
            }
        } else if self.halt.is_none()
            && let Err(error) = self
                .state
                .enqueue_due_revisits(wall_ms(self.run.identity()))
                .await
        {
            tracing::error!(%error, run_id = %self.run.identity().id(), "the crawl's due revisits could not be read");
            self.end(failed(self.run.identity(), &error)).await;
            return false;
        }
        true
    }

    /// Wake for the next domain turn or the next newly eligible visit.
    pub(super) fn next_wake_at(&self, can_lease: bool) -> Option<Instant> {
        if !can_lease {
            return None;
        }
        let now_instant = self.run.identity().clock().now();
        let admission_wake = self.state.ready_at(now_instant);
        let revisit_wake = (self.read.continuous && !self.run.is_let_finish())
            .then(|| {
                self.state
                    .next_revisit_due_at()
                    .map(|due_ms| self.due_instant(now_instant, due_ms))
            })
            .flatten();
        match (admission_wake, revisit_wake) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    pub(super) fn wake_with_websub(&self, wake: Option<Instant>) -> Option<Instant> {
        let Some(renewal_ms) = self
            .websub
            .as_deref()
            .and_then(websub::WebSubManager::next_renewal_at_ms)
        else {
            return wake;
        };
        let renewal_wake = self.due_instant(self.run.identity().clock().now(), renewal_ms);
        Some(wake.map_or(renewal_wake, |w| w.min(renewal_wake)))
    }

    pub(super) async fn handle_websub_event(
        &mut self,
        event: goodfetch_engine::websub::WebSubEvent,
    ) {
        let work_item = if let Some(ws) = self.websub.as_deref_mut() {
            ws.handle_event(&self.run, event, now_ms_of(&self.run))
                .await
        } else {
            None
        };
        if let Some(work_item) = work_item {
            self.bring_source_forward_on_push(&work_item).await;
        }
    }

    /// Brings a syndication source's next read forward to `now` when a verified
    /// `WebSub` push arrives (never replacing the read, ADR 0139, issue 1880).
    async fn bring_source_forward_on_push(&mut self, work_item: &str) {
        let scheduled = if let Some(entry) = self.state.scheduled_revisit(work_item).cloned() {
            Some(entry)
        } else {
            let work_item_id = work_item.to_owned();
            self.run
                .state()
                .read(move |connection| goodfetch_frontier::revisit::get(connection, &work_item_id))
                .await
                .ok()
                .flatten()
        };
        let Some(mut scheduled) = scheduled else {
            return;
        };
        let row = &mut scheduled.row;
        let now_ms = now_ms_of(&self.run);
        if row.next_visit_at.is_none_or(|due| now_ms < due) {
            row.next_visit_at = Some(now_ms);
            let row_for_db = row.clone();
            if self
                .run
                .state()
                .write(move |connection| {
                    goodfetch_frontier::revisit::upsert(connection, &row_for_db)
                })
                .await
                .is_ok()
            {
                self.state.bring_revisit_forward(scheduled, 0);
            }
        }
    }

    /// Converts a wall-clock due timestamp `due_ms` (ms since Unix epoch) into
    /// a monotonic [`Instant`] relative to `now_instant` and the Run's wall
    /// clock.
    pub(super) fn due_instant(&self, now_instant: Instant, due_ms: u64) -> Instant {
        let now_ms = wall_ms(self.run.identity());
        now_instant + Duration::from_millis(due_ms.saturating_sub(now_ms))
    }

    /// Emits [`REVISIT_DOMAIN_BEHIND`] for a domain that has due revisits
    /// waiting while Politeness holds its requests (ADR 0086, ADR 0139).
    pub(super) async fn warn_domain_behind(&mut self, domain: &str) {
        let warning = RunWarning {
            code: REVISIT_DOMAIN_BEHIND.to_owned(),
            message: format!(
                "Domain `{domain}` fell behind its revisit schedule because Politeness limits hold its requests (ADR 0086, ADR 0139)."
            ),
            sessions: Vec::new(),
            folder: None,
            path: None,
            details: None,
        };
        if let Err(error) = self.run.warnings().warn(warning).await {
            tracing::warn!(%error, run_id = %self.run.identity().id(), domain, "the warning of a domain falling behind its revisit schedule was not kept");
        }
    }
}
