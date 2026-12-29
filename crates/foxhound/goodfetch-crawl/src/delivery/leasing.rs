//! Work-item admission, governor HTTP permits, Session drawing, and leasing
//! to serving handler Connections (ADRs 0040, 0041, 0105, 0122 and 0142).

use std::time::SystemTime;

use goodfetch_engine::governor::Permit;
use goodfetch_engine::runs::outcome::record_outcome;
use goodfetch_protocol::foxhound::crawl::RESPONSE_UNAVAILABLE;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::progress::{InFlightPhase, InFlightRequest};
use goodfetch_protocol::governor::WorkKind;

use super::revisit::plan_revisit_for_lease;
use super::{Driver, failed};
use crate::crawl_run::CrawlRun;
use crate::run_state::{AdmitBatch, Drawn, StateError};
use crate::work_items::Leased;

impl Driver {
    /// Runs the start-of-turn Safe-point Clean-up rules refresh (under
    /// `clean_up.follow_latest`), enqueues due revisits, and leases pending
    /// work items to connected servers. Returns `false` if the Run failed and
    /// ended.
    pub(super) async fn prepare_and_lease(&mut self) -> bool {
        let stopping = self.halt.is_some();
        let at_safe_point =
            !stopping && self.pages.idle() && self.settling.is_empty() && self.state.undrawn() == 0;
        if self.read.follow_latest
            && at_safe_point
            && let Some(switched) = self.run.refresh_clean_up_rules().await
        {
            self.run_leases
                .set_clean_up_rules(Some(switched.to_version));
        }
        if !self.advance_revisits().await {
            return false;
        }
        if !stopping && let Err(error) = self.lease_to_servers().await {
            tracing::error!(%error, run_id = %self.run.identity().id(), "the crawl's work items could not be leased");
            self.end(failed(self.run.identity(), &error)).await;
            return false;
        }
        true
    }

    async fn record_in_flight_start(&mut self, leased: &Leased, fetches: Option<FetchTier>) {
        self.fetching.in_flight.lock().await.began(
            &self.run,
            in_flight_request(leased, fetches, self.run.identity().point_in_time()),
        );
        if let Some(router) = self.state.partition_router() {
            router.on_start_fetch(&leased.waiting.key);
        }
    }

    /// Admits work items up to each serving Connection's room and the HTTP
    /// admissions the engine's Resource governor gives the Run now, leases
    /// them and draws the Session of the pool that serves each in one write of
    /// run state, committed before any handler request is sent, and starts an
    /// attempt for each on that Connection, which holds its admission until it
    /// ends (ADR 0040). A Run the governor gave none waits for its turn. While
    /// a work item leased waits for its Session of the browser client to be
    /// drawn, the Run draws those again first, in their turn, and admits no
    /// other work item, so no more wait than its Connections have room for
    /// (#2178).
    async fn lease_to_servers(&mut self) -> Result<(), StateError> {
        let policy = self.read.policy;
        let mut in_flight_total = self.active_in_flight();
        for place in 0..self.servers.len() {
            if !self.servers[place].serves()
                || self.servers[place].in_flight >= policy.handler_concurrency
            {
                continue;
            }
            // A Run with no work item ready asks the governor for nothing, and
            // passes any turn it waits for to the Runs that wait.
            let now = self.run.identity().clock().now();
            let undrawn = self.state.undrawn();
            if undrawn == 0 && self.state.ready_at(now).is_none_or(|ready| ready > now) {
                self.run.governor().share().pass(WorkKind::Http);
                return Ok(());
            }
            let bodies_per_lease = self.state.needed_analysis_bodies(self.fetching.races);
            let room = self.state.max_analysis_leases(
                in_flight_total,
                policy.handler_concurrency - self.servers[place].in_flight,
                bodies_per_lease,
            );
            if room == 0 {
                self.run.governor().share().pass(WorkKind::Http);
                return Ok(());
            }
            let mut permits = http_admissions(&self.run, room, undrawn);
            if permits.is_empty() {
                return Ok(());
            }
            // Reserve analysis budget BEFORE claiming from Politeness/Frontier
            // so a concurrent hedge winning the last slot never parks a freshly
            // leased item in `undrawn` or misreports a budget wait as `session`.
            let reserved_bytes = self
                .state
                .reserve_analysis_leases(permits.len(), bodies_per_lease);
            if reserved_bytes.is_empty() {
                drop(permits);
                self.run.governor().share().pass(WorkKind::Http);
                return Ok(());
            }
            let served = self.serve_batch(reserved_bytes).await?;
            in_flight_total += served.len();
            let notices = self.state.drain_pool_notices();
            for rotated in notices.rotated {
                self.warn_rotated(rotated).await;
            }
            self.fetching
                .close_sessions(notices.closable, &self.servers[place].context)
                .await;
            for drawn in served {
                let prev_row = self.state.revisit_row(&drawn.leased.crawl_request.id);
                let revisit =
                    plan_revisit_for_lease(&self.run, &self.fetching, prev_row, &drawn.leased)
                        .await;
                let lease = self.run_leases.grant_with_url(
                    crate::lease::request_ref(&drawn.leased.crawl_request),
                    drawn.leased.url.clone(),
                    drawn.leased.lease_epoch,
                    policy.lease_length(),
                );
                let permit = permits
                    .pop()
                    .expect("invariant: one admission per work item admitted");
                let prepared = self.fetching.prepare(
                    &self.state,
                    self.read.pool,
                    drawn,
                    lease,
                    permit,
                    revisit,
                );
                self.servers[place].in_flight += 1;
                self.record_in_flight_start(prepared.leased(), prepared.fetches())
                    .await;
                let context = self.servers[place].context.clone();
                self.pages
                    .start(prepared.into_start(place, context, self.run.identity()));
            }
            // Fewer were ready than the governor admitted: each admission left
            // goes back, and the Run's turn to the Runs that wait.
            if !permits.is_empty() {
                drop(permits);
                self.run.governor().share().pass(WorkKind::Http);
                return Ok(());
            }
        }
        Ok(())
    }

