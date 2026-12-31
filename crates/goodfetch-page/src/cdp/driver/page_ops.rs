//! [`PageDriver`] operational methods: deadlines, close, blank navigation,
//! command dispatch, cookies, lent targets, popups, workers, and network
//! failure translation (ADR 0089, ADR 0129, ADR 0143).

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{fetch, network, page, runtime, storage, target};
use goodfetch_cdp::{Command, Failure, SessionId as TargetSession, Subscription};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::deadline::Deadline;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;

use super::carry::Origins;
use super::identity::Emulated;
use super::page::{NavigationCall, NavigationGuard, RemainingDeadline};
use super::permit_waits::PermitWaits;
use super::popups::SessionKey;
use super::world;
use super::{
    ActiveNavigation, AttachedTarget, Browser, BrowserId, ExcludedWait, LentTargetsGuard, OnPopup,
    OnWorker, PageDriver, ServiceWorkers, SessionEgress, Started, WeakBrowser,
};
use crate::cdp::TargetId;
use crate::errors::Call;
use crate::page_worlds::PageWorlds;

impl PageDriver {
    /// Whether a navigation call waits on the page now.
    pub(crate) fn navigation_waits(&self) -> bool {
        self.navigating.borrow().count > 0
    }

    /// Watches the originating navigation on this page for cancellation,
    /// timeout, or superseding navigation (#4914).
    pub(crate) fn watch_navigation(&self) -> NavigationGuard {
        let mut navigating = self.navigating.subscribe();
        let mut started = self.started.subscribe();
        let captured = navigating.borrow_and_update().stack.last().cloned();
        let started_at = *started.borrow_and_update();
        NavigationGuard {
            captured,
            started_at,
            navigating,
            started,
        }
    }

    /// Remaining deadline of the navigation captured by `nav` (or `None` when
    /// that call explicitly set `timeout: null`), falling back to the Run's
    /// default `timeout.navigation` only when `nav` originated outside a
    /// waiting navigation call (#4914).
    pub(crate) fn remaining_navigation_deadline(
        &self,
        nav: &NavigationGuard,
    ) -> Option<RemainingDeadline> {
        let Some((_, active)) = nav.captured.as_ref() else {
            return Some(RemainingDeadline {
                deadline: self.browser.deadlines.navigation.clone(),
                spent: self.spent,
            });
        };
        let deadline = active.deadline.as_ref()?.clone();
        let total_elapsed = self
            .run_clock()
            .now()
            .saturating_duration_since(active.started_at);
        let excluded_now = self
            .waits
            .as_ref()
            .map_or(Duration::ZERO, |waits| waits.excluded_elapsed());
        let excluded_delta = excluded_now.saturating_sub(active.excluded_at_start);
        let active_elapsed = total_elapsed.saturating_sub(excluded_delta);
        Some(RemainingDeadline {
            deadline,
            spent: active.prior_spent.saturating_add(active_elapsed),
        })
    }

    /// The Run's default `timeout.navigation` deadline for this page.
    pub(crate) fn default_navigation_deadline(&self) -> &Deadline {
        &self.browser.deadlines.navigation
    }

    /// Suspends the page's navigation deadline and holds its crawl-handler
    /// lease while an operation excluded from `timeout.navigation` and
    /// `timeout.handler` (such as the Challenge ladder, ADRs 0080 and 0093)
    /// runs. Both resume when the returned guard drops.
    pub(crate) fn begin_excluded_wait(&self, url: &str) -> ExcludedWait {
        ExcludedWait {
            _permit: self.waits.as_ref().map(PermitWaits::begin),
            _lease: self.value().lease().map(|lease| lease.permit_wait(url)),
        }
    }

