//! Continuous-crawl maintenance sweeps, due-revisit admission, and `WebSub`
//! event/wakeup coordination for a crawl's delivery (ADR 0139).

use std::time::{Duration, SystemTime};

use goodfetch_engine::admission::Admission;
use goodfetch_engine::settings::Resolved;
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS_FORGET_AFTER, CRAWL_CONTINUOUS_RETENTION,
};
use goodfetch_protocol::foxhound::progress::HELD_DOMAINS;
use goodfetch_protocol::foxhound::report::{CONTINUOUS_NO_SINK, REVISIT_DOMAIN_BEHIND};
use goodfetch_protocol::foxhound::sink::SINKS;
use goodfetch_protocol::run::RunWarning;
use tokio::time::Instant;

use super::fetching::Read;
use super::websub;
use super::{end, failed, fill, now_ms_of, wall_ms};
use crate::crawl_run::CrawlRun;
use crate::run_state::{RunState, StateError};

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

    pub(super) async fn maybe_run(&mut self, run: &CrawlRun, state: &mut RunState) {
        let now = run.identity().point_in_time();
        let now_ms = now
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        if now_ms.saturating_sub(self.last_sweep_ms) < self.sweep_interval_ms {
            return;
        }
        self.last_sweep_ms = now_ms;
        if self.has_sinks
            && let Some(cutoff) = now.checked_sub(self.retention)
        {
            prune_acknowledged_logged(run.state(), run.identity().id(), cutoff).await;
        }
        if let Some(forget_ms) = self.forget_after_ms {
            forget_stale_identities(run, state, forget_ms).await;
        }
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

/// Stamps unseen visited identities on `run`'s state, logging a structured
/// warning if the persistence write fails (ADR 0139).
pub(super) async fn stamp_unseen_visits(run: &CrawlRun, phase: &'static str) {
    stamp_unseen_logged(run.state(), run.identity().id(), now_ms_of(run), phase).await;
}

/// Stamps unseen visited identities and forgets any not seen within
/// `forget_after_ms`, evicting them from in-memory caches as well (ADR 0139).
pub(super) async fn forget_stale_identities(
    run: &CrawlRun,
    state: &mut RunState,
    forget_after_ms: u64,
) {
    let now_ms = now_ms_of(run);
    let cutoff_ms = now_ms.saturating_sub(forget_after_ms);
    let forgotten = match run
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
                run_id = %run.identity().id(),
                "failed to forget stale visited identities"
            );
            return;
        }
    };
    if !forgotten.is_empty() {
        let (identities, work_items): (Vec<String>, Vec<String>) = forgotten.into_iter().unzip();
        state.forget_unwritten_visits(&identities);
        state.forget_revisits(&work_items);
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

/// Enqueues due revisits (or drops queued revisits after `run.finish()`).
/// Returns `false` if reading due revisits failed and the Run ended.
pub(super) async fn advance_revisits(
    run: &CrawlRun,
    read: &Read,
    stopping: bool,
    admission: &mut Admission,
    state: &mut RunState,
) -> bool {
    if !read.continuous {
        return true;
    }
    if run.is_let_finish() {
        let keys = state.drop_unleased_revisits(|key, id| admission.withdraw(key, id));
        for key in keys {
            if let Err(error) = fill(run, state, admission, Some(&key)).await {
                end(run, admission, failed(run.identity(), &error)).await;
                return false;
            }
        }
    } else if !stopping && let Err(error) = enqueue_due_revisits(run, admission, state).await {
        tracing::error!(%error, run_id = %run.identity().id(), "the crawl's due revisits could not be read");
        end(run, admission, failed(run.identity(), &error)).await;
        return false;
    }
    true
}

/// Wake for the next domain turn or the next newly eligible visit.
pub(super) fn next_wake_at(
    run: &CrawlRun,
    read: &Read,
    admission: &Admission,
    state: &RunState,
    can_lease: bool,
) -> Option<tokio::time::Instant> {
    if !can_lease {
        return None;
    }
    let now_instant = run.identity().clock().now();
    let admission_wake = admission.ready_at(now_instant);
    let revisit_wake = (read.continuous && !run.is_let_finish())
        .then(|| {
            state
                .next_revisit_due_at()
                .map(|due_ms| due_instant(run, now_instant, due_ms))
        })
        .flatten();
    match (admission_wake, revisit_wake) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

pub(super) fn wake_with_websub(
    run: &CrawlRun,
    wake: Option<Instant>,
    websub: Option<&websub::WebSubManager>,
) -> Option<Instant> {
    let Some(renewal_ms) = websub.and_then(websub::WebSubManager::next_renewal_at_ms) else {
        return wake;
    };
    let renewal_wake = due_instant(run, run.identity().clock().now(), renewal_ms);
    Some(wake.map_or(renewal_wake, |w| w.min(renewal_wake)))
}

pub(super) async fn handle_websub_event(
    run: &CrawlRun,
    state: &mut RunState,
    websub: Option<&mut websub::WebSubManager>,
    event: goodfetch_engine::websub::WebSubEvent,
) {
    if let Some(ws) = websub
        && let Some(work_item) = ws.handle_event(run, event, now_ms_of(run)).await
    {
        bring_source_forward_on_push(run, state, &work_item).await;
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

/// Brings a syndication source's next read forward to `now` when a verified
/// `WebSub` push arrives (never replacing the read, ADR 0139, issue 1880).
async fn bring_source_forward_on_push(run: &CrawlRun, state: &mut RunState, work_item: &str) {
    let scheduled = if let Some(entry) = state.scheduled_revisit(work_item).cloned() {
        Some(entry)
    } else {
        let work_item_id = work_item.to_owned();
        run.state()
            .read(move |connection| goodfetch_frontier::revisit::get(connection, &work_item_id))
            .await
            .ok()
            .flatten()
    };
    let Some(mut scheduled) = scheduled else {
        return;
    };
    let row = &mut scheduled.row;
    let now_ms = now_ms_of(run);
    if row.next_visit_at.is_none_or(|due| now_ms < due) {
        row.next_visit_at = Some(now_ms);
        let row_for_db = row.clone();
        if run
            .state()
            .write(move |connection| goodfetch_frontier::revisit::upsert(connection, &row_for_db))
            .await
            .is_ok()
        {
            state.bring_revisit_forward(scheduled, 0);
        }
    }
}

/// Converts a wall-clock due timestamp `due_ms` (ms since Unix epoch) into a
/// monotonic [`Instant`] relative to `now_instant` and `run`'s wall clock.
pub(super) fn due_instant(run: &CrawlRun, now_instant: Instant, due_ms: u64) -> Instant {
    let now_ms = wall_ms(run.identity());
    now_instant + Duration::from_millis(due_ms.saturating_sub(now_ms))
}

/// Pulls any due Continuous crawl revisits at `run`'s current wall clock and
/// enqueues them into `admission`'s per-domain queues.
pub(super) async fn enqueue_due_revisits(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
) -> Result<(), StateError> {
    state
        .enqueue_due_revisits(wall_ms(run.identity()), |waiting| {
            admission.enqueue(waiting)
        })
        .await
}

/// Emits [`REVISIT_DOMAIN_BEHIND`] once per domain that has due revisits
/// waiting while Politeness holds its requests (ADR 0086, ADR 0139).
pub(super) async fn warn_domains_behind(
    run: &CrawlRun,
    admission: &mut Admission,
    state: &mut RunState,
    now: Instant,
) {
    let queued = admission.queued(now, HELD_DOMAINS);
    for group in queued {
        if group.held.is_none() {
            continue;
        }
        for (domain, _) in group.sample {
            if state.has_queued_revisit_for(&domain) && state.mark_revisit_domain_behind(&domain) {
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
                if let Err(error) = run.warnings().warn(warning).await {
                    tracing::warn!(%error, run_id = %run.identity().id(), domain, "the warning of a domain falling behind its revisit schedule was not kept");
                }
            }
        }
    }
}