    /// At most `reserved_bytes.len()` work items to start now, each with its
    /// Sessions drawn, delegating redraw vs. batch admission, charging, refusal
    /// settlement, stale-turn return, and domain refill to
    /// [`RunState::serve_batch`].
    async fn serve_batch(
        &mut self,
        reserved_bytes: Vec<goodfetch_fetch_tier::AttemptBytes>,
    ) -> Result<Vec<Drawn>, StateError> {
        let drawing = self.fetching.drawing(self.read.pool);
        let clock = self.run.identity().clock();
        let labels = std::sync::Arc::clone(&self.fetching.labels);
        let fallback = self.read.run_revisit_on_error;
        let finish = self.run.is_let_finish();
        let batch = self
            .state
            .serve_batch(AdmitBatch {
                now: clock.now(),
                wall: clock.wall(),
                ended_at: self.run.identity().point_in_time(),
                charging: self.run.charging(),
                reserved_bytes,
                drawing: &drawing,
                refill_revisits: !finish,
                on_error: move |label: &str| {
                    (!finish).then(|| labels.revisit_on_error(label, fallback))
                },
            })
            .await?;
        for domain in batch.behind_domains {
            self.warn_domain_behind(&domain).await;
        }
        if batch.ended_unsent > 0 {
            for _ in 0..batch.ended_unsent {
                record_outcome(self.run.identity(), RESPONSE_UNAVAILABLE.name);
            }
            self.show_counted([]).await;
        }
        Ok(batch.drawn)
    }
}

fn in_flight_request(
    leased: &Leased,
    fetches: Option<FetchTier>,
    started_at: SystemTime,
) -> InFlightRequest {
    InFlightRequest {
        request_id: leased.crawl_request.id.clone(),
        url: leased.crawl_request.url.clone(),
        phase: if fetches.is_some() {
            InFlightPhase::Fetching
        } else {
            InFlightPhase::Handling
        },
        tier: fetches.map(|tier| tier.as_str().to_owned()),
        attempt: leased.attempt,
        started_at,
        waiting: None,
    }
}

/// The HTTP admissions the Run's share gives now, at most `room`, and no
/// more than the `undrawn` work items that wait to be drawn while any does
/// (#2178).
fn http_admissions(run: &CrawlRun, room: usize, undrawn: usize) -> Vec<Permit> {
    let room = if undrawn == 0 {
        room
    } else {
        room.min(undrawn)
    };
    std::iter::from_fn(|| run.governor().share().try_admit(WorkKind::Http))
        .take(room)
        .collect()
}
