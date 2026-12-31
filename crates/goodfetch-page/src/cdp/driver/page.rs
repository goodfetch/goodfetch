//! [`PageDriver`] accessors, navigation guards, raw CDP forwarding, relay
//! auth priming, and page value/reader state (ADR 0089, ADR 0129).

use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::Subscription;
use goodfetch_cdp::generated::{fetch, network, page, target};
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use tokio::sync::watch;

use super::page_reader::{ClosedShadowDecision, ClosedShadowKey, ClosedShadowResync, SyncMode};
use super::permit_waits::PermitWaits;
use super::{
    ActiveNavigation, Browser, BrowserOwnership, OPENING, PageDriver, RequestValue,
    WaitingNavigations,
};
use crate::cdp::{FrameId, TargetId};
use crate::egress_relay::EgressRelay;
use crate::emulation::SessionEmulation;
use crate::errors::Call;
use crate::page_value::{self, PageValue};
use crate::proxy::{ProxyPermit, SessionProxy};

/// A navigation's deadline and the active (non-excluded) time already spent
/// against it (#4914).
#[derive(Clone)]
pub(crate) struct RemainingDeadline {
    pub(crate) deadline: Deadline,
    pub(crate) spent: Duration,
}

impl RemainingDeadline {
    /// Time left before the deadline expires.
    pub(crate) fn left(&self) -> Duration {
        self.deadline.duration().saturating_sub(self.spent)
    }
}

/// Watches the originating navigation on a [`PageDriver`], resolving once its
/// specific waiting navigation call ends (cancelled, timed out, or dropped) or
/// a superseding navigation starts (#4914).
#[derive(Clone)]
pub(crate) struct NavigationGuard {
    /// Token and deadline snapshot of the `NavigationCall` active when this
    /// guard was captured (`None` for non-`page.goto` navigations such as
    /// clicks or script-initiated loads).
    pub(super) captured: Option<(u64, ActiveNavigation)>,
    pub(super) started_at: u64,
    pub(super) navigating: watch::Receiver<WaitingNavigations>,
    pub(super) started: watch::Receiver<u64>,
}

impl NavigationGuard {
    /// Whether a navigation call was waiting when this guard was created.
    pub(crate) fn was_waiting(&self) -> bool {
        self.captured.is_some()
    }

    /// Whether the originating navigation has already ended or been superseded.
    pub(crate) fn has_ended(&self) -> bool {
        let call_ended = self.captured.as_ref().is_some_and(|(token, _)| {
            !self
                .navigating
                .borrow()
                .stack
                .iter()
                .any(|(id, _)| *id == *token)
        });
        call_ended || *self.started.borrow() > self.started_at
    }

