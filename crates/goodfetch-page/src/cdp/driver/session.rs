//! Session-scoped browser context and target creation driver
//! ([`SessionDriver`]; ADR 0129) and [`Behind`] browser abstraction.

use std::sync::Arc;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{browser, target};
use goodfetch_counted_work::Row;
use goodfetch_engine::CallError;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::borrowed::BorrowedBrowser;
use super::local::LocalBrowser;
use super::popups::SessionKey;
use super::{
    Browser, BrowserBuild, Connect, PageDriver, SessionDriver, SessionEgress, Visibility,
    counted_as_opening,
};
use crate::emulation::SessionEmulation;
use crate::sync::Mutex as SyncMutex;

/// The browser behind a Session: one the engine launched, or a Borrowed
/// one.
#[derive(Clone)]
pub(crate) enum Behind {
    /// A browser of the Run's browser pool.
    Launched(Arc<LocalBrowser>),
    /// A Borrowed browser, outside the pool.
    Borrowed(Arc<BorrowedBrowser>),
}

impl Behind {
    /// Whether any task of the browser's owner has panicked (ADR 0148).
    pub(crate) fn has_panicked(&self) -> bool {
        match self {
            Self::Launched(browser) => browser.has_panicked(),
            Self::Borrowed(browser) => browser.has_panicked(),
        }
    }

    /// Waits until a task of the browser's owner panics, or returns `None` if
    /// `stopping` or the browser's owner closes first (ADR 0148).
    pub(crate) async fn wait_for_panic(
        &self,
        stopping: CancellationToken,
    ) -> Option<Option<String>> {
        match self {
            Self::Launched(browser) => browser.wait_for_panic(stopping).await,
            Self::Borrowed(browser) => browser.wait_for_panic(stopping).await,
        }
    }

    /// Treats the browser as crashed, so its connection's end, the
    /// engine's close included, reads as a crash (ADR 0148).
    pub(crate) fn treat_as_crashed(&self) {
        match self {
            Self::Launched(browser) => browser.treat_as_crashed(),
            Self::Borrowed(browser) => browser.treat_as_crashed(),
        }
    }

    /// Closes a launched browser, or ends the engine's connection to a
    /// Borrowed one, which stays open; answers once every task its owner
    /// started ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the browser still closes.
    pub(crate) async fn stop(&self) {
        match self {
            Self::Launched(browser) => browser.close().await,
            Self::Borrowed(browser) => browser.stop().await,
        }
    }
}

impl Connect for Behind {
    async fn connect(&self) -> Result<Browser, CallError> {
        match self {
            Self::Launched(browser) => browser.connect().await,
            Self::Borrowed(browser) => browser.connect().await,
        }
    }

    fn borrowed(&self) -> bool {
        match self {
            Self::Launched(_) => false,
            Self::Borrowed(browser) => browser.is_borrowed(),
        }
    }

    fn uses_default_context(&self) -> bool {
        match self {
            Self::Launched(browser) => browser.uses_default_context(),
            Self::Borrowed(browser) => browser.uses_default_context(),
        }
    }

    fn map_open_failure(&self, error: CallError) -> CallError {
        match self {
            Self::Launched(_) => error,
            Self::Borrowed(browser) => browser.map_open_failure(error),
        }
    }
}

/// Disposes a freshly created browser context if `context_in` fails or is
/// dropped before storing it in `SessionDriver::context`.
struct OpeningContext {
    browser: Browser,
    context_id: Option<browser::BrowserContextID>,
}

impl OpeningContext {
    fn arm(browser: &Browser, context_id: browser::BrowserContextID) -> Self {
        Self {
            browser: browser.clone(),
            context_id: Some(context_id),
        }
    }

    fn disarm(&mut self) {
        self.context_id = None;
    }

    async fn dispose_now(&mut self) {
        let Some(browser_context_id) = self.context_id.clone() else {
            return;
        };
        let _ = self
            .browser
            .try_send(
                None,
                &target::DisposeBrowserContextParams { browser_context_id },
            )
            .await;
        self.context_id = None;
    }
}

impl Drop for OpeningContext {
    fn drop(&mut self) {
        let Some(browser_context_id) = self.context_id.take() else {
            return;
        };
        if let Some(tasks) = self.browser.state.tasks.clone() {
            let browser = self.browser.clone();
            tasks.spawn(async move {
                let _ = browser
                    .try_send(
                        None,
                        &target::DisposeBrowserContextParams { browser_context_id },
                    )
                    .await;
            });
        }
    }
}

