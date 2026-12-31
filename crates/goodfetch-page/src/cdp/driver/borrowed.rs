//! Borrowed external CDP browser lifecycle (`cdp_url` / `run.borrow`;
//! ADR 0060, ADR 0115).

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::generated::{browser, target};
use goodfetch_cdp::{Connection, Failure};
use goodfetch_engine::CallError;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use goodfetch_protocol::page::BrowserExit;
use tokio::sync::{OnceCell, watch};
use tokio_util::sync::CancellationToken;

use super::ending::Lost;
use super::{
    Browser, BrowserBuild, BrowserId, BrowserOwnership, BrowserShared, BrowserState, Connect,
    Deadlines, GpcDelivery, wait_for_owner_panic,
};
use crate::browser_run::BrowserRun;
use crate::cdp::borrowed::{self, CdpUrl, ConnectError, ConnectedBorrowed};
use crate::cdp::provider_limits::{PermitOutcome, ProviderLimits, ProviderPermit};
use crate::sync::Mutex as SyncMutex;

/// Where a [`BorrowedBrowser`]'s CDP connection comes from.
pub(crate) enum BorrowedSource {
    /// A `cdp_url` address (ADRs 0056 and 0115), governed by per-provider
    /// Politeness limits (ADRs 0040, 0053, 0088).
    CdpUrl(CdpUrl),
    /// A person's consented running browser (`running_browser`, ADR 0056).
    RunningBrowser(CdpUrl),
    /// A client-relayed browser over `run.borrow()` (ADRs 0056 and 0089).
    Relayed {
        owner: TaskOwner,
        connection: Connection,
        label: String,
    },
    /// An engine-managed local WebSocket CDP server such as `lightpanda serve`
    /// (own context, issue 1653).
    Local(String),
}

enum BorrowedOrigin {
    CdpUrl(CdpUrl),
    RunningBrowser(CdpUrl),
    Relayed {
        connection: Connection,
        label: String,
    },
    Local(String),
}

/// A Borrowed browser reached through its `cdp_url` (ADRs 0056 and 0115),
/// relayed through `run.borrow()` (ADRs 0056 and 0089), or an engine-managed
/// loopback CDP WebSocket server (`lightpanda serve`, issue 1653): the engine
/// holds its own connection, which ends with the Run or borrow.
pub(crate) struct BorrowedBrowser {
    run: Arc<BrowserRun>,
    source: BorrowedOrigin,
    /// The browser's owner, beside its Run's Sessions (ADR 0146): it holds
    /// the engine's connection, the readers of the browser's own events and
    /// every task started for the browser, so its stop ends them all.
    owner: TaskOwner,
    /// Cancelled when [`BorrowedBrowser::stop`],
    /// [`BorrowedBrowser::release_provider_permit`], or [`Drop`] closes this
    /// browser's WebSocket connection, after `Sessions::leave_with` finishes
    /// lent-page teardown and detached closes (matching
    /// [`LocalBrowser::close_browser`], #2181).
    pub(super) close_browser: CancellationToken,
    /// The browser's own state, which its owner holds.
    state: Arc<BrowserState>,
    /// Closed and empty: the engine sees no exit of a browser it did not
    /// launch, so a call that lost its connection waits for none to name
    /// the loss (fix queue 104: each such call waited `timeout.close`).
    exit: watch::Receiver<Option<BrowserExit>>,
    connected: OnceCell<Browser>,
    /// Cloud-browser provider Politeness Permit held for this `cdp_url`
    /// Session's lifetime (ADRs 0040, 0053, 0088; #743).
    pub(super) provider_permit: SyncMutex<Option<ProviderPermit>>,
    /// Canonical `cdp_url:<ws_address>` key set once an `http(s)://` or
    /// `ws(s)://` `cdp_url` connects to a single already-running browser
    /// instance (`/devtools/browser/<id>`), so Sessions enforce
    /// `browser_borrowed` on the reached browser (ADR 0056).
    reached_instance_key: std::sync::OnceLock<String>,
}

