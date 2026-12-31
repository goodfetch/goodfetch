//! Root CDP target/popup/worker event routing, pre-adopt Fetch fencing,
//! and page preparation on [`Browser`] (ADR 0014, ADR 0089, ADR 0121).

use std::sync::Arc;

use futures_util::FutureExt as _;
use goodfetch_cdp::generated::{
    browser, emulation as cdp_emulation, fetch, network, page, runtime, target,
};
use goodfetch_cdp::{Failure, RawEvent, SessionId as TargetSession, Subscription, SubscriptionEnd};
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use tokio_util::sync::CancellationToken;

use super::identity::Emulated;
use super::popups::{self, AttachDisposition};
use super::service_workers;
use super::{
    AttachedTarget, Browser, BrowserState, GPC_FALLBACK_SCRIPT, GpcDelivery, ServiceWorkers,
};
use crate::emulation::SessionEmulation;
use crate::errors::Call;

impl Browser {
    /// Attaches the engine to the page target `target_id` itself, a
    /// session it drives the page through, which is never let go of; a
    /// failure raises the code of `call`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future decrements its in-flight attach entry so no
    /// target stays recorded in `popups.own.attaching`.
    pub(super) async fn attach_own(
        &self,
        target_id: &target::TargetID,
        call: &Call,
    ) -> Result<TargetSession, CallError> {
        let guard = self.state.popups.begin_attaching(target_id);
        let attached = self
            .send(
                None,
                &target::AttachToTargetParams {
                    target_id: target_id.clone(),
                    flatten: Some(true),
                },
                call,
            )
            .await;
        guard.finish(
            attached
                .as_ref()
                .ok()
                .map(|attached| attached.session_id.as_str()),
        );
        attached.map(|attached| TargetSession(attached.session_id))
    }

    /// Turns on, once per browser, the browser's own interception of workers'
    /// scripts (`Other` requests at request stage), so a worker's script fetch
    /// can fail when blocked or send its context's identity instead of the
    /// headless browser's own.
    pub(super) async fn enable_worker_scripts(&self, call: &Call) -> Result<(), CallError> {
        self.state
            .service_workers
            .init_scripts(|| async {
                self.send_browser_setup(None, &service_workers::script_fetch_enable_params(), call)
                    .await
                    .map(drop)
            })
            .await
    }

    /// Starts following this browser's service workers, shared workers, and
    /// new pages on `tasks`, its owner's (ADR 0121, ADR 0085, ADR 0146): its
    /// browser events are read from now, then the browser attaches the engine
    /// to each worker and each page before it runs. A headless browser (whose
    /// pages show a non-headless window identity) also turns on worker-script
    /// interception here at launch, once per browser rather than on its first
    /// page's opening (C7, ADR 0140).
    pub(super) async fn start_target_watchers(&self, tasks: &RunIdentity) -> Result<(), CallError> {
        let events = self.connection.subscribe(None);
        tasks.spawn(self.clone().follow_root_events(events, tasks.clone()));
        self.send(
            None,
            &service_workers::auto_attach_params(popups::PAGE),
            &self.launching(),
        )
        .await
        .map(drop)?;
        if self.identity.is_some() {
            self.enable_worker_scripts(&self.launching()).await?;
        }
        Ok(())
    }

    /// Reads the browser's own events until its connection ends: each worker
    /// or page attached is handed on as its context chose, each detached
    /// session is forgotten, and each paused worker script fetch is answered.
    /// A reader that fell 4,096 events behind marks the browser so and
    /// resubscribes (spec #2256, #3261).
    pub(super) async fn follow_root_events(self, mut events: Subscription, tasks: RunIdentity) {
        loop {
            while let Some(event) = events.next().await {
                self.handle_root_event(&event, &tasks);
            }
            if events.ended() != Some(SubscriptionEnd::FellBehind) {
                return;
            }
            tracing::warn!(
                executable = %self.executable,
                "the reader of a browser's own events fell behind and lost some: it reads them again, and what the browser attached meanwhile may never run"
            );
            self.root_fell_behind.cancel();
            events = self.connection.subscribe(None);
        }
    }