    /// Resolves once the originating navigation ends or is superseded.
    pub(crate) async fn ended(&mut self) {
        let watch_call = self.captured.is_some();
        loop {
            let call_ended = self.captured.as_ref().is_some_and(|(token, _)| {
                !self
                    .navigating
                    .borrow_and_update()
                    .stack
                    .iter()
                    .any(|(id, _)| *id == *token)
            });
            if call_ended || *self.started.borrow_and_update() > self.started_at {
                return;
            }
            tokio::select! {
                changed = self.navigating.changed(), if watch_call => {
                    if changed.is_err() {
                        return;
                    }
                }
                changed = self.started.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// A navigation call waiting on its page, counted until dropped.
pub(crate) struct NavigationCall<'page> {
    navigating: &'page watch::Sender<WaitingNavigations>,
    token: u64,
}

/// Marks a page as readable by external code (an open CDP session or a Lent
/// page) until dropped (ADR 0092, ticket #733).
pub(crate) struct OtherCodeGuard {
    counter: Arc<watch::Sender<usize>>,
}

impl Drop for OtherCodeGuard {
    fn drop(&mut self) {
        self.counter.send_modify(|n| *n = n.saturating_sub(1));
    }
}

impl<'page> NavigationCall<'page> {
    pub(super) fn start(
        navigating: &'page watch::Sender<WaitingNavigations>,
        active: ActiveNavigation,
    ) -> Self {
        let mut token = 0;
        navigating.send_modify(|state| {
            state.count += 1;
            token = state.next_token;
            state.next_token = state.next_token.wrapping_add(1);
            state.stack.push((token, active));
        });
        Self { navigating, token }
    }
}

impl Drop for NavigationCall<'_> {
    fn drop(&mut self) {
        let token = self.token;
        self.navigating.send_modify(|state| {
            state.count = state.count.saturating_sub(1);
            if let Some(pos) = state.stack.iter().rposition(|(t, _)| *t == token) {
                state.stack.remove(pos);
            }
        });
    }
}

/// Raw CDP event subscription returned by [`PageDriver::subscribe_raw_cdp`].
pub(crate) type RawCdpSubscription = Subscription;

/// Which CDP session a raw command or event subscription addresses.
#[derive(Clone, Copy, Debug)]
pub(crate) enum RawCdpTarget<'a> {
    /// This page's own target session.
    Page,
    /// The browser connection itself (no session ID).
    Browser,
    /// A specific CDP session ID (such as a Lent page client session).
    Session(&'a str),
}

/// Access and browser-context metadata of a [`PageDriver`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct PageAccessInfo<'a> {
    /// Whether this page's browser is a Borrowed browser (not launched by the
    /// engine).
    pub(crate) borrowed: bool,
    /// Whether other code may read this page or its browser: a Borrowed
    /// browser, a page with an open CDP session, or a Lent page while a
    /// library is attached (ADR 0092, ticket #733).
    pub(crate) other_code_may_read: bool,
    /// The browser context ID of this page's Session.
    pub(crate) browser_context_id: &'a str,
}

impl PageDriver {
    /// The page's main frame.
    pub(crate) fn main_frame(&self) -> &FrameId {
        &self.frame
    }

    /// The page's target, by which a popup names it as its opener.
    pub(crate) fn target(&self) -> TargetId {
        TargetId(self.frame.clone())
    }

    /// What its browser reports as its product, such as
    /// `HeadlessChrome/131.0.6778.85`.
    pub(crate) fn browser_product(&self) -> Option<&str> {
        self.browser.product.as_deref()
    }

    /// Its Session's proxy, if it has one.
    pub(crate) fn proxy(&self) -> Option<&SessionProxy> {
        self.egress.proxy.as_deref()
    }

    /// Its Session's egress relay, if it has one.
    pub(crate) fn relay(&self) -> Option<&EgressRelay> {
        self.egress.relay.as_deref()
    }

    /// Access and browser-context metadata of this page.
    pub(crate) fn access_info(&self) -> PageAccessInfo<'_> {
        PageAccessInfo {
            borrowed: !self.browser.launched,
            other_code_may_read: self.browser.ownership == BrowserOwnership::Shared
                || *self.other_code.borrow() > 0,
            browser_context_id: &self.context,
        }
    }

    /// Marks this page as readable by other code until the returned guard is
    /// dropped (for an open CDP session or a Lent page).
    pub(crate) fn attach_other_code(&self) -> OtherCodeGuard {
        self.other_code.send_modify(|n| *n += 1);
        OtherCodeGuard {
            counter: Arc::clone(&self.other_code),
        }
    }

    /// Resolves `target` into an optional CDP target session ID.
    fn resolve_raw_target(&self, target: RawCdpTarget<'_>) -> Option<TargetSession> {
        match target {
            RawCdpTarget::Page => Some(self.session.clone()),
            RawCdpTarget::Browser => None,
            RawCdpTarget::Session(id) => Some(TargetSession(id.to_owned())),
        }
    }

    /// Sends a raw CDP command on `target` through `goodfetch-cdp`'s single
    /// browser connection (`send_raw`), without acquiring the page's gesture
    /// turn or opening a second socket/pipe to the browser (ADRs 0085, 0089,
    /// 0140; tickets #749, #751).
    pub(crate) async fn send_raw_cdp(
        &self,
        target: RawCdpTarget<'_>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let session = self.resolve_raw_target(target);
        self.browser
            .send_raw(session.as_ref(), method, params, call)
            .await
    }

