//! Page navigation, URL admission, usage charging, scriptlet preparation,
//! and post-arrival detection / verdict handling on [`Pages`] (ADR 0047,
//! ADR 0048, ADR 0085).

use std::time::Duration;

use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::{self, Navigator};
use goodfetch_engine::ledger::{ChargeError, Refusal as LedgerRefusal};
use goodfetch_engine::run::{limit_not_understood, limit_reached};
use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_protocol::connection::Form;
use goodfetch_protocol::page::{Navigated, PageId, PageResponse, WaitUntil};
use goodfetch_protocol::usage::REQUESTS;

use super::consent_pause::{ConsentPauseTarget, record_consent_pause_outcome};
use super::{
    Charge, ConsentDeadline, ConsentDetection, ConsentObserved, Navigating, Pages, arrival,
    check_lease, hooks, record_arrived_observation, run_before_navigation_hooks, settlement,
};
use crate::block_detection::BlockPlan;
use crate::blocks::Block;
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::interception::ConsentHandling;
use crate::page_events::PageEvents;
use crate::page_navigation::{self, Destination};
use crate::page_owner::VerdictWait;
use crate::page_reads;
use crate::page_value::BeforeNavigate;
use crate::recovery;
use crate::sessions::{self, OpenPage, PageEvent};
use crate::trace;

/// Reserves one `requests` Usage before a navigation: a Limit with too little
/// left refuses it `limit_reached` and stops the Run at its next safe point,
/// while a navigation answered from the Response cache settles at 0 so cache
/// hits count apart from fetches (ADR 0046, issue 803).
async fn reserve_request(
    run: &BrowserRun,
    context: &CallContext,
) -> Result<goodfetch_engine::ledger::Reservation, CallError> {
    run.charging
        .reserve(REQUESTS, None, 1)
        .await
        .map_err(|error| match error {
            ChargeError::Refused(LedgerRefusal::Reached(reached)) => limit_reached(&reached),
            ChargeError::Refused(LedgerRefusal::NotUnderstood(limit)) => {
                limit_not_understood(*limit)
            }
            ChargeError::Refused(
                refusal @ (LedgerRefusal::LeadUnreachable(_) | LedgerRefusal::Ledger(_)),
            ) => sessions::unavailable(run, &refusal, context),
            ChargeError::State(error) => sessions::unavailable_state(run, &error, context),
        })
}

async fn admit_navigation(
    page: &OpenPage,
    url: &str,
    navigator: Navigator,
    charge: Charge,
    context: &CallContext,
) -> Result<Option<goodfetch_engine::ledger::Reservation>, CallError> {
    match egress::navigation(url, navigator).map_err(|refused| refused.error())? {
        egress::Destination::JavaScript => {
            let document = page_reads::document_url(&CdpPage::of(&page.driver)).await?;
            page.owner.judge_javascript_navigation(url, &document)?;
            Ok(None)
        }
        egress::Destination::Network if charge == Charge::OneRequest => {
            reserve_request(&page.run, context).await.map(Some)
        }
        egress::Destination::Network | egress::Destination::Blank | egress::Destination::Local => {
            Ok(None)
        }
    }
}

struct AdmittedDestination {
    reservation: Option<goodfetch_engine::ledger::Reservation>,
    going: Option<crate::cdp::Going>,
}

async fn admit_destination(
    page: &OpenPage,
    destination: Destination<'_>,
    navigator: Navigator,
    charge: Charge,
    context: &CallContext,
    span: &tracing::Span,
) -> Result<Option<AdmittedDestination>, CallError> {
    let offset = match destination {
        Destination::Url(url) => {
            let reservation = admit_navigation(page, url, navigator, charge, context).await?;
            return Ok(Some(AdmittedDestination {
                reservation,
                going: None,
            }));
        }
        Destination::Reload => 0,
        Destination::Back => -1,
        Destination::Forward => 1,
    };
    let Some(going) = CdpPage::of(&page.driver).history_entry(offset).await? else {
        return Ok(None);
    };
    span.record("url.origin", goodfetch_engine::log::origin(going.url()));
    let reservation = admit_navigation(page, going.url(), navigator, charge, context).await?;
    Ok(Some(AdmittedDestination {
        reservation,
        going: Some(going),
    }))
}

