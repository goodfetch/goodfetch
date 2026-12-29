//! The Lease check inherited by an attempt's handler pages (ADR 0093).
//! Permit waits renew the Lease while admission waits only report progress.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::lease::{AttachReservation, LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::foxhound::progress::InFlightWait;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::lend::{
    ATTACH_ENDED, AttachEndReason, AttachEndedDetails, SESSION_RESERVED, SessionReservedDetails,
};
use tokio::sync::oneshot;

use super::super::watch::Watch;
use crate::crawl_run::CrawlRun;
use crate::lease::WorkItemLease;
use crate::progress::{PausedRequests, SharedInFlight};
use crate::run_state::Asking;
use crate::work_items::Leased;

/// The lease check of the handler pages of the attempt of `leased`,
/// holding `lease` and watched by `watch` ([`HandlerLease`]), in the
/// crawl's live Run `run`; `in_flight` names its waits, `paused` tracks
/// active Human pauses, and `asking` coordinates Session pool reservations
/// for raw CDP attaches (ADR 0003).
pub(in crate::delivery) fn handler_lease(
    run: &Arc<CrawlRun>,
    leased: &Leased,
    lease: &WorkItemLease,
    watch: &Watch,
    in_flight: &SharedInFlight,
    paused: &PausedRequests,
    asking: &Asking,
) -> Arc<dyn LeaseCheck> {
    Arc::new(HandlerLease {
        lease: lease.clone(),
        watch: watch.clone(),
        run: Arc::clone(run),
        request_id: leased.crawl_request.id.clone(),
        in_flight: Arc::clone(in_flight),
        paused: paused.clone(),
        asking: asking.clone(),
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
    paused: PausedRequests,
    asking: Asking,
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
            .field("paused", &self.paused)
            .finish_non_exhaustive()
    }
}

/// Synchronous RAII guard returned by [`HandlerLease::pause_wait`]: enters the
/// excluded wait and [`PausedRequests`] synchronously on creation, and on drop
/// clears [`PausedRequests`], ends the excluded wait (renewing the lease once
/// more), and signals the background renewal task to stop.
struct PauseWaitGuard {
    lease: WorkItemLease,
    paused: PausedRequests,
    request_id: String,
    token: u64,
    _stop: oneshot::Sender<()>,
}

impl PauseWaitGuard {
    fn enter(
        lease: WorkItemLease,
        paused: PausedRequests,
        request_id: String,
        stop: oneshot::Sender<()>,
    ) -> Self {
        let token = paused.enter(&request_id);
        lease.begin_excluded_wait();
        Self {
            lease,
            paused,
            request_id,
            token,
            _stop: stop,
        }
    }
}

impl Drop for PauseWaitGuard {
    fn drop(&mut self) {
        self.paused.leave(&self.request_id, self.token);
        self.lease.end_excluded_wait();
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

fn attach_ended_error(reason: AttachEndReason, work_item_id: &str) -> CallError {
    CallError::new(
        &ATTACH_ENDED,
        format!(
            "the raw CDP attach ended because work item `{work_item_id}`'s lease ended ({})",
            reason.as_str()
        ),
        &AttachEndedDetails {
            reason,
            work_item_id: Some(work_item_id.to_owned()),
        },
    )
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

    fn pause_wait(&self) -> PermitWait {
        let (stop, stopped) = oneshot::channel::<()>();
        let guard = PauseWaitGuard::enter(
            self.lease.clone(),
            self.paused.clone(),
            self.request_id.clone(),
            stop,
        );
        let lease = self.lease.clone();
        self.run.identity().spawn(self.watch.over(async move {
            lease.renew_until(stopped).await;
        }));
        PermitWait::holding(guard)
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

    fn attach_ended(&self, ended: LeaseEnded) -> Option<CallError> {
        Some(attach_ended_error(
            ended.as_attach_reason(),
            &self.request_id,
        ))
    }

    fn reserve_session_for_attach(
        &self,
        session_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<Option<AttachReservation>, CallError>> + Send + '_>>
    {
        let session_id = session_id.to_owned();
        Box::pin(async move {
            if let Err(ended) = self.lease.check() {
                return Err(attach_ended_error(
                    ended.as_attach_reason(),
                    &self.request_id,
                ));
            }
            let lease_arc: Arc<dyn LeaseCheck> = Arc::new(self.clone());
            let commit = tokio::select! {
                biased;
                ended = self.lease.wait_ended() => {
                    return Err(attach_ended_error(
                        ended.as_attach_reason(),
                        &self.request_id,
                    ));
                }
                reserved = self.asking.reserve_for_lend_commit(None, lease_arc) => reserved,
            };
            let Some(commit) = commit else {
                if let Err(ended) = self.lease.check() {
                    return Err(attach_ended_error(
                        ended.as_attach_reason(),
                        &self.request_id,
                    ));
                }
                return Err(CallError::new(
                    &SESSION_RESERVED,
                    format!(
                        "Session `{session_id}` is already reserved by another raw CDP attach (`page.lend()`)."
                    ),
                    &SessionReservedDetails {
                        session_id: SessionId(session_id),
                    },
                ));
            };
            if let Err(ended) = self.lease.check() {
                drop(commit);
                return Err(attach_ended_error(
                    ended.as_attach_reason(),
                    &self.request_id,
                ));
            }
            let signal = self
                .lease
                .subscribe_attach(self.run.identity().owner())
                .map_err(|ended| attach_ended_error(ended.as_attach_reason(), &self.request_id))?;
            Ok(Some(AttachReservation::with_commit(
                self.request_id.clone(),
                signal,
                Some(commit),
                (),
            )))
        })
    }

    fn bind_attach_lease(&self) -> Result<Option<AttachReservation>, CallError> {
        if let Err(ended) = self.lease.check() {
            return Err(attach_ended_error(
                ended.as_attach_reason(),
                &self.request_id,
            ));
        }
        let signal = self
            .lease
            .subscribe_attach(self.run.identity().owner())
            .map_err(|ended| attach_ended_error(ended.as_attach_reason(), &self.request_id))?;
        Ok(Some(AttachReservation::with_commit(
            self.request_id.clone(),
            signal,
            None,
            (),
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_protocol::foxhound::crawl::TIMEOUT_HANDLER;
    use goodfetch_protocol::foxhound::progress::{InFlightPhase, InFlightRequest};
    use goodfetch_protocol::jsonrpc::RequestId;
    use goodfetch_protocol::run::CrawlRequestRef;
    use goodfetch_protocol::settings::SettingsLayer;
    use tokio::sync::oneshot;

    use super::PauseWaitGuard;
    use crate::lease::Leases;
    use crate::progress::PausedRequests;

    #[test]
    fn pause_wait_guard_enters_and_leaves_paused_requests_and_excluded_wait_synchronously() {
        goodfetch_test_support::runtime().block_on(async {
            #[expect(
                clippy::disallowed_methods,
                reason = "unit test uses deterministic Clock::paused (ADR 0059)"
            )]
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let leases = Leases::new(clock, "pause-wait-guard", 1).handled_under(Deadline::given(
                &TIMEOUT_HANDLER,
                1_000,
                SettingsLayer::Run,
            ));
            let lease = leases.grant(
                CrawlRequestRef {
                    id: "req-1".to_owned(),
                    url: "https://example.test/1".to_owned(),
                    label: "page".to_owned(),
                },
                1,
                Duration::from_secs(11),
            );
            lease.handler_sent(RequestId::Number(1));
            let handler = lease.enclosing().expect("handler sent");
            let paused = PausedRequests::default();
            let req = InFlightRequest {
                request_id: "req-1".to_owned(),
                url: "https://example.test/1".to_owned(),
                attempt: 1,
                phase: InFlightPhase::Fetching,
                tier: None,
                started_at: SystemTime::UNIX_EPOCH,
                waiting: None,
            };

            assert_eq!(paused.split_in_flight(&[&req]), (1, 0, 0));

            let (stop, mut stopped) = oneshot::channel::<()>();
            let guard =
                PauseWaitGuard::enter(lease.clone(), paused.clone(), "req-1".to_owned(), stop);
            assert_eq!(paused.split_in_flight(&[&req]), (0, 0, 1));
            assert!(stopped.try_recv().is_err());

            // While the guard is held, the renewal loop keeps the lease alive
            // and the enclosing handler timeout does not fire past `timeout.handler`.
            let start = clock.now();
            let drive_guard = async move {
                clock.sleep(Duration::from_secs(15)).await;
                drop(guard);
            };
            let never_answered = async {
                let ended = handler
                    .bound(&clock, std::future::pending::<Result<(), _>>(), || None)
                    .await;
                (
                    ended.map_err(|error| error.code()),
                    clock.now().duration_since(start),
                )
            };
            let ((), (), never) =
                tokio::join!(lease.renew_until(&mut stopped), drive_guard, never_answered);

            assert_eq!(paused.split_in_flight(&[&req]), (1, 0, 0));
            assert_eq!(never, (Err("deadline_exceeded"), Duration::from_secs(16)));
        });
    }
}