    /// Acts on one browser-level event, spawning what it calls for on `tasks`.
    pub(super) fn handle_root_event(&self, event: &RawEvent, tasks: &RunIdentity) {
        if let Some(attached) = event.read::<target::AttachedToTargetEvent>() {
            if attached.target_info.r#type == service_workers::SERVICE_WORKER {
                let choice = self
                    .state
                    .service_workers
                    .of(attached.target_info.browser_context_id.as_ref());
                tasks.spawn(
                    self.clone()
                        .handle_worker_attach(attached, tasks.clone(), choice),
                );
            } else if attached.target_info.r#type == service_workers::SHARED_WORKER {
                let choice = self
                    .state
                    .service_workers
                    .shared_of(attached.target_info.browser_context_id.as_ref())
                    .map(ServiceWorkers::Allow);
                tasks.spawn(
                    self.clone()
                        .handle_worker_attach(attached, tasks.clone(), choice),
                );
            } else if attached.target_info.r#type == popups::PAGE {
                tasks.spawn(self.clone().handle_popup_attach(attached));
            }
        } else if let Some(detached) = event.read::<target::DetachedFromTargetEvent>() {
            let detached = TargetSession(detached.session_id);
            self.state.popups.forget(&detached);
            self.state.service_workers.detach_worker(&detached);
        } else if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
            tasks.spawn(self.clone().handle_script_fetch(paused));
        }
    }

    /// Handles a newly attached page target: hands a Session's popup (or lent
    /// tab) to its Session before letting it run, closes it if not taken in,
    /// leaves engine-attached targets untouched, and lets any other page target
    /// run and detaches from it (ADR 0056, ADR 0085, ADR 0089).
    pub(super) async fn handle_popup_attach(self, attached: target::AttachedToTargetEvent) {
        let session = TargetSession(attached.session_id);
        let mut waiting = attached.waiting_for_debugger;
        let info = attached.target_info;
        let (opener, handler, context, adopted) = match self
            .state
            .popups
            .resolve_attach(&info, &session, waiting)
            .await
        {
            AttachDisposition::OwnTarget => return,
            AttachDisposition::LetGo => {
                self.let_go_target(&session, waiting).await;
                return;
            }
            AttachDisposition::Popup {
                opener,
                handlers,
                context,
            } => {
                let mut matched = None;
                for candidate in handlers {
                    if candidate.holds(opener.clone()).await {
                        matched = Some(candidate);
                        break;
                    }
                }
                let Some(handler) = matched else {
                    self.let_go_target(&session, waiting).await;
                    return;
                };
                (opener, handler, context, None)
            }
            AttachDisposition::LentTab {
                opener,
                handler,
                context,
                adopted,
            } => (opener, handler, context, Some(adopted)),
        };
        let target = info.target_id.clone();
        let emulation = if self.launched {
            self.state.emulations.of(&context)
        } else {
            SessionEmulation::borrowed()
        };
        // On Chromium, `<a target="_blank">` (implicit `noopener`) and
        // `window.open(..., "noopener")` attach in a fresh browsing context
        // group with `waitingForDebugger: true` and `canAccessOpener: false`
        // before the renderer agent is active, so renderer-bound commands in
        // `prepare_page` deadlock until `Runtime.runIfWaitingForDebugger`
        // unpauses the navigation throttle. Enable browser-process `Fetch`
        // first so the initial navigation pauses before any byte leaves,
        // unpause, abort and capture its URL so the renderer activates, keep
        // pre-adopt `Fetch` active across `prepare_page` and `handler.take_in`
        // until Session interception installs its own `Fetch.enable` (or, on a
        // clean relayed Session, disable pre-adopt `Fetch` after `take_in`
        // succeeds), and replay `Page.navigate` under the adopted interception
        // (ADR 0089 D3).
        let mut pre_adopt: Option<PreAdoptFetch> = None;
        let prepared = if adopted.is_none() && waiting && !info.can_access_opener {
            let res = self
                .prepare_noopener_popup(&session, &emulation, &mut pre_adopt)
                .await;
            if pre_adopt.is_some() {
                waiting = false;
            }
            res
        } else {
            self.prepare_page(&session, &emulation).await
        };
        let taken = match prepared {
            Ok(()) => {
                let attached_target =
                    AttachedTarget::new(self.id(), session.clone(), context, info.target_id);
                if adopted.is_some() {
                    handler.take_in_lent(attached_target, opener).await
                } else if let Some(guard) = pre_adopt.as_mut() {
                    self.run_aborting_pre_adopt_fetch(
                        &session,
                        &mut guard.events,
                        &mut guard.deferred,
                        Some(&guard.handed_off),
                        handler.take_in(attached_target, opener),
                    )
                    .await
                } else {
                    handler.take_in(attached_target, opener).await
                }
            }
            Err(error) => {
                tracing::debug!(%error, "a popup went before it was prepared");
                false
            }
        };
        if taken {
            self.finish_taken_popup(target, &session, waiting, adopted, pre_adopt)
                .await;
            return;
        }
        if let Some(adopted) = adopted {
            let _ = adopted.send(None);
        }
        tracing::warn!(
            "a popup of a Session's page was not taken in, so it is closed before it runs"
        );
        self.close_rejected_popup(target, pre_adopt.as_mut().map(|g| (&session, g)))
            .await;
    }

    /// Completes adoption of a popup or lent tab after `take_in` /
    /// `take_in_lent` succeeded: disables temporary pre-adopt `Fetch` on clean
    /// relayed Sessions (`!was_handed_off()`), failing closed on error, then
    /// resumes, notifies any lent waiter, and replays any deferred navigation.
    async fn finish_taken_popup(
        &self,
        target: target::TargetID,
        session: &TargetSession,
        waiting: bool,
        adopted: Option<tokio::sync::oneshot::Sender<Option<TargetSession>>>,
        pre_adopt: Option<PreAdoptFetch>,
    ) {
        let deferred_navigation = if let Some(mut guard) = pre_adopt {
            if !guard.was_handed_off() {
                // Clean relayed Session (`needs_fetch == false`) skipped
                // `Fetch.enable` and primed relay auth instead: disable
                // temporary pre-adopt `Fetch` while still aborting paused
                // requests, and fail closed on error so no popup is left
                // with stalled pre-adopt `Fetch`.
                let disabled = self
                    .run_aborting_pre_adopt_fetch(
                        session,
                        &mut guard.events,
                        &mut guard.deferred,
                        None,
                        self.try_send(Some(session), &fetch::DisableParams {}),
                    )
                    .await;
                self.drain_pre_adopt_fetch(session, &mut guard.events, &mut guard.deferred)
                    .await;
                if let Err(error) = disabled {
                    tracing::warn!(
                        %error,
                        "could not disable pre-adopt Fetch on a noopener popup, so it is closed"
                    );
                    self.close_rejected_popup(target, Some((session, &mut guard)))
                        .await;
                    return;
                }
            }
            guard.deferred.take()
        } else {
            None
        };
        self.resume_target(session, waiting).await;
        if let Some(adopted) = adopted {
            let _ = adopted.send(Some(session.clone()));
        }
        if let Some((url, referrer)) = deferred_navigation {
            self.replay_deferred_navigation(session, url, referrer)
                .await;
        }
    }

    /// Closes a popup target that was not taken in (or whose clean-relayed
    /// pre-adopt `Fetch.disable` failed), keeping any active pre-adopt `Fetch`
    /// aborter running across `Target.closeTarget` so no request can escape.
    async fn close_rejected_popup(
        &self,
        target: target::TargetID,
        pre_adopt: Option<(&TargetSession, &mut PreAdoptFetch)>,
    ) {
        let close_params = target::CloseTargetParams { target_id: target };
        let close = self.try_send(None, &close_params);
        let result = match pre_adopt {
            Some((session, guard)) => {
                self.drain_pre_adopt_fetch(session, &mut guard.events, &mut guard.deferred)
                    .await;
                self.run_aborting_pre_adopt_fetch(
                    session,
                    &mut guard.events,
                    &mut guard.deferred,
                    None,
                    close,
                )
                .await
            }
            None => close.await,
        };
        if let Err(failure) = result {
            tracing::debug!(%failure, "a popup not taken in went before it was closed");
        }
    }

    /// Signals any active pre-adopt `Fetch` guard on `session` that Session
    /// interception has taken over `Fetch` via `Fetch.enable`.
    pub(super) fn handoff_pre_adopt_fetch(&self, session: &TargetSession) {
        if let Some(handed_off) = self.state.pre_adopt_fetch.lock().remove(&session.0) {
            handed_off.cancel();
        }
    }

    pub(super) async fn replay_deferred_navigation(
        &self,
        session: &TargetSession,
        url: String,
        referrer: Option<String>,
    ) {
        if let Err(failure) = self
            .try_send(
                Some(session),
                &page::NavigateParams {
                    url,
                    referrer,
                    transition_type: None,
                    frame_id: None,
                    referrer_policy: None,
                },
            )
            .await
        {
            tracing::debug!(%failure, "a noopener popup went before its navigation replayed");
        }
    }

    /// Prepares a `noopener` popup (`waitingForDebugger: true`,
    /// `canAccessOpener: false`) without deadlocking Chromium's renderer-less
    /// initial throttle: enables browser-process `Fetch` before unpausing,
    /// stores the active [`PreAdoptFetch`] guard into `pre_adopt` so pre-adopt
    /// `Fetch` remains active through `handler.take_in` (and through
    /// `Target.closeTarget` on failure) with zero unintercepted gap, and
    /// aborts/captures the initial document navigation so the renderer
    /// activates and `prepare_page` completes (ADR 0089 D3).
    async fn prepare_noopener_popup(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        pre_adopt: &mut Option<PreAdoptFetch>,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        let events = self.connection.subscribe(Some(session));
        let fetch_params = fetch::EnableParams {
            patterns: Some(vec![fetch::RequestPattern {
                url_pattern: Some("*".to_owned()),
                resource_type: None,
                request_stage: Some(fetch::RequestStage::Request),
            }]),
            handle_auth_requests: None,
        };
        self.send_browser_setup(Some(session), &fetch_params, &opening)
            .await?;
        let guard = pre_adopt.insert(PreAdoptFetch::new(Arc::clone(&self.state), session, events));
        self.run_aborting_pre_adopt_fetch(
            session,
            &mut guard.events,
            &mut guard.deferred,
            None,
            self.send(
                Some(session),
                &runtime::RunIfWaitingForDebuggerParams {},
                &opening,
            ),
        )
        .await?;
        self.run_aborting_pre_adopt_fetch(
            session,
            &mut guard.events,
            &mut guard.deferred,
            None,
            self.prepare_page(session, emulation),
        )
        .await
    }

    /// Drives `future` while aborting any `Fetch.requestPaused` emitted on
    /// `session`, stopping the pre-adopt abort loop as soon as `handed_off`
    /// cancels (when Session interception takes over `Fetch.enable`).
    pub(super) async fn run_aborting_pre_adopt_fetch<T>(
        &self,
        session: &TargetSession,
        events: &mut Subscription,
        deferred: &mut Option<(String, Option<String>)>,
        handed_off: Option<&CancellationToken>,
        future: impl Future<Output = T>,
    ) -> T {
        let mut future = std::pin::pin!(future);
        loop {
            if handed_off.is_some_and(CancellationToken::is_cancelled) {
                return future.await;
            }
            tokio::select! {
                biased;
                () = async {
                    match handed_off {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => return future.await,
                event = events.next() => {
                    let Some(event) = event else {
                        return future.await;
                    };
                    self.abort_pre_adopt_fetch(session, &event, deferred).await;
                }
                result = &mut future => return result,
            }
        }
    }

    /// Aborts any already-buffered `Fetch.requestPaused` events queued on
    /// `events` without waiting.
    pub(super) async fn drain_pre_adopt_fetch(
        &self,
        session: &TargetSession,
        events: &mut Subscription,
        deferred: &mut Option<(String, Option<String>)>,
    ) {
        while let Some(Some(event)) = events.next().now_or_never() {
            self.abort_pre_adopt_fetch(session, &event, deferred).await;
        }
    }

    /// Aborts any `Fetch.requestPaused` emitted on a `noopener` popup before
    /// Session adoption, recording the first main-frame document `(url, referrer)`.
    pub(super) async fn abort_pre_adopt_fetch(
        &self,
        session: &TargetSession,
        event: &RawEvent,
        deferred: &mut Option<(String, Option<String>)>,
    ) {
        let Some(paused) = event.read::<fetch::RequestPausedEvent>() else {
            return;
        };
        if deferred.is_none() && paused.resource_type == network::ResourceType::Document {
            let referrer = paused
                .request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("referer"))
                .and_then(|(_, val)| val.as_str())
                .map(str::to_owned);
            *deferred = Some((paused.request.url, referrer));
        }
        let _ = self
            .try_send(
                Some(session),
                &fetch::FailRequestParams {
                    request_id: paused.request_id,
                    error_reason: network::ErrorReason::Aborted,
                },
            )
            .await;
    }

    /// Handles a newly attached service or shared worker: hands a site's
    /// worker to its Session's interception under `choice`'s `allow`, closes
    /// it when interception cannot hold it or `choice` blocks it, then applies
    /// identity and fingerprint overrides before letting it run.
    pub(super) async fn handle_worker_attach(
        self,
        attached: target::AttachedToTargetEvent,
        tasks: RunIdentity,
        choice: Option<ServiceWorkers>,
    ) {
        let session = TargetSession(attached.session_id);
        let info = attached.target_info;
        let of_a_site = info.url.starts_with("http://") || info.url.starts_with("https://");
        let choice = choice.filter(|_| of_a_site);
        let held = match (choice, info.browser_context_id.clone()) {
            (Some(ServiceWorkers::Allow(handle)), Some(context)) => {
                let gone = tasks.owner().child_token();
                self.state
                    .service_workers
                    .attach_worker(session.clone(), gone.clone());
                let attached_target = AttachedTarget::new(
                    self.id(),
                    session.clone(),
                    context,
                    info.target_id.clone(),
                );
                handle(attached_target, gone, tasks).await
            }
            // A worker of a context that blocks them, whose script fetch went
            // through all the same, never runs.
            (Some(ServiceWorkers::Block), _) => false,
            (None | Some(ServiceWorkers::Allow(_)), _) => true,
        };
        if !held {
            let closed = self
                .try_send(
                    None,
                    &target::CloseTargetParams {
                        target_id: info.target_id,
                    },
                )
                .await;
            if let Err(failure) = closed {
                tracing::debug!(%failure, "a worker that may not run went first");
            }
            return;
        }
        if let Some(identity) = &self.identity
            && let Err(failure) = self
                .try_send(Some(&session), &identity.worker_command())
                .await
        {
            tracing::debug!(%failure, "a service worker went before it took its browser's identity");
        }
        let context = info.browser_context_id;
        if let Some(mask) = self.state.service_workers.mask_of(context.as_ref())
            && context.is_some()
            && let Err(error) = self.emulate_worker_opening(&session, &mask).await
        {
            tracing::debug!(%error, "a worker went before it took its Session's Fingerprint method's values");
        }
        if attached.waiting_for_debugger
            && let Err(failure) = self
                .try_send(Some(&session), &runtime::RunIfWaitingForDebuggerParams {})
                .await
        {
            tracing::debug!(%failure, "a worker went before it was let run");
        }
    }

    /// Prepares the page target attached on `session` for the engine, before
    /// it runs anything of its own: it reports itself focused, shows its
    /// browser's identity, reports its frames' lifecycle and its network, and
    /// applies the Session's device emulation (pipelined in order over CDP;
    /// the guard-world marker is registered together with the Consent prompt
    /// runner, or alone when consent handling is `off`, during `hold`; #4054).
    pub(super) async fn prepare_page(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        let focus_params = cdp_emulation::SetFocusEmulationEnabledParams { enabled: true };
        let identity_params = self.identity_locale_command(emulation, false);
        let page_enable_params = page::EnableParams::default();
        let lifecycle_params = page::SetLifecycleEventsEnabledParams { enabled: true };
        let network_params = network::EnableParams::default();

        let focus = self.start(Some(session), &focus_params, &opening).await?;
        let identity = match &identity_params {
            Some(params) => Some(self.start(Some(session), params, &opening).await?),
            None => None,
        };
        let page_enable = self
            .start(Some(session), &page_enable_params, &opening)
            .await?;
        let lifecycle = self
            .start(Some(session), &lifecycle_params, &opening)
            .await?;
        let network = self.start(Some(session), &network_params, &opening).await?;
        let emulation_answers = self
            .start_emulation(session, emulation, &opening, false)
            .await?;

        self.finish(Some(session), &focus_params, focus, &opening)
            .await?;
        if let (Some(params), Some(ans)) = (&identity_params, identity) {
            self.finish(Some(session), params, ans, &opening).await?;
        }
        let (_, page_retried) = self
            .finish(Some(session), &page_enable_params, page_enable, &opening)
            .await?;
        if page_retried {
            // `Page.enable` only succeeded after a `PageNotActive` retry, so
            // drop the pipelined `Page.setLifecycleEventsEnabled` answer and
            // re-issue it cleanly now that the Page agent is enabled.
            drop(lifecycle);
            self.send(Some(session), &lifecycle_params, &opening)
                .await?;
        } else {
            self.finish(Some(session), &lifecycle_params, lifecycle, &opening)
                .await?;
        }
        self.finish(Some(session), &network_params, network, &opening)
            .await?;
        self.finish_emulation(session, emulation_answers, &opening)
            .await?;
        if self.gpc_delivery == GpcDelivery::PageFallback {
            let mut headers = network::Headers::new();
            headers.insert(
                "Sec-GPC".to_owned(),
                serde_json::Value::String("1".to_owned()),
            );
            self.send(
                Some(session),
                &network::SetExtraHTTPHeadersParams { headers },
                &opening,
            )
            .await?;
            self.send(
                Some(session),
                &page::AddScriptToEvaluateOnNewDocumentParams {
                    source: GPC_FALLBACK_SCRIPT.to_owned(),
                    world_name: None,
                    include_command_line_api: None,
                    run_immediately: Some(true),
                },
                &opening,
            )
            .await?;
        }
        Ok(())
    }

    /// Has the worker attached on `session` show those of `values` a worker
    /// reads (its user agent, time zone and core count) within a deadline of
    /// opening a page.
    pub(super) async fn emulate_worker_opening(
        &self,
        session: &TargetSession,
        values: &Emulated,
    ) -> Result<(), CallError> {
        let opening = self.opening();
        if let Some(params) = values.worker_user_agent_command() {
            self.send(Some(session), &params, &opening).await?;
        }
        if let Some(zone) = &values.time_zone {
            self.send(
                Some(session),
                &cdp_emulation::SetTimezoneOverrideParams {
                    timezone_id: zone.clone(),
                },
                &opening,
            )
            .await?;
        }
        if let Some(cores) = values.core_count {
            self.send(
                Some(session),
                &cdp_emulation::SetHardwareConcurrencyOverrideParams {
                    hardware_concurrency: i64::from(cores),
                },
                &opening,
            )
            .await?;
        }
        Ok(())
    }

    /// Answers a browser-level paused request: fails a worker script fetch in
    /// a context that blocks service workers (or whose context cannot be
    /// resolved, ADR 0014), and otherwise continues it with the context's
    /// shown user agent and client hints.
    pub(super) async fn handle_script_fetch(self, paused: fetch::RequestPausedEvent) {
        let worker = if service_workers::is_script_fetch(&paused.request.headers) {
            Some(self.context_of_worker(&paused.frame_id).await)
        } else {
            None
        };
        // A worker the browser cannot name a context for is held as blocking,
        // so a failed lookup lets no worker run (ADR 0014: the policy fails
        // closed).
        let blocked = match &worker {
            None => false,
            Some(Err(_)) => true,
            Some(Ok(context)) => matches!(
                self.state.service_workers.of(context.as_ref()),
                Some(ServiceWorkers::Block)
            ),
        };
        let headers = match worker {
            Some(Ok(context)) => self
                .state
                .service_workers
                .shown(self.identity.as_ref(), context.as_ref())
                .map(|identity| service_workers::with_identity(&paused.request.headers, &identity)),
            None | Some(Err(_)) => None,
        };
        let answered = if blocked {
            self.try_send(
                None,
                &fetch::FailRequestParams {
                    request_id: paused.request_id,
                    error_reason: network::ErrorReason::Failed,
                },
            )
            .await
            .map(drop)
        } else {
            self.try_send(
                None,
                &fetch::ContinueRequestParams {
                    request_id: paused.request_id,
                    url: None,
                    method: None,
                    post_data: None,
                    headers,
                    intercept_response: None,
                },
            )
            .await
            .map(drop)
        };
        if let Err(failure) = answered {
            tracing::debug!(%failure, "a request went before the browser's interception answered it");
        }
    }

    /// The browser context of the worker whose target is `worker`, which a
    /// script fetch names as its frame, as the browser names it.
    pub(super) async fn context_of_worker(
        &self,
        worker: &str,
    ) -> Result<Option<browser::BrowserContextID>, Failure> {
        self.try_send(
            None,
            &target::GetTargetInfoParams {
                target_id: Some(worker.to_owned()),
            },
        )
        .await
        .map(|found| found.target_info.browser_context_id)
    }

    /// Lets the target attached on `session` run, when it waits for the engine.
    pub(super) async fn resume_target(&self, session: &TargetSession, waiting: bool) {
        if waiting
            && let Err(failure) = self
                .try_send(Some(session), &runtime::RunIfWaitingForDebuggerParams {})
                .await
        {
            tracing::debug!(%failure, "a page target went before it was let run");
        }
    }

    /// Lets the target attached on `session` run, then detaches the engine
    /// from it: the engine keeps no session on a page it does not drive there.
    pub(super) async fn let_go_target(&self, session: &TargetSession, waiting: bool) {
        self.resume_target(session, waiting).await;
        if let Err(failure) = self
            .try_send(
                None,
                &target::DetachFromTargetParams {
                    session_id: Some(session.0.clone()),
                    target_id: None,
                },
            )
            .await
        {
            tracing::debug!(%failure, "a page target went before it was let go of");
        }
    }
}