impl BorrowedBrowser {
    pub(crate) fn new(run: Arc<BrowserRun>, source: BorrowedSource) -> Self {
        let (owner, close_browser, source) = match source {
            BorrowedSource::CdpUrl(cdp_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::CdpUrl(cdp_url),
            ),
            BorrowedSource::RunningBrowser(cdp_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::RunningBrowser(cdp_url),
            ),
            BorrowedSource::Relayed {
                owner,
                connection,
                label,
            } => {
                let close_browser = owner.child_token();
                (
                    owner,
                    close_browser,
                    BorrowedOrigin::Relayed { connection, label },
                )
            }
            BorrowedSource::Local(ws_url) => (
                run.identity.owner().child(),
                CancellationToken::new(),
                BorrowedOrigin::Local(ws_url),
            ),
        };
        let state = Arc::new(BrowserState::with_tasks(TaskStarter::clone(&owner)));
        let provider_permit = SyncMutex::owned(None, owner.state_owner());
        Self {
            run,
            source,
            owner,
            close_browser,
            state,
            exit: watch::channel(None).1,
            connected: OnceCell::new(),
            provider_permit,
            reached_instance_key: std::sync::OnceLock::new(),
        }
    }

    /// Connects to an engine-managed loopback CDP WebSocket server (such as
    /// `lightpanda serve`, issue 1653).
    pub(crate) fn new_local(run: Arc<BrowserRun>, ws_url: String) -> Self {
        Self::new(run, BorrowedSource::Local(ws_url))
    }

    pub(super) fn is_borrowed(&self) -> bool {
        !matches!(self.source, BorrowedOrigin::Local(_))
    }

    /// Resolves the browser context ID for `target_id` (via `Target.getTargetInfo`)
    /// or the browser's default context (via `Target.getBrowserContexts`),
    /// returning `(context_id, is_default_context)`.
    pub(crate) async fn resolve_context(
        &self,
        target_id: Option<&str>,
    ) -> Result<(String, bool), CallError> {
        let browser = self.connect().await?;
        let opening = browser.opening();
        let contexts = browser
            .send(None, &target::GetBrowserContextsParams {}, &opening)
            .await?;
        let default_ctx = contexts.default_browser_context_id.unwrap_or_default();
        if let Some(target_id) = target_id {
            let info = browser
                .send(
                    None,
                    &target::GetTargetInfoParams {
                        target_id: Some(target_id.to_owned()),
                    },
                    &opening,
                )
                .await?;
            if let Some(ctx) = info.target_info.browser_context_id
                && !ctx.is_empty()
            {
                let is_default = ctx == default_ctx;
                return Ok((ctx, is_default));
            }
        }
        if default_ctx.is_empty() {
            return Err(CallError::new(
                &goodfetch_protocol::page::BROWSER_LAUNCH_FAILED,
                "the Borrowed browser names no default browser context",
                &goodfetch_protocol::page::BrowserLaunchFailedDetails {
                    executable: browser.executable.clone(),
                    exit: None,
                },
            ));
        }
        Ok((default_ctx, true))
    }

    /// The starting side of the browser's owner, whose tasks end with it.
    pub(crate) fn tasks(&self) -> &TaskStarter {
        &self.owner
    }

    pub(super) fn has_panicked(&self) -> bool {
        self.owner.has_panicked()
    }

    pub(super) fn treat_as_crashed(&self) {
        self.state.panicked.cancel();
    }

    pub(super) async fn wait_for_panic(
        &self,
        stopping: CancellationToken,
    ) -> Option<Option<String>> {
        wait_for_owner_panic(&self.owner, stopping).await
    }

    /// Closes the engine's connection for single-Session `cdp_url` browsers and
    /// then releases any held cloud-browser provider Politeness Permit
    /// synchronously (called when a `cdp_url` Session closes so waiting Runs
    /// wake only after the WebSocket close finishes and cannot race the
    /// provider's concurrent-session cap).
    pub(crate) async fn release_provider_permit(&self) {
        let permit = self.provider_permit.lock().take();
        if matches!(self.source, BorrowedOrigin::CdpUrl(_)) {
            self.close_browser.cancel();
            self.owner.stop().await;
        }
        if let Some(permit) = permit {
            permit.release().await;
        }
    }

    /// Ends the engine's connection to the browser, which stays open, answers
    /// once every task its owner started ended, and then releases any held
    /// cloud-browser provider Politeness Permit.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the connection still ends and any
    /// taken Permit releases on drop.
    pub(crate) async fn stop(&self) {
        let permit = self.provider_permit.lock().take();
        self.close_browser.cancel();
        self.owner.stop().await;
        if let Some(permit) = permit {
            permit.release().await;
        }
    }

    /// Canonical key of the single browser instance reached by this `cdp_url`
    /// connection, when its WebSocket path targets `/devtools/browser/<id>`.
    pub(crate) fn reached_browser_key(&self) -> Option<&str> {
        self.reached_instance_key.get().map(String::as_str)
    }

