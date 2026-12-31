//! Core [`Browser`] command transport, deadline enforcement, GPC setup,
//! emulation, and permission grants (ADR 0127, ADR 0129).

use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{browser, emulation as cdp_emulation, runtime};
use goodfetch_cdp::{Command, Failure, Refusal, SessionId as TargetSession};
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::lease::LeaseEnded;

use super::identity::Identity;
use super::{
    Browser, BrowserId, BrowserShared, EmulationAnswer, GpcDelivery, HOP, OPENING, RELEASING,
    RequestValue, STEALTH_SETUP, Started, UNBOUNDED, WeakBrowser,
};
use crate::cdp::failures::call_error;
use crate::emulation::SessionEmulation;
use crate::errors::Call;

impl Browser {
    /// Wraps immutable per-browser state in a fresh [`Browser`] handle with no
    /// page-specific request value or command counting.
    pub(super) fn new(shared: BrowserShared) -> Self {
        Self::from_shared(Arc::new(shared))
    }

    /// Reconstructs a [`Browser`] handle from shared per-browser state with no
    /// page-specific request value or command counting.
    pub(super) fn from_shared(shared: Arc<BrowserShared>) -> Self {
        Self {
            shared,
            request: None,
            counting: None,
        }
    }

    /// This browser's unique identifier.
    pub(super) fn id(&self) -> BrowserId {
        self.shared.id
    }

    /// A clone of this browser handle stripped of page-specific request value
    /// and command counting.
    pub(super) fn detached(&self) -> Self {
        Self::from_shared(Arc::clone(&self.shared))
    }

    /// Weak reference to this browser's shared state.
    pub(super) fn downgrade(&self) -> WeakBrowser {
        WeakBrowser(Arc::downgrade(&self.shared))
    }

    /// Returns this browser handle carrying `request`, whose lease check is
    /// asked before each command it sends.
    pub(super) fn with_request(self, request: RequestValue) -> Self {
        Self {
            shared: self.shared,
            request: Some(request),
            counting: self.counting,
        }
    }

    /// Returns this browser handle with each command also counted on `row`.
    pub(super) fn with_counting(self, row: Row) -> Self {
        Self {
            shared: self.shared,
            request: self.request,
            counting: Some(row),
        }
    }

