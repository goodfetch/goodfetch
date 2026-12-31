//! Engine-launched Chromium browser lifecycle ([`LocalBrowser`]; ADR 0017,
//! ADR 0035, ADR 0148).

use std::sync::Arc;

use goodfetch_cdp::generated::browser;
use goodfetch_engine::CallError;
use goodfetch_engine::tasks::{TaskOwner, TaskStarter};
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use super::ending::Lost;
use super::identity;
use super::{
    Browser, BrowserBuild, BrowserId, BrowserOwnership, BrowserShared, BrowserState, Connect,
    Deadlines, GpcDelivery, wait_for_owner_panic,
};
use crate::cdp::launch::{LocalBrowserConfig, launch};
use crate::sync::AsyncMutex as Mutex;

/// A browser the engine launches for a Run, numbered in the Run's browser
/// pool, on the first Session that needs it, showing its pages as its
/// window says; it closes when the Run stops or the pool closes it.
pub(crate) struct LocalBrowser {
    config: LocalBrowserConfig,
    /// The browser's owner, beside its Run's Sessions (ADR 0146): it
    /// supervises the browser's process, reads its own events and holds
    /// every task started for it, so its stop closes the browser and ends
    /// them all.
    owner: TaskOwner,
    /// Cancelled when [`LocalBrowser::close`] shuts down this browser, after
    /// the Run's Sessions have waited for any in-flight detached page closes
    /// (#2181), rather than racing them on the Run's token.
    close_browser: CancellationToken,
    /// The browser's own state, which its owner holds.
    state: Arc<BrowserState>,
    launched: OnceCell<Browser>,
    /// Cancelled once the browser the last launch started is gone, its
    /// Browser data folder with it: a launch whose browser did not come up
    /// waits for it before it takes the same folder.
    released: Mutex<Option<CancellationToken>>,
}

impl LocalBrowser {
    pub(crate) fn new(config: LocalBrowserConfig) -> Self {
        let owner = config.run.identity.owner().child();
        let state = Arc::new(BrowserState::with_tasks(TaskStarter::clone(&owner)));
        Self {
            config,
            owner,
            close_browser: CancellationToken::new(),
            state,
            launched: OnceCell::new(),
            released: Mutex::new(None),
        }
    }

    /// Closes the browser, if it was launched: asked to close, then killed
    /// if it does not; answers once it is gone and every task its owner
    /// started ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting: the browser still closes.
    pub(crate) async fn close(&self) {
        self.close_browser.cancel();
        self.owner.stop().await;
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

    /// Its process's ID, once launched.
    pub(crate) fn process(&self) -> Option<u32> {
        self.launched.get().and_then(|browser| browser.process)
    }

    /// Whether it came up and its connection ended since.
    pub(crate) fn is_lost(&self) -> bool {
        self.launched
            .get()
            .is_some_and(|browser| browser.connection.is_closed())
    }

    /// Waits until the browser, once it came up, is lost, and says how: it
    /// quit, it crashed, or the engine closed it.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn ended(&self) -> Lost {
        match self.launched.get() {
            Some(browser) => browser.ended().await,
            None => Lost::EngineClosed,
        }
    }

    /// Waits until the reader of the browser's own events, once it came
    /// up, fell behind; never for one that did not come up.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses nothing: it only reads.
    pub(crate) async fn root_fell_behind(&self) {
        match self.launched.get() {
            Some(browser) => browser.root_fell_behind.cancelled().await,
            None => std::future::pending().await,
        }
    }
}

/// A browser launched and not yet up: closed, then killed, unless it comes
/// up, whether its bring-up fails or its call gives up on it.
struct Attempt(Option<tokio_util::sync::DropGuard>);

impl Attempt {
    /// The browser came up: it stays.
    fn up(mut self) {
        if let Some(guard) = self.0.take() {
            guard.disarm();
        }
    }
}

impl Drop for LocalBrowser {
    fn drop(&mut self) {
        self.close_browser.cancel();
    }
}

impl Connect for LocalBrowser {
    fn uses_default_context(&self) -> bool {
        self.config.profile.is_some()
    }

    /// Launches the browser on the first call, then answers its connection.
    /// A launch whose browser does not come up closes it before it answers,
    /// and the next launch takes its data folder once that browser is gone.
    async fn connect(&self) -> Result<Browser, CallError> {
        self.launched
            .get_or_try_init(|| async {
                let earlier = self.released.lock().await.take();
                if let Some(released) = earlier {
                    released.cancelled().await;
                }
                let run = &self.config.run;
                let tasks = run.identity.starting_on(&self.owner);
                let attempt = self.close_browser.child_token();
                let launched = launch(&self.config, &tasks, attempt.clone()).await?;
                *self.released.lock().await = Some(launched.released.clone());
                let coming_up = Attempt(Some(attempt.clone().drop_guard()));
                let mut browser = Browser::new(BrowserShared {
                    id: BrowserId::next(),
                    connection: launched.connection,
                    exit: launched.exit,
                    executable: launched.executable.display().to_string(),
                    identity: None,
                    product: None,
                    process: launched.process,
                    closing: attempt,
                    launched: true,
                    ownership: BrowserOwnership::Exclusive,
                    default_context: self.config.profile.is_some(),
                    local_cdp: false,
                    build: if launched.headless_shell {
                        BrowserBuild::HeadlessShell
                    } else {
                        BrowserBuild::Full
                    },
                    gpc_delivery: GpcDelivery::Native,
                    state: Arc::clone(&self.state),
                    root_fell_behind: CancellationToken::new(),
                    deadlines: Deadlines::of(&run.identity),
                    clock: run.identity.clock(),
                    work: run.identity.metrics().counted_work().clone(),
                });
                // The first answer says the browser is up.
                let version = browser
                    .send(None, &browser::GetVersionParams {}, &browser.launching())
                    .await?;
                if self.config.gpc {
                    let gpc_delivery = browser.enable_gpc_or_fallback().await?;
                    browser.set_gpc_delivery(gpc_delivery);
                }
                if launched.headless_shell {
                    browser.set_identity(identity::for_headless_shell(
                        &version.user_agent,
                        &version.product,
                    ));
                } else if launched.headless {
                    let identity =
                        identity::read(&browser, &version.user_agent, &version.product).await?;
                    browser.set_identity(identity);
                }
                crate::version_check::check(&run.identity, &run.warnings, &version.product).await;
                browser.set_product(Arc::from(version.product));
                browser.start_target_watchers(&tasks).await?;
                coming_up.up();
                Ok(browser)
            })
            .await
            .cloned()
    }
}