    /// Whether this Borrowed browser's connection has been stopped.
    pub(crate) fn is_stopped(&self) -> bool {
        self.close_browser.is_cancelled() || self.owner.child_token().is_cancelled()
    }
}

impl Drop for BorrowedBrowser {
    fn drop(&mut self) {
        self.close_browser.cancel();
    }
}

impl BorrowedBrowser {
    /// Waits until the browser, once connected to, is lost: its connection
    /// ended, a quit (decision 11), or the engine closed it with its Run.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn ended(&self) -> Lost {
        match self.connected.get() {
            Some(browser) => browser.ended().await,
            None => Lost::EngineClosed,
        }
    }
}

impl Connect for BorrowedBrowser {
    async fn connect(&self) -> Result<Browser, CallError> {
        self.connected
            .get_or_try_init(
                || -> Pin<Box<dyn Future<Output = Result<Browser, CallError>> + Send + '_>> {
                    Box::pin(self.connect_once())
                },
            )
            .await
            .cloned()
    }

    fn borrowed(&self) -> bool {
        self.is_borrowed()
    }

    fn map_open_failure(&self, error: CallError) -> CallError {
        Self::map_open_failure(self, error)
    }
}

impl BorrowedBrowser {
    pub(super) async fn abort_connect(&self, browser: Browser, permit: Option<ProviderPermit>) {
        drop(browser);
        if !matches!(self.source, BorrowedOrigin::Relayed { .. }) {
            self.close_browser.cancel();
            self.owner.stop().await;
        }
        if let Some(held) = permit {
            held.abandoned().await;
        }
    }

    async fn connect_once(&self) -> Result<Browser, CallError> {
        let tasks = self.run.identity.starting_on(&self.owner);
        let (connection, address, ownership, mut permit, cdp_probe) =
            self.open_origin(&tasks).await?;
        let mut browser = Browser::new(BrowserShared {
            id: BrowserId::next(),
            connection,
            exit: self.exit.clone(),
            executable: address,
            identity: None,
            product: None,
            process: None,
            closing: self.close_browser.child_token(),
            launched: false,
            ownership,
            default_context: self.is_borrowed(),
            local_cdp: !self.is_borrowed(),
            build: BrowserBuild::Full,
            gpc_delivery: GpcDelivery::Native,
            state: Arc::clone(&self.state),
            root_fell_behind: CancellationToken::new(),
            deadlines: Deadlines::of(&self.run.identity),
            clock: self.run.identity.clock(),
            work: self.run.identity.metrics().counted_work().clone(),
        });
        let product = if let Some((cdp_url, connected)) = cdp_probe {
            match self.verify_cdp_browser(&browser, cdp_url, &connected).await {
                Ok(product) => product,
                Err(err) => {
                    self.abort_connect(browser, permit.take()).await;
                    return Err(err);
                }
            }
        } else {
            match browser
                .send(None, &browser::GetVersionParams {}, &browser.launching())
                .await
            {
                Ok(version) => version.product,
                Err(error) => {
                    let mapped = self.map_open_failure(error);
                    self.abort_connect(browser, permit.take()).await;
                    return Err(mapped);
                }
            }
        };
        browser.set_product(Arc::from(product));
        // Local WebSocket endpoints (Lightpanda, issue 1653) do not host
        // service workers and ignore `Target.setAutoAttach`'s target filter,
        // which would auto-attach an extra session to every page target and
        // siphon `Page.*`/`Network.*` events.
        if self.is_borrowed()
            && let Err(error) = browser.start_target_watchers(&tasks).await
        {
            let mapped = self.map_open_failure(error);
            self.abort_connect(browser, permit.take()).await;
            return Err(mapped);
        }
        if let Some(held) = permit {
            *self.provider_permit.lock() = Some(held);
        }
        Ok(browser)
    }

