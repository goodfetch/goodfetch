//! The Lease check inherited by an attempt's handler pages (ADR 0093).
//! Permit waits renew the Lease while admission waits only report progress.

use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::progress::InFlightWait;
use tokio::sync::oneshot;

use super::super::watch::Watch;
use crate::crawl_run::CrawlRun;
use crate::lease::WorkItemLease;
use crate::progress::SharedInFlight;
use crate::work_items::Leased;

/// The lease check of the handler pages of the attempt of `leased`,
/// holding `lease` and watched by `watch` ([`HandlerLease`]), in the
/// crawl's live Run `run`; `in_flight` names its waits.
pub(in crate::delivery) fn handler_lease(
    run: &Arc<CrawlRun>,
    leased: &Leased,
    lease: &WorkItemLease,
    watch: &Watch,
    in_flight: &SharedInFlight,
) -> Arc<dyn LeaseCheck> {
    Arc::new(HandlerLease {
        lease: lease.clone(),
        watch: watch.clone(),
        run: Arc::clone(run),
        request_id: leased.crawl_request.id.clone(),
        in_flight: Arc::clone(in_flight),
    })
}

/// The lease check of an attempt's handler pages: the attempt's lease,
/// renewed while a page waits for a navigation gate's permit, the wait
/// named in the Run's live status, so a handler waiting for a permit is not
/// timed out meanwhile (ADR 0093), and the end of the handler call its
/// pages' calls inherit (ADR 0080). A panic in the renewal ends the
/// attempt ([`Watch`]). It shares the crawl's one record of its live Run
/// rather than holding a clone of the Run's values, which the loop would
/// build and the page's task drop once a page (#2243).
#[derive(Clone)]
struct HandlerLease {
    lease: WorkItemLease,
    watch: Watch,
    run: Arc<CrawlRun>,
    request_id: String,
    in_flight: SharedInFlight,
}

impl std::fmt::Debug for HandlerLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HandlerLease")
            .field("lease", &self.lease)
            .field("watch", &self.watch)
            .field("run", self.run.identity().id())
            .field("request_id", &self.request_id)
            .field("in_flight", &self.in_flight)
            .finish()
    }
}

impl HandlerLease {
    fn spawn_permit_wait(&self, wait: Option<InFlightWait>) -> PermitWait {
        let (stop, stopped) = oneshot::channel::<()>();
        let waiting = self.clone();
        self.run.identity().spawn(self.watch.over(async move {
            let id = &waiting.request_id;
            let run = &waiting.run;
            let wait_id = waiting
                .in_flight
                .lock()
                .await
                .permit_wait_began(run, id, wait);
            waiting.lease.held_through_permit_wait(stopped).await;
            waiting
                .in_flight
                .lock()
                .await
                .permit_wait_ended(run, id, wait_id);
        }));
        PermitWait::holding(stop)
    }
}

impl LeaseCheck for HandlerLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        self.lease.check()
    }

    fn withheld(&self, ended: LeaseEnded, method: &str) -> CallError {
        self.lease.withheld(ended, method)
    }

    fn permit_wait(&self, _url: &str) -> PermitWait {
        self.spawn_permit_wait(None)
    }

    fn permit_wait_for(
        &self,
        _url: &str,
        reason: &'static str,
        setting_key: Option<&'static str>,
    ) -> PermitWait {
        let setting = setting_key.and_then(|key| {
            let settings = self.run.identity().settings()?;
            crate::progress::setting_for_key(settings.resolved(), key)
        });
        self.spawn_permit_wait(Some(InFlightWait {
            reason: reason.to_owned(),
            setting,
        }))
    }

    fn admission_wait(&self, kind: goodfetch_protocol::governor::WorkKind) -> PermitWait {
        let (stop, stopped) = oneshot::channel::<()>();
        let waiting = self.clone();
        self.run.identity().spawn(self.watch.over(async move {
            let id = &waiting.request_id;
            let run = &waiting.run;
            waiting
                .in_flight
                .lock()
                .await
                .admission_wait_began(run, id, kind);
            let _ = stopped.await;
            let expired = waiting.lease.check().is_err();
            waiting
                .in_flight
                .lock()
                .await
                .admission_wait_ended(run, id, kind, expired);
        }));
        PermitWait::holding(stop)
    }

    fn enclosing(&self) -> Option<Enclosing> {
        self.lease.enclosing()
    }

    fn effect_attempt(&self) -> Option<EffectAttempt> {
        self.lease.effect_attempt()
    }
}