/// Active pre-adopt `Fetch` guard for a `noopener` popup (`waitingForDebugger:
/// true`, `canAccessOpener: false`). Keeps pre-adopt `Fetch.enable` active and
/// aborts every `Fetch.requestPaused` across `Runtime.runIfWaitingForDebugger`,
/// `prepare_page`, and `handler.take_in` until either Session interception
/// installs its own `Fetch.enable` (cancelling `handed_off` with zero
/// unintercepted gap) or the guard disables pre-adopt `Fetch` / closes the
/// rejected target (ADR 0089 D3).
struct PreAdoptFetch {
    state: Arc<BrowserState>,
    session_id: String,
    events: Subscription,
    handed_off: CancellationToken,
    deferred: Option<(String, Option<String>)>,
}

impl PreAdoptFetch {
    fn new(state: Arc<BrowserState>, session: &TargetSession, events: Subscription) -> Self {
        let handed_off = CancellationToken::new();
        state
            .pre_adopt_fetch
            .lock()
            .insert(session.0.clone(), handed_off.clone());
        Self {
            state,
            session_id: session.0.clone(),
            events,
            handed_off,
            deferred: None,
        }
    }

    fn was_handed_off(&self) -> bool {
        self.handed_off.is_cancelled()
    }
}

impl Drop for PreAdoptFetch {
    fn drop(&mut self) {
        if let Some(mut map) = self.state.pre_adopt_fetch.lock_on_drop() {
            map.remove(&self.session_id);
        }
    }
}