    /// Sends a raw CDP command on `target` without checking the page's
    /// in-memory lease, for engine-owned teardown cleanup after an attempt's
    /// lease ends (ADR 0089).
    pub(crate) async fn send_raw_cdp_unleased(
        &self,
        target: RawCdpTarget<'_>,
        method: String,
        params: serde_json::Value,
        call: &Call,
    ) -> Result<serde_json::Value, CallError> {
        let session = self.resolve_raw_target(target);
        self.browser
            .send_raw_unleased(session.as_ref(), method, params, call)
            .await
    }

    /// Attaches a Lent page client's CDP session to `target_id` with
    /// `flatten: true`, registering the session with `Popups` so the engine's
    /// popup watcher does not detach it (ADR 0089; ticket #750).
    pub(crate) async fn attach_lent_target(
        &self,
        target_id: &str,
        call: &Call,
    ) -> Result<String, CallError> {
        self.browser
            .attach_own(&target_id.to_owned(), call)
            .await
            .map(|session| session.0)
    }

    /// Subscribes to raw CDP events on `target` over `goodfetch-cdp`'s
    /// connection (ADR 0089, ticket #749).
    pub(crate) fn subscribe_raw_cdp(&self, target: RawCdpTarget<'_>) -> RawCdpSubscription {
        let session = self.resolve_raw_target(target);
        self.browser.connection.subscribe(session.as_ref())
    }

    /// Re-applies shared browser-context settings (permissions) for this
    /// page's Session after a Lent page's attach ends (ADRs 0083 and 0089;
    /// #4786).
    pub(crate) async fn reapply_shared_after_attach(
        &self,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        let call = self.browser.opening();
        self.browser
            .reset_and_grant_permissions(&self.context, emulation, &call)
            .await
    }

    /// Re-applies Page-local settings (identity locale, device emulation,
    /// network throttling) to this page target after a Lent page's attach ends
    /// (ADRs 0083 and 0089; #4786).
    pub(crate) async fn reapply_page_local_after_attach(
        &self,
        emulation: &SessionEmulation,
    ) -> Result<(), CallError> {
        if emulation.is_borrowed() {
            return Ok(());
        }
        let call = self.browser.opening();
        self.browser
            .apply_identity_locale(&self.session, emulation, &call, true)
            .await?;
        self.browser
            .apply_emulation(&self.session, emulation, &call, true)
            .await
    }

    /// Whether the browser asks the engine for authentication credentials:
    /// its Session's egress relay's, an HTTP or HTTPS proxy's, or the
    /// Session's domain-bound `session.http_credentials`.
    pub(crate) fn answers_authentication(&self) -> bool {
        self.relay().is_some()
            || self
                .proxy()
                .is_some_and(SessionProxy::answers_authentication)
            || self.egress.http_credentials.is_some()
    }

    /// Supplies this Session's egress relay credentials once in its browser
    /// context via a hidden priming page so clean pages can skip
    /// `Fetch.enable` without meeting a 407 challenge (ADR 0140, #1895, #2337).
    ///
    /// # Errors
    ///
    /// The code of opening a page if the browser rejects the priming page.
    pub(crate) async fn prime_relay_auth(&self) -> Result<(), CallError> {
        let Some(relay) = self.relay() else {
            return Ok(());
        };
        let endpoint = relay.endpoint();
        let (username, password) = (endpoint.username.to_owned(), endpoint.password.to_owned());
        relay
            .ensure_auth_primed(|| {
                OPENING.scope(false, async move {
                    let browser = &self.browser;
                    let opening = browser.opening();
                    browser.work.count(Row::RelayAuthPages);
                    let created = browser
                        .send(
                            None,
                            &target::CreateTargetParams {
                                url: "about:blank".to_owned(),
                                browser_context_id: (!browser.default_context)
                                    .then(|| self.context.clone()),
                                left: None,
                                top: None,
                                width: None,
                                height: None,
                                window_state: None,
                                enable_begin_frame_control: None,
                                new_window: None,
                                background: Some(true),
                                for_tab: None,
                                hidden: Some(true),
                                focus: None,
                            },
                            &opening,
                        )
                        .await?;
                    let target_id = created.target_id;
                    if !browser.default_context {
                        browser.state.hidden.opened(&self.context, &target_id);
                    }
                    let primed = self
                        .run_relay_auth_probe(&target_id, &username, &password, &opening)
                        .await;
                    if !browser.default_context {
                        browser.state.hidden.closed(&self.context, &target_id);
                    }
                    let _ = browser
                        .send_unleased(None, &target::CloseTargetParams { target_id })
                        .await;
                    primed
                })
            })
            .await
    }