/// Closes a freshly created page target and removes its `HiddenPages` /
/// default-context / own-session tracking if `SessionDriver::new_page_in`
/// fails or is dropped before returning a `PageDriver`.
struct OpeningTarget<'a> {
    browser: Browser,
    context: browser::BrowserContextID,
    target_id: Option<target::TargetID>,
    session: Option<TargetSession>,
    opened: Option<&'a SyncMutex<Vec<target::TargetID>>>,
    hidden: bool,
}

impl<'a> OpeningTarget<'a> {
    fn arm(
        browser: &Browser,
        context: &browser::BrowserContextID,
        target_id: target::TargetID,
        opened: &'a SyncMutex<Vec<target::TargetID>>,
        uses_default_context: bool,
        visibility: Visibility,
    ) -> Self {
        let hidden = !uses_default_context && visibility == Visibility::Hidden;
        let opened = if uses_default_context {
            opened.lock().push(target_id.clone());
            Some(opened)
        } else {
            if hidden {
                browser.state.hidden.opened(context, &target_id);
            }
            None
        };
        Self {
            browser: browser.clone(),
            context: context.clone(),
            target_id: Some(target_id),
            session: None,
            opened,
            hidden,
        }
    }

    fn attached(&mut self, session: &TargetSession) {
        self.session = Some(session.clone());
    }

    fn disarm(&mut self) {
        self.target_id = None;
        self.session = None;
    }

    fn forget_tracking(&mut self, target_id: &target::TargetID) {
        if self.hidden {
            self.browser
                .state
                .hidden
                .closed_on_drop(&self.context, target_id);
        }
        if let Some(session) = self.session.take() {
            self.browser.state.popups.forget_on_drop(&session);
        }
        if let Some(opened) = self.opened
            && let Some(mut targets) = opened.lock_on_drop()
            && let Some(pos) = targets.iter().rposition(|id| id == target_id)
        {
            targets.remove(pos);
        }
    }

    async fn close_now(&mut self) {
        let Some(target_id) = self.target_id.clone() else {
            return;
        };
        self.forget_tracking(&target_id);
        if let Err(failure) = self
            .browser
            .send_unleased(None, &target::CloseTargetParams { target_id })
            .await
        {
            tracing::debug!(%failure, "a page that did not open was gone already");
        }
        self.target_id = None;
    }
}

impl Drop for OpeningTarget<'_> {
    fn drop(&mut self) {
        let Some(target_id) = self.target_id.take() else {
            return;
        };
        self.forget_tracking(&target_id);
        if let Some(tasks) = self.browser.state.tasks.clone() {
            let browser = self.browser.clone();
            tasks.spawn(async move {
                if let Err(failure) = browser
                    .send_unleased(None, &target::CloseTargetParams { target_id })
                    .await
                {
                    tracing::debug!(%failure, "a page that did not open was gone already");
                }
            });
        }
    }
}

impl SessionDriver<Behind> {
    /// Whether its browser is one of the pool's whose connection ended: it
    /// quit or crashed, whether or not its pool has heard yet.
    pub(crate) fn browser_lost(&self) -> bool {
        match &self.browser {
            Behind::Launched(browser) => browser.is_lost(),
            Behind::Borrowed(_) => false,
        }
    }
}

impl<B: Connect> SessionDriver<B> {
    /// The driver of a Session of `browser` whose requests leave through
    /// `egress` and whose pages run under `emulation`. Pass
    /// `existing_context = Some((context_id, is_default_context))` to pin a
    /// borrowed Session to an existing browser context (`run.borrow()`).
    pub(crate) fn new(
        browser: B,
        egress: SessionEgress,
        emulation: SessionEmulation,
        existing_context: Option<(browser::BrowserContextID, bool)>,
    ) -> Self {
        let context = OnceCell::new();
        let explicit_non_default_context = if let Some((context_id, is_default)) = existing_context
        {
            let _ = context.set(context_id);
            !is_default
        } else {
            false
        };
        Self {
            browser,
            egress,
            emulation,
            context,
            explicit_non_default_context,
            opened: SyncMutex::new(Vec::new()),
            session_key: SessionKey::next(),
        }
    }

    /// Connects to (or launches) the browser behind this Session, under
    /// `timeout.launch` (ADR 0080, #2813).
    pub(crate) async fn connect(&self) -> Result<Browser, CallError> {
        self.browser.connect().await
    }

    /// Makes the Session's browser context in `browser`, which [`Self::connect`]
    /// already brought up.
    pub(crate) async fn open_context(&self, browser: &Browser) -> Result<(), CallError> {
        self.context_in(browser).await.map(drop)
    }

    /// Whether the Session's browser context has already been created.
    pub(crate) fn has_context(&self) -> bool {
        self.context.get().is_some()
    }