    async fn open_origin<'a>(
        &'a self,
        tasks: &RunIdentity,
    ) -> Result<
        (
            Connection,
            String,
            BrowserOwnership,
            Option<ProviderPermit>,
            Option<(&'a CdpUrl, ConnectedBorrowed)>,
        ),
        CallError,
    > {
        match &self.source {
            BorrowedOrigin::CdpUrl(cdp_url) => self.open_cdp_url_origin(cdp_url, tasks).await,
            BorrowedOrigin::RunningBrowser(cdp_url) => {
                let connected = borrowed::connect(
                    (&self.run, tasks),
                    cdp_url,
                    self.close_browser.child_token(),
                )
                .await
                .map_err(ConnectError::into_error)?;
                let conn = connected.connection.clone();
                Ok((
                    conn,
                    cdp_url.address(),
                    BrowserOwnership::Shared,
                    None,
                    Some((cdp_url, connected)),
                ))
            }
            BorrowedOrigin::Relayed { connection, label } => Ok((
                connection.clone(),
                label.clone(),
                BrowserOwnership::Shared,
                None,
                None,
            )),
            BorrowedOrigin::Local(ws_url) => Ok((
                borrowed::connect_local(
                    (&self.run, tasks),
                    ws_url,
                    self.close_browser.child_token(),
                )
                .await?,
                ws_url.clone(),
                BrowserOwnership::Exclusive,
                None,
                None,
            )),
        }
    }

    async fn open_cdp_url_origin<'a>(
        &'a self,
        cdp_url: &'a CdpUrl,
        tasks: &RunIdentity,
    ) -> Result<
        (
            Connection,
            String,
            BrowserOwnership,
            Option<ProviderPermit>,
            Option<(&'a CdpUrl, ConnectedBorrowed)>,
        ),
        CallError,
    > {
        let settings = self
            .run
            .identity
            .settings()
            .map(goodfetch_engine::settings::RunSettings::resolved);
        let mut permit = if !cdp_url.is_browser_instance()
            && let Some(limits) = ProviderLimits::open(
                &self.run,
                settings,
                &cdp_url.url,
                &cdp_url.headers,
                self.owner.child_token(),
            )
            .await
        {
            match limits.take().await {
                PermitOutcome::Granted(permit) => Some(permit),
                PermitOutcome::Unlimited => None,
                PermitOutcome::Cancelled => {
                    return Err(borrowed::unreachable(
                        &cdp_url.address(),
                        cdp_url.origin.layer,
                        goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                        "cancelled while waiting for a browser provider Permit",
                    ));
                }
            }
        } else {
            None
        };
        let connected = match borrowed::connect(
            (&self.run, tasks),
            cdp_url,
            self.close_browser.child_token(),
        )
        .await
        {
            Ok(connected) => connected,
            Err(ConnectError::TooManyRequests(err)) => {
                if let Some(held) = permit.take() {
                    held.refused().await;
                }
                return Err(err);
            }
            Err(ConnectError::Other(err)) => {
                if let Some(held) = permit.take() {
                    held.abandoned().await;
                }
                return Err(err);
            }
        };
        if connected.ws_path.starts_with("/devtools/browser/") {
            let _ = self.reached_instance_key.set(format!(
                "cdp_url:{}",
                connected.ws_address.trim_end_matches('/')
            ));
            if let Some(held) = permit.take() {
                held.abandoned().await;
            }
        }
        let conn = connected.connection.clone();
        let ownership = if cdp_url.exclusive {
            BrowserOwnership::Exclusive
        } else {
            BrowserOwnership::Shared
        };
        Ok((
            conn,
            cdp_url.address(),
            ownership,
            permit,
            Some((cdp_url, connected)),
        ))
    }

    /// Verifies `Browser.getVersion` and browser-target identity on a `cdp_url`
    /// WebSocket, returning ADR 0115's `cdp_url_not_browser`,
    /// `cdp_url_unreachable`, or `deadline_exceeded` naming the sanitized URL.
    async fn verify_cdp_browser(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<String, CallError> {
        let product = self.verify_cdp_version(browser, cdp_url, connected).await?;
        self.verify_browser_target(browser, cdp_url, connected)
            .await?;
        Ok(product)
    }

    fn remaining_launch_budget(
        &self,
        connected: &ConnectedBorrowed,
        address: &str,
    ) -> Result<Duration, CallError> {
        let clock = self.run.identity.clock();
        let elapsed = clock.now().saturating_duration_since(connected.started);
        let limit = connected.deadline.duration().saturating_sub(elapsed);
        if limit.is_zero() {
            return Err(borrowed::cdp_deadline_exceeded(
                &connected.deadline,
                elapsed,
                address,
            ));
        }
        Ok(limit)
    }

    async fn verify_cdp_version(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<String, CallError> {
        let clock = self.run.identity.clock();
        let address = cdp_url.address();
        let layer = cdp_url.origin.layer;
        let limit = self.remaining_launch_budget(connected, &address)?;
        let version = match browser
            .connection
            .send(None, &browser::GetVersionParams {}, limit)
            .await
        {
            Ok(version) => version,
            Err(Failure::TimedOut { .. }) => {
                return Err(borrowed::cdp_deadline_exceeded(
                    &connected.deadline,
                    clock.now().saturating_duration_since(connected.started),
                    &address,
                ));
            }
            Err(Failure::Refused { message, .. }) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                return Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("CDP refused `Browser.getVersion`: {message}"),
                    browser_url,
                ));
            }
            Err(Failure::Disconnected) => {
                return Err(borrowed::unreachable(
                    &address,
                    layer,
                    goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                    "connection closed before `Browser.getVersion` answered",
                ));
            }
            Err(other) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                return Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("unexpected CDP response to `Browser.getVersion`: {other}"),
                    browser_url,
                ));
            }
        };
        if !borrowed::is_supported_browser_product(&version.product) {
            let browser_url = borrowed::probe_browser_url(&connected.probe_target, &clock).await;
            return Err(borrowed::not_browser(
                &address,
                layer,
                format!("unsupported product `{}`", version.product),
                browser_url,
            ));
        }
        Ok(version.product)
    }

    async fn verify_browser_target(
        &self,
        browser: &Browser,
        cdp_url: &CdpUrl,
        connected: &ConnectedBorrowed,
    ) -> Result<(), CallError> {
        let clock = self.run.identity.clock();
        let address = cdp_url.address();
        let layer = cdp_url.origin.layer;
        let ctx_limit = self.remaining_launch_budget(connected, &address)?;
        // `Target.getBrowserContexts` is a browser-target-only CDP command:
        // Chromium, `CertifiedFakeCdp`, and cloud browser endpoints answer it
        // on a browser target, while `page`, `worker`, and `node` targets
        // refuse it (ADR 0115).
        match browser
            .connection
            .send(None, &target::GetBrowserContextsParams {}, ctx_limit)
            .await
        {
            Ok(_) => Ok(()),
            Err(Failure::TimedOut { .. }) => Err(borrowed::cdp_deadline_exceeded(
                &connected.deadline,
                clock.now().saturating_duration_since(connected.started),
                &address,
            )),
            Err(Failure::Disconnected) => Err(borrowed::unreachable(
                &address,
                layer,
                goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                "connection closed before browser target check answered",
            )),
            Err(Failure::Refused { message, .. }) => {
                let observed = self
                    .describe_non_browser_target(browser, connected, &message.to_string())
                    .await;
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                Err(borrowed::not_browser(
                    &address,
                    layer,
                    observed,
                    browser_url,
                ))
            }
            Err(other) => {
                let browser_url =
                    borrowed::probe_browser_url(&connected.probe_target, &clock).await;
                Err(borrowed::not_browser(
                    &address,
                    layer,
                    format!("not a browser target: {other}"),
                    browser_url,
                ))
            }
        }
    }

    async fn describe_non_browser_target(
        &self,
        browser: &Browser,
        connected: &ConnectedBorrowed,
        refusal: &str,
    ) -> String {
        let address = &browser.executable;
        if let Ok(limit) = self.remaining_launch_budget(connected, address)
            && let Ok(info) = browser
                .connection
                .send(
                    None,
                    &target::GetTargetInfoParams { target_id: None },
                    limit,
                )
                .await
            && !info.target_info.r#type.is_empty()
            && info.target_info.r#type != "browser"
        {
            return format!(
                "CDP `{}` target (expected a `browser` target)",
                info.target_info.r#type
            );
        }
        if connected.ws_path.starts_with("/devtools/page/") {
            "CDP `page` target (expected a `browser` target)".to_owned()
        } else {
            format!("not a browser target (`Target.getBrowserContexts` refused: {refusal})")
        }
    }

    /// Maps a connection drop during `Opening` on a `cdp_url` or
    /// `running_browser` to `cdp_url_unreachable` (ADRs 0056 and 0115; #742).
    fn map_open_failure(&self, error: CallError) -> CallError {
        let cdp_url = match &self.source {
            BorrowedOrigin::CdpUrl(cdp_url) | BorrowedOrigin::RunningBrowser(cdp_url) => cdp_url,
            BorrowedOrigin::Relayed { .. } | BorrowedOrigin::Local(_) => return error,
        };
        if error.code() == goodfetch_protocol::page::BROWSER_LAUNCH_FAILED.name
            || error.code() == goodfetch_protocol::page::PAGE_CRASHED.name
        {
            return borrowed::unreachable(
                &cdp_url.address(),
                cdp_url.origin.layer,
                goodfetch_protocol::page::cdp_url::CdpUrlConnectFailure::ConnectionReset,
                &error.to_string(),
            );
        }
        error
    }
}