    /// Runs the one-request relay authentication handshake on the hidden target
    /// `target_id` so the browser context caches the relay's credentials.
    async fn run_relay_auth_probe(
        &self,
        target_id: &target::TargetID,
        username: &str,
        password: &str,
        opening: &Call,
    ) -> Result<(), CallError> {
        let browser = &self.browser;
        let session = browser.attach_own(target_id, opening).await?;
        let _priming = browser.connection.mark_auth_priming(&session);
        let mut events = browser.connection.subscribe(Some(&session));
        browser
            .send(Some(&session), &page::EnableParams::default(), opening)
            .await?;
        browser
            .send(
                Some(&session),
                &fetch::EnableParams {
                    patterns: Some(vec![fetch::RequestPattern {
                        url_pattern: None,
                        resource_type: Some(network::ResourceType::Document),
                        request_stage: Some(fetch::RequestStage::Request),
                    }]),
                    handle_auth_requests: Some(true),
                },
                opening,
            )
            .await?;
        let deadline = browser.deadlines.navigation.duration();
        let navigate = async {
            let navigated = browser
                .send(
                    Some(&session),
                    &page::NavigateParams {
                        url: crate::egress_relay::serve::AUTH_PROBE_URL.to_owned(),
                        referrer: None,
                        transition_type: None,
                        frame_id: None,
                        referrer_policy: None,
                    },
                    opening,
                )
                .await?;
            if let Some(error_text) = navigated.error_text {
                return Err(CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!("relay auth priming navigation failed: {error_text}"),
                ));
            }
            Ok(())
        };
        let probe = Self::handle_relay_auth_probe_events(
            browser,
            &session,
            &mut events,
            username,
            password,
            opening,
        );
        let ((), ()) = tokio::time::timeout(deadline, async { tokio::try_join!(navigate, probe) })
            .await
            .map_err(|_| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    "relay auth priming timed out waiting for authentication",
                )
            })??;
        Ok(())
    }

    /// Drives the `Fetch` pause/auth events of [`Self::run_relay_auth_probe`]
    /// until credentials are provided and the probe navigation stops loading.
    async fn handle_relay_auth_probe_events(
        browser: &Browser,
        session: &TargetSession,
        events: &mut Subscription,
        username: &str,
        password: &str,
        opening: &Call,
    ) -> Result<(), CallError> {
        let mut auth_answered = false;
        while let Some(event) = events.next().await {
            if let Some(paused) = event.read::<fetch::RequestPausedEvent>() {
                browser
                    .send(
                        Some(session),
                        &fetch::ContinueRequestParams {
                            request_id: paused.request_id,
                            url: None,
                            method: None,
                            post_data: None,
                            headers: None,
                            intercept_response: None,
                        },
                        opening,
                    )
                    .await?;
            } else if let Some(required) = event.read::<fetch::AuthRequiredEvent>() {
                browser
                    .send(
                        Some(session),
                        &fetch::ContinueWithAuthParams {
                            request_id: required.request_id,
                            auth_challenge_response: fetch::AuthChallengeResponse {
                                response: fetch::AuthChallengeResponseResponse::ProvideCredentials,
                                username: Some(username.to_owned()),
                                password: Some(password.to_owned()),
                            },
                        },
                        opening,
                    )
                    .await?;
                auth_answered = true;
            } else if auth_answered
                && (event.read::<page::LoadEventFiredEvent>().is_some()
                    || event.read::<page::FrameStoppedLoadingEvent>().is_some())
            {
                return Ok(());
            }
        }
        Err(CallError::protocol(
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
            "relay auth priming event stream ended before authentication completed",
        ))
    }

    /// The credentials the engine answers the browser's proxy's 407 with:
    /// the egress relay's own when the Session has one, which sends the
    /// upstream proxy's itself, else its proxy's, if it has any.
    pub(crate) fn proxy_credentials(&self) -> Option<(&str, &str)> {
        if let Some(relay) = self.relay() {
            let endpoint = relay.endpoint();
            return Some((endpoint.username, endpoint.password));
        }
        self.proxy()?.credentials().map(|(username, password)| {
            (
                username,
                password.map_or("", |password| {
                    secrecy::ExposeSecret::expose_secret(password)
                }),
            )
        })
    }

    /// The page carrying `value`, its Run reading time from `clock`: its
    /// commands from now on ask its lease check first, and its navigations'
    /// deadlines leave out its waits for its gate's permits and for its
    /// Session's proxy's.
    pub(crate) fn with_value(self, value: PageValue, clock: Clock) -> Self {
        self.carrying(RequestValue::new(value), clock)
    }

    /// The page carrying `carried`, another page's value, which it follows
    /// as that page's request part is replaced; its Run reads time from
    /// `clock`, as [`Self::with_value`] says.
    pub(crate) fn carrying(mut self, carried: RequestValue, clock: Clock) -> Self {
        self.browser = self.browser.with_request(carried.clone());
        // Whether or not the value now has a gate: a later request part's
        // value, which every handle follows, may have one.
        let shared = Arc::make_mut(&mut self.shared);
        shared.waits = Some(PermitWaits::new(clock));
        shared.value = carried;
        self
    }

    /// Attaches the Run's [`goodfetch_engine::runs::Progress`] to this page's
    /// waits so active Human pauses suspend enclosing navigation and request
    /// deadlines (ADRs 0080 and 0092).
    pub(crate) fn with_progress(
        mut self,
        progress: goodfetch_engine::runs::Progress,
        clock: Clock,
    ) -> Self {
        Arc::make_mut(&mut self.shared).waits =
            Some(PermitWaits::with_progress(clock, Some(progress)));
        self
    }

    /// Shares `other`'s [`PermitWaits`] so permit waits on a hidden verification
    /// page also suspend the originating page's navigation deadline (ADR 0093,
    /// #4914).
    pub(crate) fn share_waits_of(&mut self, other: &Self) {
        if let Some(waits) = &other.waits {
            Arc::make_mut(&mut self.shared).waits = Some(Arc::clone(waits));
        }
    }

    /// Refuses an operation whose page value's lease has ended, before any
    /// further command leaves for it (ADR 0087, #4914).
    pub(crate) fn check_lease(&self, method: &str) -> Result<(), CallError> {
        match self.value().lease() {
            Some(lease) => lease.check().map_err(|ended| lease.withheld(ended, method)),
            None => Ok(()),
        }
    }

    /// What the page carries for Foxhound for the request it serves now.
    pub(crate) fn value(&self) -> Arc<PageValue> {
        self.value.now()
    }

    /// Replaces its value with `value`, its next request's, as its request
    /// part is replaced (ADR 0146): every handle of the page carries it,
    /// its commands from now on asking `value`'s lease check. Its permit
    /// waits stay the page's.
    pub(crate) fn replace_value(&self, value: PageValue) {
        self.value.0.send_replace(Arc::new(value));
    }

    /// The page reading its documents through `reader`, when one is
    /// registered.
    pub(crate) fn with_reader(self, reader: Option<page_value::Reader>) -> Self {
        self.reader.send_replace(reader);
        self
    }

    /// Replaces the document reader registered on the page (shared across all
    /// driver clones, including interception's reader task, ADR 0143).
    pub(crate) fn replace_reader(&self, reader: Option<page_value::Reader>) {
        self.reader.send_replace(reader);
    }

    /// The document reader registered on the page, if any.
    pub(crate) fn reader(&self) -> Option<page_value::Reader> {
        self.reader.borrow().clone()
    }

    /// Whether the page's target or its browser connection has already ended.
    pub(crate) fn is_lost(&self) -> bool {
        self.browser.connection.is_closed() || self.page_reader.is_ended()
    }

    /// Asks the page's navigation gate to admit `navigation`, answering its
    /// permit; none from a page with no gate, which admits everything. The
    /// wait counts against no deadline of the page, and the page's lease
    /// check holds the lease through it (ADR 0093).
    ///
    /// # Errors
    ///
    /// The gate's refusal.
    pub(crate) async fn admit(
        &self,
        navigation: &page_value::Navigation,
    ) -> Result<Option<page_value::Permit>, page_value::Refusal> {
        let value = self.value();
        let Some(gate) = value.gate() else {
            return Ok(None);
        };
        let waiting = self.waits.as_ref().map(PermitWaits::begin);
        let holding = value
            .lease()
            .map(|lease| lease.permit_wait(&navigation.url));
        let admitted = gate.admit(navigation).await;
        drop((holding, waiting));
        admitted.map(Some)
    }

    /// Tells the page's navigation gate that a request to `url` it
    /// admitted left the browser ([`page_value::NavigationGate::sending`]);
    /// nothing on a page with no gate.
    pub(crate) async fn sent(&self, url: &str) {
        if let Some(gate) = self.value().gate() {
            gate.sending(url).await;
        }
    }

    /// Tells the page's navigation gate that a request to `url` it
    /// admitted answered `latency` after it was sent
    /// ([`page_value::NavigationGate::answered`]); nothing on a page with no
    /// gate.
    pub(crate) async fn answered(&self, url: &str, latency: Duration) {
        if let Some(gate) = self.value().gate() {
            gate.answered(url, latency).await;
        }
    }

    /// The Run's clock attached to this page when carrying a value.
    pub(crate) fn clock(&self) -> Option<Clock> {
        self.waits.as_ref().map(|waits| waits.clock())
    }

    /// The page's injected clock (the Run's clock when carrying a value, or
    /// its browser's injected clock otherwise).
    pub(crate) fn run_clock(&self) -> Clock {
        self.waits
            .as_ref()
            .map_or_else(|| self.browser.clock, |waits| waits.clock())
    }

    /// Checks this page's per-page closed author shadow-root cache for
    /// `(target, context)`, registering child `target` with [`PageReader`] first
    /// so DOM/frame/detach events invalidate entries immediately.
    pub(crate) fn check_closed_shadow(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        mode: SyncMode,
    ) -> ClosedShadowDecision {
        if let Some(session) = target {
            self.page_reader.watch_session(session);
        }
        let key = ClosedShadowKey {
            session: target.map_or_else(|| self.session.0.clone(), |s| s.0.clone()),
            context,
        };
        self.page_reader
            .closed_shadow()
            .check(&key, mode, self.run_clock().now())
    }

    /// Records the registered `(host_backend_id, root_backend_id)` pairs into
    /// this page's closed author shadow-root cache unless invalidated in flight.
    pub(crate) fn record_closed_shadow(
        &self,
        target: Option<&TargetSession>,
        context: i64,
        pairs: std::collections::BTreeSet<(i64, i64)>,
        resync: &ClosedShadowResync,
    ) {
        let key = ClosedShadowKey {
            session: target.map_or_else(|| self.session.0.clone(), |s| s.0.clone()),
            context,
        };
        self.page_reader
            .closed_shadow()
            .record(key, pairs, resync, self.run_clock().now());
    }

    /// A mandatory Permit for one hop of a navigation through its Session's
    /// proxy, once the proxy's limits admit it (ADRs 0053 and 0088); `Ok(None)`
    /// only on a page without a proxy, and for a hop to `url` that
    /// `proxy.bypass` sends around the proxy. The wait counts against no
    /// deadline of the page, and its lease check holds the lease through it.
    ///
    /// # Errors
    ///
    /// `run_state_unavailable` ("withheld unsent") when the proxy Politeness
    /// store failed to open or cannot grant a Permit, or cancellation if the
    /// Session or Run ended while waiting.
    pub(crate) async fn proxy_permit(&self, url: &str) -> Result<Option<ProxyPermit>, CallError> {
        let Some(proxy) = self
            .egress
            .proxy
            .as_deref()
            .filter(|proxy| !proxy.bypasses(url))
        else {
            return Ok(None);
        };
        let waiting = self.waits.as_ref().map(PermitWaits::begin);
        let holding = self.value().lease().map(|lease| lease.permit_wait(url));
        let permit = proxy.permit().await;
        drop((holding, waiting));
        permit.map(Some)
    }
}