    /// This page's driver for a call that spent `spent` of its own deadline
    /// before its work began, waiting for the page's `Runtime` (ADR 0019),
    /// which its navigation deadlines count.
    pub(crate) fn having_spent(&self, spent: Duration) -> Cow<'_, Self> {
        if spent.is_zero() {
            return Cow::Borrowed(self);
        }
        let mut page = self.clone();
        page.spent = spent;
        Cow::Owned(page)
    }

    /// The page's action deadline, its Run's `timeout.action`.
    pub(crate) fn action_deadline(&self) -> &Deadline {
        &self.browser.deadlines.action
    }

    /// Runs `future` within the page's navigation deadline, its Run's
    /// `timeout.navigation`, the page's waits for its gate's and its
    /// proxy's permits not counted.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` naming `timeout.navigation` and `waited_for`
    /// once the deadline passed first; it counts as elapsed the time the
    /// deadline counted, its permit waits left out (ADRs 0080 and 0093).
    pub(crate) async fn within_navigation_deadline<F: Future>(
        &self,
        waited_for: WaitedFor,
        future: F,
    ) -> Result<F::Output, CallError> {
        Box::pin(self.within(Some(&self.browser.deadlines.navigation), waited_for, future)).await
    }

    /// The deadline of a navigation whose call's own `timeout` is
    /// `timeout`: its Run's `timeout.navigation` when absent
    /// ([`Deadline::of_call`]).
    ///
    /// # Errors
    ///
    /// `setting_invalid` for a `timeout` of 0, naming `timeout.navigation`
    /// at the run layer from the call's argument.
    #[expect(
        clippy::option_option,
        reason = "the param's three states as the protocol carries them (ADR 0080): absent, `null` or a duration"
    )]
    pub(crate) fn navigation_deadline(
        &self,
        timeout: Option<Option<u64>>,
    ) -> Result<Option<Deadline>, CallError> {
        Deadline::of_call(
            &self.browser.deadlines.navigation,
            &TIMEOUT_NAVIGATION,
            timeout,
        )
    }

    /// Runs `future` within `deadline`, the page's waits for its gate's and
    /// its proxy's permits not counted; with no deadline, until it ends.
    ///
    /// # Errors
    ///
    /// `deadline_exceeded` naming the deadline's setting and `waited_for`
    /// once the deadline passed first; it counts as elapsed the time the
    /// deadline counted, its permit waits left out (ADRs 0080 and 0093).
    pub(crate) async fn within<F: Future>(
        &self,
        deadline: Option<&Deadline>,
        waited_for: WaitedFor,
        future: F,
    ) -> Result<F::Output, CallError> {
        let Some(deadline) = deadline else {
            return Ok(future.await);
        };
        let limit = deadline.duration();
        let left = limit.saturating_sub(self.spent);
        let done = match &self.waits {
            Some(waits) => waits.within(left, future).await.ok(),
            None if left.is_zero() => None,
            None => tokio::time::timeout(left, future).await.ok(),
        };
        done.ok_or_else(|| deadline.exceeded(waited_for, limit))
    }

    /// Closes the page's target, as the engine closes a page of its own
    /// once it is done with it; a target gone already has nothing to close.
    pub(crate) async fn close(&self) {
        if let Err(failure) = self
            .browser
            .send_unleased(
                None,
                &target::CloseTargetParams {
                    target_id: self.frame.clone(),
                },
            )
            .await
        {
            tracing::debug!(%failure, "the engine's page was gone already");
        }
        self.browser.state.hidden.closed(&self.context, &self.frame);
    }

    /// Asks the page to close as a person closing its tab does: its
    /// `beforeunload` handlers run first, and it closes once they let it.
    ///
    /// # Errors
    ///
    /// The code of `operation` when the page cannot be asked.
    pub(crate) async fn close_running_before_unload(
        &self,
        operation: &'static str,
    ) -> Result<(), CallError> {
        self.browser
            .send(
                Some(&self.session),
                &page::CloseParams {},
                &Call::Action { operation },
            )
            .await
            .map(drop)
    }

    /// Navigates the page to `about:blank` during release (`spare_page: blank`,
    /// ADR 0143), sending `Page.navigate` unleased so a released attempt's
    /// ended lease does not withhold it.
    pub(crate) async fn navigate_blank(&self) -> Result<(), Failure> {
        self.browser
            .send_unleased(
                Some(&self.session),
                &page::NavigateParams {
                    url: "about:blank".to_owned(),
                    referrer: None,
                    transition_type: None,
                    frame_id: None,
                    referrer_policy: None,
                },
            )
            .await
            .map(drop)
    }

    /// The events of the page's target, from when this answers, which its
    /// page's reader hands on.
    pub(crate) fn events(&self) -> Subscription {
        self.page_reader.events_on(&self.session)
    }

    /// Its page's reader's task, which hands each event on to the page's
    /// parts and, given `origins`, watches the origins its documents show:
    /// spawned once, where the page is taken in. A later call's ends at
    /// once.
    pub(crate) fn reading(&self, origins: Option<&Origins>) -> impl Future<Output = ()> + use<> {
        self.page_reader
            .reading(origins.cloned().map(Origins::watcher))
    }

    /// Sends `params` on the page's target as one of the commands that open the page: a failure raises
    /// `browser_launch_failed` or `page_crashed`.
    pub(crate) async fn opening_command<C: Command>(
        &self,
        params: &C,
    ) -> Result<C::Returns, CallError> {
        let result = self
            .browser
            .send(Some(&self.session), params, &self.browser.opening())
            .await;
        if result.is_ok() && C::METHOD == fetch::EnableParams::METHOD {
            self.browser.handoff_pre_adopt_fetch(&self.session);
        }
        result
    }

    /// Queues `params` on the page's target in strict wire order as one of the
    /// commands that open the page without waiting for its reply, so
    /// back-to-back opening commands pipeline in order even under queue
    /// backpressure (#4054).
    pub(crate) async fn start_opening_command<C>(
        &self,
        params: &C,
    ) -> Result<Started<C::Returns>, CallError>
    where
        C: Command,
        C::Returns: Send + 'static,
    {
        self.browser
            .start(Some(&self.session), params, &self.browser.opening())
            .await
    }

    /// Awaits a pipelined opening command started with
    /// [`Self::start_opening_command`], retrying on [`Refusal::PageNotActive`]
    /// (#2328) and returning `(returned, retried)`.
    pub(crate) async fn finish_opening_command<C>(
        &self,
        started: Started<C::Returns>,
        params: &C,
    ) -> Result<(C::Returns, bool), CallError>
    where
        C: Command,
    {
        self.browser
            .finish(
                Some(&self.session),
                params,
                started,
                &self.browser.opening(),
            )
            .await
    }

    /// Sends `commands` on the page's target as one burst, which goes out
    /// whole or not at all, within the deadline of `call`, recorded in the
    /// Run trace; a failure raises the code of `call`: the CDP module's
    /// primitives' commands.
    pub(crate) async fn burst<C: Command>(
        &self,
        commands: &[C],
        call: &Call,
    ) -> Result<(), CallError> {
        self.browser
            .burst(Some(&self.session), commands, call)
            .await
    }

    /// Sends `params` on the page's target within the deadline of `call`,
    /// recorded in the Run trace; a failure raises the code of `call`.
    pub(crate) async fn command_for<C: Command>(
        &self,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        self.browser.send(Some(&self.session), params, call).await
    }

    /// Queues `params` on the page's target without waiting for a reply, for
    /// cancel-safe drop cleanup (releasing a held button or key mid-dwell).
    pub(crate) fn send_best_effort<C: Command>(&self, params: &C) -> bool {
        self.browser.send_best_effort(Some(&self.session), params)
    }

    /// Queues a zero-argument `Runtime.callFunctionOn` on `object_id` on
    /// `session` (or the page's own target when `None`) without waiting for a
    /// reply, for cancel-safe / post-settlement best-effort cleanup (#4783).
    pub(crate) fn call_handle_no_args_best_effort(
        &self,
        session: Option<&TargetSession>,
        object_id: &str,
        function: &str,
    ) -> bool {
        let cmd =
            world::call_handle_no_args_typed::<serde::de::IgnoredAny>(object_id, function, false);
        self.browser
            .send_best_effort(Some(session.unwrap_or(&self.session)), &cmd)
    }

    /// Queues `Runtime.callFunctionOn` in `context` on `session` without
    /// waiting for a reply, for best-effort cleanup on a child frame (#4783).
    pub(crate) fn call_in_best_effort(
        &self,
        session: &TargetSession,
        context: runtime::ExecutionContextId,
        function: &str,
    ) -> bool {
        let cmd = world::call_typed::<_, serde::de::IgnoredAny>(function, &(), context);
        self.browser.send_best_effort(Some(session), &cmd)
    }

    /// Sets a browser cookie on this page's Session via CDP `Network.setCookie`,
    /// used by Hook `page.set_cookie` callbacks (ADR 0088, issue 954).
    ///
    /// # Errors
    ///
    /// Returns the CDP failure translated for `operation`.
    pub(crate) async fn set_cookie(
        &self,
        name: String,
        value: String,
        url: Option<String>,
        domain: Option<String>,
        path: Option<String>,
        operation: &'static str,
    ) -> Result<(), CallError> {
        let call = crate::errors::Call::Action { operation };
        let params = network::SetCookieParams {
            name,
            value,
            url,
            domain,
            path,
            secure: None,
            http_only: None,
            same_site: None,
            expires: None,
            priority: None,
            source_scheme: None,
            source_port: None,
            partition_key: None,
        };
        let _ = self.command_for(&params, &call).await?;
        Ok(())
    }

    /// Sends `params` on the page's target, recorded in the Run trace,
    /// answering the failure itself: the interception's commands, whose
    /// request may be gone.
    pub(crate) async fn command<C: Command>(&self, params: &C) -> Result<C::Returns, Failure> {
        let result = self.browser.try_send(Some(&self.session), params).await;
        if result.is_ok() && C::METHOD == fetch::EnableParams::METHOD {
            self.browser.handoff_pre_adopt_fetch(&self.session);
        }
        result
    }

    /// The cookies of the page's browser context, as the browser holds them
    /// now, asked of the browser: a shared or service worker's target
    /// answers no `Network.getCookies`.
    pub(crate) async fn context_cookies(&self) -> Result<Vec<network::Cookie>, Failure> {
        self.browser
            .try_send(
                None,
                &storage::GetCookiesParams {
                    browser_context_id: Some(self.context.clone()),
                },
            )
            .await
            .map(|found| found.cookies)
    }

    /// The Error code `failure` raises from `call`, naming how the browser
    /// ended when it was lost.
    pub(crate) async fn raised(&self, call: &Call, failure: &Failure) -> CallError {
        self.browser.failed(call, failure).await
    }

    /// This page's driver with each command it sends counted on `row` as
    /// well, as a guarded action's attempt counts its commands by its kind
    /// and a guard's check its own (ADR 0140's C3).
    pub(crate) fn counting(&self, row: Row) -> Self {
        let mut page = self.clone();
        page.browser = page.browser.with_counting(row);
        page
    }

    /// The Counted work of the page's Run.
    pub(crate) fn work(&self) -> &CountedWork {
        &self.browser.work
    }

    /// Whether this page runs on an engine-managed local CDP WebSocket server
    /// (Lightpanda, issue 1653) rather than Chromium.
    pub(crate) fn is_local_cdp(&self) -> bool {
        self.browser.local_cdp
    }

    /// Marks the start of a navigation the engine sends on the page, and
    /// answers whether the engine started another after it since: a
    /// navigation the browser cancelled for that one is superseded.
    pub(crate) fn navigation_started(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let mut generation = 0;
        self.started.send_modify(|started| {
            *started += 1;
            generation = *started;
        });
        let started = Arc::clone(&self.started);
        move || *started.borrow() > generation
    }

    /// Marks that an engine navigation actually started a cross-document load
    /// in the browser (never called for `#hash`, `javascript:`, or refused
    /// `page.goto`), so `settle_gesture` only flags `superseded_before_start`
    /// on a real superseding cross-document navigation (#4783).
    pub(crate) fn cross_document_navigation_started(&self) {
        self.cross_document_started.send_modify(|started| {
            *started += 1;
        });
    }

    /// A navigation call waiting on the page from now until it is dropped:
    /// a request the navigation gate refuses meanwhile raises from it, and
    /// sub-operations inherit its remaining `deadline` (#4914).
    pub(crate) fn navigation_waiting(&self, deadline: Option<&Deadline>) -> NavigationCall<'_> {
        let active = ActiveNavigation {
            deadline: deadline.cloned(),
            started_at: self.run_clock().now(),
            prior_spent: self.spent,
            excluded_at_start: self
                .waits
                .as_ref()
                .map_or(Duration::ZERO, |waits| waits.excluded_elapsed()),
        };
        NavigationCall::start(&self.navigating, active)
    }

    /// Runs `command`, a command the page's target answers, and answers
    /// once every event the browser sent before that answer is handed on.
    pub(crate) async fn after_events<T>(&self, command: impl Future<Output = T>) -> T {
        self.page_reader.after_events(command).await
    }

    /// The isolated worlds registry shared across this page and its
    /// out-of-process frames, scoped to this driver's target session.
    pub(crate) fn worlds(&self) -> &PageWorlds {
        self.child_worlds
            .as_ref()
            .unwrap_or_else(|| self.page_reader.worlds())
    }

    /// The driver of the page's child target on `session`: its commands go
    /// there, and it shares everything else with the page's, so its page's
    /// main frame is never one of its own frames.
    pub(crate) fn on_child(&self, session: TargetSession) -> Self {
        self.page_reader.watch_session(&session);
        let child_worlds = Some(self.page_reader.worlds().for_session(session.0.clone()));
        Self {
            session,
            child_worlds,
            ..self.clone()
        }
    }

    /// Opens a per-loan target correlation scope so only tabs created by this
    /// Lent page via [`Self::create_lent_target`] are taken under the Session's
    /// `Fetch` interception and `NavigationGate` before running (ADR 0056,
    /// ADR 0089).
    pub(crate) fn begin_lent_targets(&self) -> LentTargetsGuard {
        let handler = self.popup_handler.lock().clone();
        self.browser
            .state
            .popups
            .begin_lent(&self.context, TargetId(self.frame.clone()), handler)
    }

    /// Sends a library-initiated `Target.createTarget` on a Lent page and
    /// correlates the returned `targetId` with `Popups` so only this loan's
    /// created tab enters the Session's `Fetch` interception and
    /// `NavigationGate`, leaving concurrent tabs opened by other owners in a
    /// Borrowed browser's default context untouched (ADR 0056, ADR 0089).
    ///
    /// Whenever `!self.is_local_cdp()`, unconditionally awaits adoption
    /// (`handle_popup_attach` installing `Fetch`/`NavigationGate` on the new
    /// target) before returning `Ok(answer)` — including for `"about:blank"`
    /// or `{}` creations — so an immediate `Target.attachToTarget` +
    /// `Runtime.evaluate("fetch(...)")` cannot outrace interception
    /// (ADR 0089 D3). When `navigate_url` is `Some`, `params` creates the
    /// target at `"about:blank"` and issues `Page.navigate` on the adopted
    /// session afterwards, closing the created target and propagating any
    /// `Page.navigate` error.
    pub(crate) async fn create_lent_target(
        &self,
        scope: &LentTargetsGuard,
        params: serde_json::Value,
        navigate_url: Option<&str>,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let create = scope.begin_create();
        let result = self
            .browser
            .send_raw(None, "Target.createTarget".to_owned(), params, call)
            .await;
        let created_target = result
            .as_ref()
            .ok()
            .and_then(|answer| answer.get("targetId"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let adopted_rx = create.finish(created_target.clone());
        let answer = result?;
        if !self.is_local_cdp() {
            let adopted_session = if let Some(rx) = adopted_rx {
                let limit = self.browser.deadlines.command_limit(call);
                tokio::select! {
                    biased;
                    () = self.browser.closing.cancelled() => None,
                    awaited = tokio::time::timeout(limit, rx) => awaited.ok().and_then(Result::ok).flatten(),
                }
            } else {
                None
            };
            let Some(adopted_session) = adopted_session else {
                if let Some(target_id) = created_target {
                    let _ = self
                        .browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await;
                }
                return Err(CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    "lent target was not adopted before returning to caller",
                ));
            };
            if let Some(url) = navigate_url
                && let Err(error) = self
                    .browser
                    .send(
                        Some(&adopted_session),
                        &page::NavigateParams {
                            url: url.to_owned(),
                            referrer: None,
                            transition_type: None,
                            frame_id: None,
                            referrer_policy: None,
                        },
                        call,
                    )
                    .await
            {
                if let Some(target_id) = created_target {
                    let _ = self
                        .browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await;
                }
                return Err(error);
            }
        }
        Ok(answer)
    }

    /// Hands the popups of this page's Session in its browser context to
    /// `handler` and remembers `handler` on the page for `LentTab` routing.
    pub(crate) fn follow_popups(&self, handler: OnPopup) {
        *self.popup_handler.lock() = Some(Arc::clone(&handler));
        self.browser
            .state
            .popups
            .follow(&self.context, self.session_key, handler);
    }

    /// The driver of a prepared popup or lent tab target on this page's
    /// browser; its Session's proxy is the one [`Self::with_egress`] gives it.
    pub(crate) fn attach_popup(&self, attached: AttachedTarget) -> Self {
        let (session, context, target_id) = attached.into_parts();
        Self::new(
            self.browser.detached(),
            session,
            SessionEgress::default(),
            context,
            target_id,
            self.session_key,
        )
    }

    /// The browser's ID and weak handle, kept by a Session's interception to
    /// wrap attached workers without retaining evicted or stopped browsers.
    pub(crate) fn worker_browser(&self) -> (BrowserId, WeakBrowser) {
        (self.browser.id(), self.browser.downgrade())
    }

    /// The driver of a service or shared worker attached on `browser`: only
    /// its Session's interception sends commands on it, and no navigation,
    /// gesture or document is its. Its Session's proxy and relay are the ones
    /// [`Self::with_egress`] gives it. Returns `None` if `browser` has been
    /// dropped or does not match `attached`.
    pub(crate) fn service_worker(browser: &WeakBrowser, attached: AttachedTarget) -> Option<Self> {
        let shared = browser.upgrade_shared()?;
        if shared.id != attached.browser_id() {
            return None;
        }
        let (session, context, target_id) = attached.into_parts();
        Some(Self::new(
            Browser::from_shared(shared),
            session,
            SessionEgress::default(),
            context,
            target_id,
            SessionKey(0),
        ))
    }

    /// Its Session's proxy and egress relay, shared.
    pub(crate) fn egress_handle(&self) -> SessionEgress {
        self.egress.clone()
    }

    /// This driver with its Session's `egress`, whose challenges it
    /// answers: a service worker's requests reach the proxy, or the relay,
    /// of the context its pages are in.
    pub(crate) fn with_egress(mut self, egress: SessionEgress) -> Self {
        Arc::make_mut(&mut self.shared).egress = egress;
        self
    }

    /// Chooses, once for the page's browser context, what becomes of the
    /// service workers of its sites (ADR 0121); a later choice for the same
    /// context changes nothing. `block`, or a context that shows another
    /// user agent than the browser's own, turns on the browser's own
    /// interception of workers' scripts first, so their fetch can fail or
    /// send the context's.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses that
    /// interception.
    pub(crate) async fn service_workers(&self, choice: ServiceWorkers) -> Result<(), CallError> {
        let browser = &self.browser;
        if matches!(choice, ServiceWorkers::Block)
            || browser
                .state
                .service_workers
                .shown(browser.identity.as_ref(), Some(&self.context))
                .is_some()
        {
            browser.enable_worker_scripts(&browser.opening()).await?;
        }
        browser
            .state
            .service_workers
            .record_context(&self.context, choice);
        Ok(())
    }

    /// Hands, once for the page's browser context, the shared workers of
    /// its sites to `handler` before they run; a later handler for the same
    /// context changes nothing.
    pub(crate) fn shared_workers(&self, handler: OnWorker) {
        self.browser
            .state
            .service_workers
            .record_shared(&self.context, handler);
    }

    /// Has, once for the page's browser context, each of its service and
    /// shared workers show those of `values` a worker reads before it runs;
    /// later values for the same context change nothing.
    pub(crate) fn emulate_in_context_workers(&self, values: Emulated) {
        self.browser
            .state
            .service_workers
            .record_mask(&self.context, values);
    }

    /// Translates a browser network failure `error` for `url` (with egress
    /// relay sequence `mark`) into a [`CallError`]: relay net-error rewrite,
    /// relay refusal, certificate inspection (`certificate_invalid`), proxy
    /// failure, or fallback `navigation_failed`.
    pub(crate) async fn translate_network_failure(
        &self,
        url: &str,
        error: &goodfetch_engine::net_error::NetError,
        mark: Option<u64>,
    ) -> CallError {
        let relayed = self
            .relay()
            .and_then(|relay| relay.net_error(url, error, mark));
        let error = relayed.as_ref().unwrap_or(error);
        if let Some(refused) = self
            .relay()
            .and_then(|relay| Some(relay.take_refusal(url, Some(mark?))?.error()))
        {
            return refused;
        }
        if let Some(failure) = crate::errors::certificate_failure(error) {
            let examined = match self.relay() {
                Some(relay) => relay.examine(url).await,
                None => None,
            };
            let host = url::Url::parse(url)
                .ok()
                .and_then(|parsed| parsed.host_str().map(str::to_owned))
                .unwrap_or_default();
            return examined
                .unwrap_or(goodfetch_engine::tls::CertificateInvalid { host, failure })
                .error();
        }
        self.proxy()
            .and_then(|proxy| proxy.failure(url, error))
            .unwrap_or_else(|| crate::errors::network_error(url, error.name()))
    }

    /// Has the worker this driver drives show those of `values` a worker reads,
    /// its user agent, time zone and core count, from now on, within a deadline
    /// of opening a page.
    ///
    /// # Errors
    ///
    /// The code of opening a page when the browser refuses.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the values set.
    pub(crate) async fn emulate_worker_opening(&self, values: &Emulated) -> Result<(), CallError> {
        self.browser
            .emulate_worker_opening(&self.session, values)
            .await
    }
}