async fn run_navigation(
    page: &OpenPage,
    spent: Duration,
    destination: Destination<'_>,
    resolved_going: Option<crate::cdp::Going>,
    wait_until: WaitUntil,
    deadline: Option<Deadline>,
) -> Result<page_navigation::NavigationArrived, CallError> {
    let driver = page.driver.having_spent(spent).into_owned();
    match resolved_going {
        Some(going) => {
            page.life
                .call(
                    PageEvent::Goto,
                    page_navigation::navigate_going(
                        &page.owner,
                        driver,
                        going,
                        wait_until,
                        deadline,
                    ),
                )
                .await
        }
        None => {
            page.life
                .call(
                    PageEvent::Goto,
                    page_navigation::navigate(
                        &page.owner,
                        driver,
                        destination,
                        wait_until,
                        deadline,
                    ),
                )
                .await
        }
    }
}

async fn settle_request(
    page: &OpenPage,
    reservation: Option<goodfetch_engine::ledger::Reservation>,
    cache_hit: bool,
) {
    if let Some(reservation) = reservation {
        let _ = page
            .run
            .charging
            .settle(reservation, u64::from(!cache_hit))
            .await;
    }
}

impl Pages {
    /// Navigates the page `page_id` to `destination` for the call
    /// `context`, answering once its document reached the state
    /// `wait_until` names; a download it turns into is published on the
    /// call's events. A URL is judged by its scheme first (ADRs 0017, 0056
    /// and 0089): a `file:` URL, or any other scheme but HTTP's and
    /// `about:blank`, is loaded only for the program's own code or the CLI
    /// on an engine without accounts, refused with `egress_refused`
    /// otherwise, and a `javascript:` URL runs only in a main frame whose
    /// document's origin the domain policy allows. The navigation waits
    /// under the call's own `timeout` when it gives one, else under the
    /// Run's `timeout.navigation` (ADR 0080). Under `charge`, a URL the
    /// network serves is charged as one `requests` Usage to the page's Run
    /// before the navigation is sent (issue 3416). A program's navigation
    /// marks the page's send window before it goes out (ADR 0106).
    #[tracing::instrument(name = "page", level = "debug", skip_all, fields(page_id = %page_id.0, operation = destination.operation(), run_id = tracing::field::Empty, url.origin = tracing::field::Empty))]
    #[expect(
        clippy::too_many_arguments,
        reason = "internal navigation entry point forwarding flat destination and navigating parameters to navigate_with_before"
    )]
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080)"
    )]
    pub(super) async fn navigate(
        &self,
        page_id: &PageId,
        destination: Destination<'_>,
        navigating: Navigating,
        wait_until: WaitUntil,
        timeout: Option<Option<u64>>,
        charge: Charge,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        self.navigate_with_before(
            page_id,
            destination,
            navigating,
            wait_until,
            timeout,
            charge,
            None,
            context,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal helper adding optional before_navigation code-Hook callback to navigate"
    )]
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080)"
    )]
    pub(super) async fn navigate_with_before(
        &self,
        page_id: &PageId,
        destination: Destination<'_>,
        navigating: Navigating,
        wait_until: WaitUntil,
        timeout: Option<Option<u64>>,
        charge: Charge,
        before_navigate: Option<BeforeNavigate<'_>>,
        context: &CallContext,
    ) -> Result<Navigated, CallError> {
        let span = tracing::Span::current();
        if let Destination::Url(url) = destination {
            span.record("url.origin", goodfetch_engine::log::origin(url));
        }
        let (page, spent) = self
            .open(
                page_id,
                |page| page.driver.navigation_deadline(timeout),
                Some(context),
            )
            .await?;
        span.record("run_id", page.run.identity.id().as_str());
        let navigator = context.navigator(&page.run.identity);
        let Some(AdmittedDestination {
            reservation: request_reservation,
            going: resolved_going,
        }) = admit_destination(&page, destination, navigator, charge, context, &span).await?
        else {
            return Ok(Navigated { response: None });
        };
        let _files = navigator
            .reads_files()
            .then(|| page.owner.allow_file_navigation(navigator));
        let events = context.events();
        let deadline = page.driver.navigation_deadline(timeout)?;
        let blocked_before = page.owner.filter_lists_blocked();
        let applied_scriptlets = prepare_navigation_scriptlets(&page, destination).await;
        page.owner.clear_navigation_cache_hit();
        let run_hooks = match self
            .prepare_before_goto(page_id, &page, destination, navigating, before_navigate)
            .await
        {
            Ok(run_hooks) => run_hooks,
            Err(error) => {
                settle_request(&page, request_reservation, true).await;
                return Err(error);
            }
        };
        let nav_deadline = deadline.clone();
        let nav_started = page.clock.now();
        let navigated = run_navigation(
            &page,
            spent,
            destination,
            resolved_going,
            wait_until,
            deadline,
        )
        .await;
        settle_request(
            &page,
            request_reservation,
            page.owner.take_navigation_cache_hit(),
        )
        .await;
        // A failure the interception left while the navigation ran, such
        // as a route's handler failing on its document, is the
        // navigation's.
        if let Some(failure) = Self::left_failure(&page) {
            return Err(failure);
        }
        let page_navigation::NavigationArrived {
            arrived,
            read_encoding,
        } = navigated?;
        let Some(arrived) =
            arrival::arrived(page.run.identity.id(), page_id, arrived, events).await
        else {
            return Ok(Navigated { response: None });
        };
        record_arrived_observation(&page, &arrived);
        let consent_deadline =
            ConsentDeadline::start_navigation(&page, nav_deadline.as_ref(), nav_started, spent);
        Box::pin(self.finish_explicit_navigation(
            page_id,
            &page,
            settlement::ExplicitNavigation {
                destination,
                wait_until,
                timeout,
                consent_deadline,
                nav_started,
                arrived,
                read_encoding,
                blocked_before,
                run_hooks,
                applied_scriptlets,
            },
            events,
            context,
        ))
        .await
    }

    /// Runs pre-send lease and lifecycle checks, send-window marking,
    /// `before_navigation` hooks, and departed-origin storage capture before
    /// launching the navigation request, returning whether hooks are configured.
    async fn prepare_before_goto(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        destination: Destination<'_>,
        navigating: Navigating,
        before_navigate: Option<BeforeNavigate<'_>>,
    ) -> Result<bool, CallError> {
        page.life
            .call(PageEvent::Read, async {
                check_lease(page, destination.operation())
            })
            .await?;
        if navigating == Navigating::Program {
            page.sending(destination.operation()).await?;
        }
        let run_hooks = hooks::has_any(page.run.identity.settings().map(RunSettings::resolved));
        run_before_navigation_hooks(page_id, page, destination, run_hooks, before_navigate).await?;
        // Capture cookies and localStorage for the departed origin before
        // navigating away so updates or removals made on the current origin
        // survive cross-origin navigation and recovery (#4784).
        self.persist_departed_before_goto(page, destination.operation())
            .await?;
        Ok(run_hooks)
    }

    /// Persists the departed origin's cookies and `localStorage` before
    /// navigating away, when `page` already holds a committed document
    /// (#4784, #4785).
    async fn persist_departed_before_goto(
        &self,
        page: &OpenPage,
        operation: &'static str,
    ) -> Result<(), CallError> {
        if page.owner.has_in_flight_gestures() {
            return Ok(());
        }
        if page.owner.current_document().is_some() {
            self.sessions
                .persist_page_state(
                    page,
                    crate::sessions::PersistContext::without_input(operation),
                )
                .await?;
        }
        Ok(())
    }

    /// Raises a Human pause when `wall.on_wall: ask` detected a Wall on a
    /// domain outside `wall.domains` (ADR 0052; ticket #757).
    pub(super) async fn wall_ask_verdict(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        context: Option<&CallContext>,
    ) -> Result<(), CallError> {
        let Some(ask) = page.owner.take_wall_ask() else {
            return Ok(());
        };
        let form = context.map_or(Form::Catalog, CallContext::form);
        match Box::pin(self.pause_with_origin(
            goodfetch_protocol::page::pause::PagePauseParams {
                page_id: page_id.clone(),
                reason: Some(format!(
                    "wall ({:?}) on {}: approve reading past or decline",
                    ask.kind, ask.domain
                )),
                until: None,
                timeout: None,
            },
            form,
            goodfetch_protocol::run::PauseOrigin::Engine {
                step: goodfetch_protocol::run::EngineStep::Approval,
            },
        ))
        .await
        {
            Ok(_) => Ok(()),
            Err(error)
                if error.code() == goodfetch_protocol::connection::DEADLINE_EXCEEDED.name
                    || error.code()
                        == goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED.name =>
            {
                trace::provenance_with(&page.run.trace, || {
                    serde_json::json!({
                        "action": "wall_ask_declined",
                        "page_id": page_id,
                        "session_id": &page.session,
                        "url": ask.url,
                        "domain": ask.domain,
                        "wall": goodfetch_protocol::wall::WallMarker {
                            kind: ask.kind,
                            vendor: None,
                        },
                    })
                })
                .await;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Runs a navigation's one composed detection read on `response`,
    /// populating `response.encoding` when `read_encoding` is true and
    /// classifying its Block cause from the markers found (ADR 0140's C4,
    /// #3239).
    pub(super) async fn detect_navigation(
        &self,
        page: &OpenPage,
        judging: &recovery::Judging<'_>,
        response: &mut PageResponse,
        loader: Option<&str>,
        read_encoding: bool,
    ) -> Result<(Option<Block>, ConsentObserved, recovery::NavigationRead), CallError> {
        let deadline = ConsentDeadline::start_action(page);
        self.detect_navigation_with(
            page,
            judging,
            response,
            loader,
            read_encoding,
            ConsentDetection::Enabled,
            &deadline,
        )
        .await
    }

    pub(super) async fn detect_navigation_with_deadline(
        &self,
        page: &OpenPage,
        judging: &recovery::Judging<'_>,
        response: &mut PageResponse,
        loader: Option<&str>,
        read_encoding: bool,
        consent_deadline: &ConsentDeadline,
    ) -> Result<(Option<Block>, ConsentObserved, recovery::NavigationRead), CallError> {
        self.detect_navigation_with(
            page,
            judging,
            response,
            loader,
            read_encoding,
            ConsentDetection::Enabled,
            consent_deadline,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "composed detection read threads the judging plan, response, loader, encoding, consent mode, and deadline"
    )]
    pub(super) async fn detect_navigation_with(
        &self,
        page: &OpenPage,
        judging: &recovery::Judging<'_>,
        response: &mut PageResponse,
        loader: Option<&str>,
        read_encoding: bool,
        consent_detection: ConsentDetection,
        consent_deadline: &ConsentDeadline,
    ) -> Result<(Option<Block>, ConsentObserved, recovery::NavigationRead), CallError> {
        let block_plan = BlockPlan::new(&page.run, &page.driver, self.blocks.as_ref(), response);
        let resolved_loader = loader.or_else(|| Some(PageEvents::loader_of(&response.request_id)));
        let consent = if consent_detection == ConsentDetection::Off
            || ConsentHandling::of(&page.run.identity) == ConsentHandling::Off
        {
            recovery::ConsentCheck::Off
        } else {
            let wait_limit = consent_deadline.remaining(page.clock);
            recovery::ConsentCheck::On {
                loader: resolved_loader,
                wait_limit,
            }
        };
        let mut read = recovery::detect(
            judging,
            response,
            recovery::DetectionPlan {
                markers: block_plan.markers,
                consent,
                read_encoding,
                loader: resolved_loader,
            },
        )
        .await?;
        if read_encoding {
            response.encoding = read.take_encoding();
            if let Some(encoding) = response.encoding.as_deref() {
                page.owner
                    .record_document_encoding(&response.request_id, encoding);
            }
        }
        let consent_observed = if read.consent_detected() {
            ConsentObserved::Detected {
                loader: resolved_loader.map(str::to_owned),
            }
        } else {
            ConsentObserved::None
        };
        let block = block_plan.classify(response, read.markers());
        Ok((block, consent_observed, read))
    }

    /// Raises the consent wall the Consent prompt runner left in the main
    /// document of `page`, the page `page_id`, once, after waiting, within
    /// `deadline` (the original action deadline), for the verdict on a prompt
    /// the runner's first pass there found (ADR 0048, 2026-12-12; #4924):
    /// `consent_observed` is what `recovery`'s composed detection read saw on
    /// this navigation. On deadline expiry returns non-retryable
    /// `deadline_exceeded`, inferring neither clearance nor a Wall and leaving
    /// the pending check alive for a late verdict on the same document.
    pub(super) async fn consent_verdict(
        &self,
        page_id: &PageId,
        page: &OpenPage,
        consent_observed: ConsentObserved,
        deadline: ConsentDeadline,
        context: Option<&CallContext>,
    ) -> Result<(), CallError> {
        let form = context.map_or(Form::Catalog, CallContext::form);
        let detected_loader = if let ConsentObserved::Detected { loader } = consent_observed {
            page.owner
                .note_consent_detected_in_frame(page.driver.main_frame(), loader.as_deref());
            loader
        } else {
            None
        };
        let waited = tokio::select! {
            biased;
            waited = page.owner.await_consent_verdict_until(
                detected_loader.as_deref(),
                deadline.end(),
                page.clock,
            ) => waited,
            () = page.life.terminal() => VerdictWait::Retired,
        };
        match waited {
            VerdictWait::TimedOut => {
                tracing::debug!(
                    page_id = %page_id.0,
                    "the Consent prompt runner gave no verdict on a prompt it found within the action deadline"
                );
                return Err(deadline.exceeded(page.clock));
            }
            VerdictWait::Retired => {
                page.life.call(PageEvent::Read, async { Ok(()) }).await?;
                recovery::flush_deferred_provenance(&page.run, page_id, detected_loader.as_deref())
                    .await;
                return Ok(());
            }
            VerdictWait::Settled => {}
        }
        recovery::flush_deferred_provenance(&page.run, page_id, detected_loader.as_deref()).await;
        if let Some((domain, wall)) = page.owner.take_consent_ask() {
            let before = crate::consent::snapshot_consent_state(&page.driver).await;
            let paused = match Box::pin(self.pause_consent_wall(
                goodfetch_protocol::page::pause::PagePauseParams {
                    page_id: page_id.clone(),
                    reason: Some(format!(
                        "consent wall on {domain}: approve accepting consent or decline"
                    )),
                    until: None,
                    timeout: None,
                },
                form,
                domain.clone(),
            ))
            .await
            {
                Ok(paused) => paused,
                Err(error) => {
                    if error.code() == goodfetch_protocol::connection::DEADLINE_EXCEEDED.name
                        || error.code()
                            == goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED.name
                    {
                        if let Some(wall) = wall {
                            page.owner.put_consent_wall(wall);
                        }
                        self.consent_wall(page_id)?;
                    }
                    return Err(error);
                }
            };
            let loader_id = page.owner.current_document().map(|(loader, _, _)| loader);
            let target = ConsentPauseTarget {
                page_id,
                session_id: &page.session,
                run: &page.run,
                driver: &page.driver,
                accepted_consent: &page.accepted_consent,
                domain: &domain,
                loader_id: loader_id.as_deref(),
                person: paused.person.as_deref(),
                surface: context.map(CallContext::surface),
            };
            let state_changed = record_consent_pause_outcome(&target, before.as_ref()).await;
            if state_changed {
                self.sessions
                    .persist_recorded_source(
                        &page.session,
                        crate::sessions::PersistContext::after_input(
                            context.map_or("consent.on_wall", |c| c.operation().name),
                        ),
                    )
                    .await?;
            }
            return Ok(());
        }
        self.consent_wall(page_id)
    }
}

/// Installs matching Filter-list scriptlets for `destination` when
/// `filter_lists.page_scriptlets` is enabled on `page`.
async fn prepare_navigation_scriptlets(
    page: &OpenPage,
    destination: Destination<'_>,
) -> Option<crate::interception::AppliedScriptlets> {
    match destination {
        Destination::Url(url) => page.owner.prepare_page_scriptlets(url).await,
        _ => None,
    }
}