    /// Makes the Session's browser context, connecting to its browser
    /// first: a missing build or a browser that does not start raises its
    /// code here.
    pub(crate) async fn open(&self) -> Result<(), CallError> {
        let browser = self.connect().await?;
        self.open_context(&browser).await
    }

    /// Re-applies shared browser-context settings (permissions) after a Lent
    /// page's attach ends, even when the lent page target itself has closed
    /// (ADRs 0083 and 0089; #4786).
    pub(crate) async fn reapply_shared_after_attach(&self) -> Result<(), CallError> {
        if self.emulation.is_borrowed() {
            return Ok(());
        }
        let Some(context) = self.context.get() else {
            return Ok(());
        };
        let browser = self.browser.connect().await?;
        let call = browser.opening();
        browser
            .reset_and_grant_permissions(context, &self.emulation, &call)
            .await
    }

    /// The Session's browser context in `browser`, made on first use; a
    /// Borrowed browser's default one.
    pub(super) async fn context_in(
        &self,
        browser: &Browser,
    ) -> Result<browser::BrowserContextID, CallError> {
        let opening = browser.opening();
        self.context
            .get_or_try_init(|| async {
                if self.browser.uses_default_context() {
                    let contexts = browser
                        .send(None, &target::GetBrowserContextsParams {}, &opening)
                        .await
                        .map_err(|error| self.browser.map_open_failure(error))?;
                    let default = contexts.default_browser_context_id.ok_or_else(|| {
                        self.browser.map_open_failure(CallError::new(
                            &goodfetch_protocol::page::BROWSER_LAUNCH_FAILED,
                            "the browser names no default browser context",
                            &goodfetch_protocol::page::BrowserLaunchFailedDetails {
                                executable: browser.executable.clone(),
                                exit: None,
                            },
                        ))
                    })?;
                    let emulation = if self.browser.borrowed() {
                        SessionEmulation::borrowed()
                    } else {
                        self.emulation.clone()
                    };
                    if !self.browser.borrowed() {
                        browser
                            .grant_permissions(&default, &emulation, &opening)
                            .await?;
                        if browser.build == BrowserBuild::HeadlessShell {
                            browser.enable_shell_download_events(None, &opening).await?;
                        }
                    }
                    browser.state.emulations.remember(&default, emulation);
                    return Ok(default);
                }
                // Through its egress relay, every connection, loopback's
                // included; else through its proxy, if it has one.
                let (proxy_server, proxy_bypass_list) =
                    match (&self.egress.relay, &self.egress.proxy) {
                        (Some(relay), _) => (
                            Some(relay.browser_server()),
                            Some(crate::proxy::PROXIED_LOOPBACK.to_owned()),
                        ),
                        (None, Some(proxy)) => {
                            (Some(proxy.browser_server()), Some(proxy.browser_bypass()))
                        }
                        (None, None) => (None, None),
                    };
                let created = browser
                    .send(
                        None,
                        &target::CreateBrowserContextParams {
                            proxy_server,
                            proxy_bypass_list,
                            ..target::CreateBrowserContextParams::default()
                        },
                        &opening,
                    )
                    .await?;
                browser.work.count(Row::ContextsCreated);
                let mut guard = OpeningContext::arm(browser, created.browser_context_id.clone());
                if let Err(error) = browser
                    .grant_permissions(&created.browser_context_id, &self.emulation, &opening)
                    .await
                {
                    guard.dispose_now().await;
                    return Err(error);
                }
                if browser.build == BrowserBuild::HeadlessShell
                    && !self.browser.borrowed()
                    && let Err(error) = browser
                        .enable_shell_download_events(
                            Some(created.browser_context_id.clone()),
                            &opening,
                        )
                        .await
                {
                    guard.dispose_now().await;
                    return Err(error);
                }
                guard.disarm();
                browser
                    .state
                    .emulations
                    .remember(&created.browser_context_id, self.emulation.clone());
                Ok(created.browser_context_id)
            })
            .await
            .cloned()
    }