    /// Sets the headless window identity during connect, before the browser
    /// handle is shared with watchers or pages.
    pub(super) fn set_identity(&mut self, identity: Identity) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser identity is set before the handle is shared")
            .identity = Some(identity);
    }

    /// Sets the reported CDP product string during connect, before the browser
    /// handle is shared with watchers or pages.
    pub(super) fn set_product(&mut self, product: Arc<str>) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser product is set before the handle is shared")
            .product = Some(product);
    }

    /// Sets how this browser delivers Global Privacy Control during connect,
    /// before the browser handle is shared with watchers or pages.
    pub(super) fn set_gpc_delivery(&mut self, gpc_delivery: GpcDelivery) {
        Arc::get_mut(&mut self.shared)
            .expect("invariant: browser GPC delivery is set before the handle is shared")
            .gpc_delivery = gpc_delivery;
    }

    /// Enables Global Privacy Control via `Browser.setGlobalPrivacyControl`,
    /// returning [`GpcDelivery::Native`] when native CDP GPC succeeded and
    /// [`GpcDelivery::PageFallback`] when the browser refused the method as
    /// unsupported ([`Refusal::MethodUnsupported`], e.g. distribution Chromium 156) so
    /// pages apply the header + JS fallback instead of failing browser launch.
    pub(super) async fn enable_gpc_or_fallback(&self) -> Result<GpcDelivery, CallError> {
        let call = self.launching();
        let limit = self.deadlines.command_limit(&call);
        match self
            .try_send_within(
                None,
                &browser::SetGlobalPrivacyControlParams { gpc: true },
                limit,
            )
            .await
        {
            Ok(_) => Ok(GpcDelivery::Native),
            Err(Failure::Refused {
                refusal: Refusal::MethodUnsupported,
                code,
                ..
            }) => {
                tracing::debug!(
                    code,
                    executable = %self.executable,
                    "Browser.setGlobalPrivacyControl unsupported; falling back to Sec-GPC header and navigator.globalPrivacyControl init script"
                );
                Ok(GpcDelivery::PageFallback)
            }
            Err(failure) => Err(self.failed(&call, &failure).await),
        }
    }

    /// Sends `params` on `session` within the deadline of `call`; a failure
    /// raises the code of `call`.
    pub(super) async fn send<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        let limit = self.deadlines.command_limit(call);
        match self.try_send_within(session, params, limit).await {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `params` on `session`, answering the failure itself, for a caller that acts on some failures: the
    /// caller's own deadline bounds it, such as a navigation's, which
    /// leaves out its waits for permits while the browser holds back its
    /// `Page.navigate`, and the connection's end ends it.
    pub(super) async fn try_send<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.try_send_within(session, params, UNBOUNDED).await
    }

    /// Sends `params` on `session` as [`Self::send`] does, without counting
    /// `Fetch` domain setup commands on per-request `C5.*` rows (#1895).
    pub(super) async fn send_browser_setup<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<C::Returns, CallError> {
        let limit = self.deadlines.command_limit(call);
        let result = match self.leased::<C>() {
            Ok(()) => {
                self.counted();
                self.connection
                    .send_browser_setup(session, params, limit)
                    .await
            }
            Err(failure) => Err(failure),
        };
        match result {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `params` on `session`, waiting for its answer at most `limit`,
    /// answering the failure itself. When Chromium refuses a page-session
    /// command with [`Refusal::PageNotActive`] ("Not attached to an active
    /// page") while a navigation's document commits, waits for the navigation
    /// to finish via a round trip into the renderer (`Runtime.getIsolateId`)
    /// and retries up to 5 times (issue #2328).
    pub(super) async fn try_send_within<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        limit: Duration,
    ) -> Result<C::Returns, Failure> {
        self.leased::<C>()?;
        self.counted();
        let started = self.clock.now();
        match self.connection.send(session, params, limit).await {
            Err(
                failure @ Failure::Refused {
                    refusal: Refusal::PageNotActive,
                    ..
                },
            ) => match session {
                Some(target) => {
                    Box::pin(self.retry_when_active(target, params, limit, started, failure)).await
                }
                None => Err(failure),
            },
            outcome => outcome,
        }
    }

    /// Cold retry path for [`Self::try_send_within`]: boxed at the call site
    /// so every `try_send_within` caller's future stays small (`large_futures`).
    pub(super) async fn retry_when_active<C: Command>(
        &self,
        target: &TargetSession,
        params: &C,
        limit: Duration,
        started: tokio::time::Instant,
        initial: Failure,
    ) -> Result<C::Returns, Failure> {
        /// Maximum retries after waiting out a navigation transition.
        const MAX_PAGE_NOT_ACTIVE_RETRIES: usize = 5;

        let remaining = || -> Result<Duration, Failure> {
            if limit == UNBOUNDED {
                return Ok(UNBOUNDED);
            }
            let elapsed = self.clock.now().saturating_duration_since(started);
            let left = limit.saturating_sub(elapsed);
            if left.is_zero() {
                Err(Failure::TimedOut {
                    method: Cow::Borrowed(C::METHOD),
                })
            } else {
                Ok(left)
            }
        };

        let mut last = initial;
        for _ in 0..MAX_PAGE_NOT_ACTIVE_RETRIES {
            if self.closing.is_cancelled() {
                return Err(last);
            }
            self.leased::<C>()?;
            let wait_limit = remaining()?.min(self.deadlines.navigation.duration());
            // DevTools holds back commands routed to the renderer from a
            // navigation's start until the browser finishes making the new
            // document active, so one round trip answers once the page is
            // active again (or fails if the target/renderer really died).
            if let Err(wait_failure) = self
                .connection
                .send(Some(target), &runtime::GetIsolateIdParams {}, wait_limit)
                .await
            {
                match wait_failure {
                    Failure::TimedOut { .. } if limit != UNBOUNDED => {
                        return Err(Failure::TimedOut {
                            method: Cow::Borrowed(C::METHOD),
                        });
                    }
                    Failure::Disconnected
                    | Failure::TimedOut { .. }
                    | Failure::Refused {
                        refusal: Refusal::TargetGone,
                        ..
                    } => return Err(wait_failure),
                    _ => {}
                }
            }
            self.leased::<C>()?;
            let retry_limit = remaining()?;
            match self
                .connection
                .send(Some(target), params, retry_limit)
                .await
            {
                Err(Failure::TimedOut { .. }) if limit != UNBOUNDED => {
                    return Err(Failure::TimedOut {
                        method: Cow::Borrowed(C::METHOD),
                    });
                }
                Err(
                    failure @ Failure::Refused {
                        refusal: Refusal::PageNotActive,
                        ..
                    },
                ) => last = failure,
                outcome => return outcome,
            }
        }
        Err(last)
    }

    /// Queues `params` on `session` in strict wire order without waiting for
    /// its reply, checking the lease and counting the command before awaiting
    /// room in the driver's queue
    /// ([`Connection::start_ordered`](goodfetch_cdp::Connection::start_ordered)).
    pub(super) async fn start<C>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        call: &Call,
    ) -> Result<Started<C::Returns>, CallError>
    where
        C: Command,
        C::Returns: Send + 'static,
    {
        if let Err(failure) = self.leased::<C>() {
            return Err(self.failed(call, &failure).await);
        }
        self.counted();
        let at = self.clock.now();
        let limit = self.deadlines.command_limit(call);
        match self.connection.start_ordered(session, params, limit).await {
            Ok(answer) => Ok(Started { answer, at, limit }),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Awaits a command queued with [`Self::start`], preserving `#2328`'s
    /// [`Refusal::PageNotActive`] retry via [`Self::retry_when_active`] on
    /// page-session commands. Returns `(returned, retried)`.
    pub(super) async fn finish<C>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
        started: Started<C::Returns>,
        call: &Call,
    ) -> Result<(C::Returns, bool), CallError>
    where
        C: Command,
    {
        match started.answer.await {
            Ok(returned) => Ok((returned, false)),
            Err(
                failure @ Failure::Refused {
                    refusal: Refusal::PageNotActive,
                    ..
                },
            ) => match session {
                Some(target) => match Box::pin(self.retry_when_active(
                    target,
                    params,
                    started.limit,
                    started.at,
                    failure,
                ))
                .await
                {
                    Ok(returned) => Ok((returned, true)),
                    Err(retry_failure) => Err(self.failed(call, &retry_failure).await),
                },
                None => Err(self.failed(call, &failure).await),
            },
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `commands` on `session` as one burst
    /// ([`Connection::burst`](goodfetch_cdp::Connection::burst)) within the
    /// deadline of `call`; a failure raises the code of `call`.
    pub(super) async fn burst<C: Command>(
        &self,
        session: Option<&TargetSession>,
        commands: &[C],
        call: &Call,
    ) -> Result<(), CallError> {
        let limit = self.deadlines.command_limit(call);
        match self.try_burst_within(session, commands, limit).await {
            Ok(()) => Ok(()),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends `commands` on `session` as one burst, waiting for its answers
    /// at most `limit`, answering the failure itself. The lease is checked
    /// once, as the burst goes out whole or not at all.
    pub(super) async fn try_burst_within<C: Command>(
        &self,
        session: Option<&TargetSession>,
        commands: &[C],
        limit: Duration,
    ) -> Result<(), Failure> {
        self.leased::<C>()?;
        for _ in commands {
            self.counted();
        }
        self.connection.burst(session, commands, limit).await
    }

    /// Queues `params` on `session` synchronously without waiting for a reply,
    /// for cancel-safe drop cleanup (such as releasing a held pointer button
    /// or key when an action future is dropped mid-dwell). Unleased so an
    /// ended lease or cancellation never leaves browser input stuck down.
    pub(super) fn send_best_effort<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
    ) -> bool {
        let queued = self.connection.send_best_effort(session, params);
        if queued {
            self.counted();
        }
        queued
    }

    /// Sends a raw CDP command `method` with `params` on `session` within the
    /// deadline of `call`, checking the page's in-memory lease before sending
    /// (ADR 0085, ADR 0140, ticket #751).
    pub(super) async fn send_raw(
        &self,
        session: Option<&TargetSession>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let limit = self.deadlines.command_limit(call);
        let method: Cow<'static, str> = Cow::Owned(method);
        let result = match self.leased_method(method.clone()) {
            Ok(()) => {
                self.counted();
                self.connection
                    .send_raw(method, session, params, limit)
                    .await
            }
            Err(failure) => Err(failure),
        };
        match result {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Sends a raw CDP command `method` with `params` on `session` without
    /// checking the page's in-memory lease, for engine-owned teardown cleanup
    /// after an attempt's lease ends (ADR 0089).
    pub(super) async fn send_raw_unleased(
        &self,
        session: Option<&TargetSession>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let limit = self.deadlines.command_limit(call);
        self.counted();
        match self
            .connection
            .send_raw(Cow::Owned(method), session, params, limit)
            .await
        {
            Ok(returned) => Ok(returned),
            Err(failure) => Err(self.failed(call, &failure).await),
        }
    }

    /// Withholds the command `C` once the page's work item's lease ended.
    pub(super) fn leased<C: Command>(&self) -> Result<(), Failure> {
        self.leased_method(Cow::Borrowed(C::METHOD))
    }

    /// Withholds `method` once the page's work item's lease ended.
    pub(super) fn leased_method(&self, method: Cow<'static, str>) -> Result<(), Failure> {
        match self.request.as_ref().and_then(RequestValue::lease) {
            Some(lease) if lease.check().is_err() => Err(Failure::Withheld { method }),
            _ => Ok(()),
        }
    }

    /// Sends `params` on `session` whatever the lease, as the engine closes
    /// a page of its own.
    pub(super) async fn send_unleased<C: Command>(
        &self,
        session: Option<&TargetSession>,
        params: &C,
    ) -> Result<C::Returns, Failure> {
        self.counted();
        self.connection
            .send(session, params, self.deadlines.navigation.duration())
            .await
    }

    /// Counts one command it sends on the row it counts its commands on,
    /// and on C7's while a page opens (ADR 0140).
    pub(super) fn counted(&self) {
        if let Some(row) = self.counting {
            self.work.count(row);
        }
        if OPENING.try_with(|&opening| opening).unwrap_or(false) {
            self.work.count(Row::PageOpeningCommands);
        }
        if STEALTH_SETUP.try_with(|&setup| setup).unwrap_or(false) {
            self.work.count(Row::StealthSetupCommands);
        }
        if RELEASING.try_with(|()| ()).is_ok() {
            self.work.count(Row::PageReleaseCommands);
        }
        if HOP.try_with(|()| ()).is_ok() {
            self.work.count(Row::HopCommands);
        }
    }

    /// The Error code `failure` raises from `call`, naming how the browser
    /// ended when it was lost; a command the lease check withheld raises
    /// the error that check gives, the Product's own (ADR 0087).
    pub(super) async fn failed(&self, call: &Call, failure: &Failure) -> CallError {
        if let Failure::Withheld { method } = failure
            && let Some(lease) = self.request.as_ref().and_then(RequestValue::lease)
        {
            let ended = lease.check().err().unwrap_or(LeaseEnded::Released);
            return lease.withheld(ended, method);
        }
        let mut exit = self.exit.clone();
        let ended = if *failure == Failure::Disconnected {
            tokio::time::timeout(
                self.deadlines.close.duration(),
                exit.wait_for(Option::is_some),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|ended| ended.clone())
        } else {
            None
        };
        call_error(call, failure, ended, self.deadlines.of_call(call))
    }

    /// The call of opening a page in the browser, once it came up.
    pub(super) fn opening(&self) -> Call {
        Call::OpenPage {
            executable: self.executable.clone(),
        }
    }

    /// The call of bringing the browser up, whose every failure is the
    /// launch's.
    pub(super) fn launching(&self) -> Call {
        Call::Launch {
            executable: self.executable.clone(),
        }
    }

    /// Builds the `Emulation.setUserAgentOverride` params carrying the
    /// headless window identity (when present) and `browser.locale` as
    /// `acceptLanguage`. On headful Chromium (`identity: None`), returns an
    /// empty `userAgent` (leaving Chromium's UA intact) whenever `locale` is
    /// set or `force_all` restores after a Lent page's attach ends.
    pub(super) fn identity_locale_command(
        &self,
        emulation: &SessionEmulation,
        force_all: bool,
    ) -> Option<cdp_emulation::SetUserAgentOverrideParams> {
        if let Some(identity) = &self.identity {
            return Some(identity.command(emulation.locale.as_deref()));
        }
        if !emulation.is_borrowed() && (force_all || emulation.locale.is_some()) {
            return Some(cdp_emulation::SetUserAgentOverrideParams {
                user_agent: String::new(),
                accept_language: emulation.locale.clone(),
                platform: None,
                user_agent_metadata: None,
            });
        }
        None
    }

    /// Sends `Emulation.setUserAgentOverride` carrying the headless window
    /// identity (when present) and `browser.locale` as `acceptLanguage`.
    pub(super) async fn apply_identity_locale(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<(), CallError> {
        if let Some(params) = self.identity_locale_command(emulation, force_all) {
            return self.send(Some(session), &params, call).await.map(drop);
        }
        Ok(())
    }

    /// Starts the planned emulation commands for `emulation` on page target
    /// `session` in order so they pipeline onto the wire during page opening.
    pub(super) async fn start_emulation(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<Vec<EmulationAnswer>, CallError> {
        let mut answers = Vec::new();
        for command in super::emulation::page_commands(emulation, force_all) {
            let answer = match command {
                super::emulation::PageCommand::SetDeviceMetricsOverride(params) => {
                    let started = self.start(Some(session), &*params, call).await?;
                    EmulationAnswer::SetDeviceMetricsOverride(params, started)
                }
                super::emulation::PageCommand::ClearDeviceMetricsOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::ClearDeviceMetricsOverride(params, started)
                }
                super::emulation::PageCommand::SetTouchEmulationEnabled(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetTouchEmulationEnabled(params, started)
                }
                super::emulation::PageCommand::SetEmulatedMedia(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetEmulatedMedia(params, started)
                }
                super::emulation::PageCommand::SetScriptExecutionDisabled(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetScriptExecutionDisabled(params, started)
                }
                super::emulation::PageCommand::SetLocaleOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetLocaleOverride(params, started)
                }
                super::emulation::PageCommand::SetTimezoneOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetTimezoneOverride(params, started)
                }
                super::emulation::PageCommand::SetGeolocationOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::SetGeolocationOverride(params, started)
                }
                super::emulation::PageCommand::ClearGeolocationOverride(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::ClearGeolocationOverride(params, started)
                }
                super::emulation::PageCommand::EmulateNetworkConditions(params) => {
                    let started = self.start(Some(session), &params, call).await?;
                    EmulationAnswer::EmulateNetworkConditions(params, started)
                }
            };
            answers.push(answer);
        }
        Ok(answers)
    }

    /// Awaits pipelined emulation answers in the order they were started,
    /// retrying any command refused with [`Refusal::PageNotActive`] (#2328).
    pub(super) async fn finish_emulation(
        &self,
        session: &TargetSession,
        answers: Vec<EmulationAnswer>,
        call: &Call,
    ) -> Result<(), CallError> {
        for answer in answers {
            match answer {
                EmulationAnswer::SetDeviceMetricsOverride(params, ans) => {
                    self.finish(Some(session), &*params, ans, call).await?;
                }
                EmulationAnswer::ClearDeviceMetricsOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetTouchEmulationEnabled(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetEmulatedMedia(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetScriptExecutionDisabled(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetLocaleOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetTimezoneOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::SetGeolocationOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::ClearGeolocationOverride(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
                EmulationAnswer::EmulateNetworkConditions(params, ans) => {
                    self.finish(Some(session), &params, ans, call).await?;
                }
            }
        }
        Ok(())
    }

    /// Sends the planned emulation commands for `emulation` on page target
    /// `session`. Sends zero commands for Borrowed sessions and headful
    /// `viewport: null` sessions with default scale and desktop mode when
    /// `force_all` is `false`.
    pub(super) async fn apply_emulation(
        &self,
        session: &TargetSession,
        emulation: &SessionEmulation,
        call: &Call,
        force_all: bool,
    ) -> Result<(), CallError> {
        for command in super::emulation::page_commands(emulation, force_all) {
            match command {
                super::emulation::PageCommand::SetDeviceMetricsOverride(params) => {
                    self.send(Some(session), &*params, call).await?;
                }
                super::emulation::PageCommand::ClearDeviceMetricsOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetTouchEmulationEnabled(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetEmulatedMedia(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetScriptExecutionDisabled(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetLocaleOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetTimezoneOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::SetGeolocationOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::ClearGeolocationOverride(params) => {
                    self.send(Some(session), &params, call).await?;
                }
                super::emulation::PageCommand::EmulateNetworkConditions(params) => {
                    self.send(Some(session), &params, call).await?;
                }
            }
        }
        Ok(())
    }

    /// Grants `emulation.permissions` on `context` (`Browser.grantPermissions`).
    /// Sends zero commands when the Session is borrowed or declares none.
    pub(super) async fn grant_permissions(
        &self,
        context: &browser::BrowserContextID,
        emulation: &SessionEmulation,
        call: &Call,
    ) -> Result<(), CallError> {
        if let Some(params) = super::emulation::grant_permissions_command(context, emulation) {
            self.send(None, &params, call).await?;
        }
        Ok(())
    }

    /// Enables download events without saving files on `chrome-headless-shell`
    /// (`Browser.setDownloadBehavior(deny, eventsEnabled: true)`), which
    /// otherwise suppresses `Page.downloadWillBegin` on PDF navigations (#3298).
    pub(super) async fn enable_shell_download_events(
        &self,
        context_id: Option<browser::BrowserContextID>,
        call: &Call,
    ) -> Result<(), CallError> {
        self.send(
            None,
            &browser::SetDownloadBehaviorParams {
                behavior: browser::SetDownloadBehaviorBehavior::Deny,
                browser_context_id: context_id,
                download_path: None,
                events_enabled: Some(true),
            },
            call,
        )
        .await
        .map(drop)
    }

    /// Resets any permission overrides an attached library may have changed
    /// on `context`, then re-grants `emulation.permissions`.
    pub(super) async fn reset_and_grant_permissions(
        &self,
        context: &browser::BrowserContextID,
        emulation: &SessionEmulation,
        call: &Call,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        self.send(
            None,
            &browser::ResetPermissionsParams {
                browser_context_id: Some(context.clone()),
            },
            call,
        )
        .await?;
        self.grant_permissions(context, emulation, call).await
    }
}