    /// Closes the Session's browser context, and with it every page in it,
    /// its hidden pages closed first, which the context's disposal leaves
    /// open; the browser itself stays, for the Run's other Sessions. A
    /// browser already gone has nothing left to close. On a Borrowed
    /// browser, only the pages the Session opened close, and its default
    /// context stays.
    pub(crate) async fn close(&self) {
        let Some(context) = self.context.get() else {
            return;
        };
        let Ok(browser) = self.browser.connect().await else {
            return;
        };
        // Its popup handler, service workers' choice and emulation go with it.
        browser
            .state
            .popups
            .forget_session(context, self.session_key);
        browser.state.service_workers.forget(context);
        if self.browser.uses_default_context() {
            browser.state.emulations.forget(context);
            let opened = std::mem::take(&mut *self.opened.lock());
            for target_id in opened {
                if let Err(failure) = browser
                    .try_send(None, &target::CloseTargetParams { target_id })
                    .await
                {
                    tracing::debug!(%failure, "a page of the Session was gone already");
                }
            }
            return;
        }
        browser.state.emulations.forget(context);
        // Closed, each one's target detaches, and its commands in flight
        // fail at once.
        for target_id in browser.state.hidden.take(context) {
            if let Err(failure) = browser
                .try_send(None, &target::CloseTargetParams { target_id })
                .await
            {
                tracing::debug!(%failure, "a hidden page of the Session was gone already");
            }
        }
        if let Err(failure) = browser
            .try_send(
                None,
                &target::DisposeBrowserContextParams {
                    browser_context_id: context.clone(),
                },
            )
            .await
        {
            tracing::debug!(%failure, "the Session's browser context was gone already");
        }
    }

    /// Opens a page in the Session, of `visibility`, its navigations'
    /// deadline its Run's `timeout.navigation`, counted on
    /// `C7.opening_commands` and `C7.page_tasks`.
    pub(crate) async fn new_page(&self, visibility: Visibility) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        let work = browser.work.clone();
        counted_as_opening(&work, self.new_page_in(browser, visibility)).await
    }

    /// Opens an engine-internal hidden page (such as a browser-fetch HTTP hop
    /// page) in the Session without counting its setup on program-page
    /// `C7.opening_commands` / `C7.page_tasks` (#2100, #3266).
    pub(crate) async fn new_engine_page(&self) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        self.new_page_in(browser, Visibility::Hidden).await
    }

    /// Opens a page in the Session, of `visibility`, in its browser
    /// `browser`, once it came up.
    async fn new_page_in(
        &self,
        browser: Browser,
        visibility: Visibility,
    ) -> Result<PageDriver, CallError> {
        let opening = browser.opening();
        let context = self.context_in(&browser).await?;
        let created = browser
            .send(
                None,
                &target::CreateTargetParams {
                    url: "about:blank".to_owned(),
                    // A browser's default context takes no ID; an explicit
                    // non-default borrowed context passes its ID so new pages
                    // open in that Session's context.
                    browser_context_id: (!self.browser.uses_default_context()
                        || self.explicit_non_default_context)
                        .then(|| context.clone()),
                    left: None,
                    top: None,
                    // Never pass `width`/`height` here: Chromium refuses them
                    // (-32602) on the second tab in an existing browser
                    // context unless `new_window` is true. Viewport sizing
                    // (including default headless `1280×720`) is applied via
                    // `Emulation.setDeviceMetricsOverride` in `prepare_page`.
                    width: None,
                    height: None,
                    window_state: None,
                    enable_begin_frame_control: None,
                    new_window: None,
                    background: None,
                    for_tab: None,
                    hidden: (visibility == Visibility::Hidden).then_some(true),
                    focus: None,
                },
                &opening,
            )
            .await?;
        // A page's main frame has its target's ID.
        let frame = created.target_id.clone();
        // A target the page never became is closed — whether preparation
        // fails or this future is dropped on timeout — so no tab or hidden
        // entry is left outside the Session's pages and the governor's count.
        let mut target = OpeningTarget::arm(
            &browser,
            &context,
            created.target_id.clone(),
            &self.opened,
            self.browser.uses_default_context(),
            visibility,
        );
        let session = match browser.attach_own(&created.target_id, &opening).await {
            Ok(session) => {
                target.attached(&session);
                match browser.prepare_page(&session, &self.emulation).await {
                    Ok(()) => {
                        target.disarm();
                        session
                    }
                    Err(error) => {
                        target.close_now().await;
                        return Err(error);
                    }
                }
            }
            Err(error) => {
                target.close_now().await;
                return Err(error);
            }
        };
        Ok(PageDriver::new(
            browser,
            session,
            self.egress.clone(),
            context,
            frame,
            self.session_key,
        ))
    }

    /// Attaches to an existing page target in a Borrowed browser without
    /// creating or owning the tab (`run.borrow(page)`, ADRs 0056 and 0089).
    /// Closing the Session or Run never closes this target.
    pub(crate) async fn attach_existing_page(
        &self,
        target_id: target::TargetID,
    ) -> Result<PageDriver, CallError> {
        let browser = self.browser.connect().await?;
        let opening = browser.opening();
        let context = self.context_in(&browser).await?;
        let session = browser.attach_own(&target_id, &opening).await?;
        browser.prepare_page(&session, &self.emulation).await?;
        Ok(PageDriver::new(
            browser,
            session,
            self.egress.clone(),
            context,
            target_id,
            self.session_key,
        ))
    }
}
