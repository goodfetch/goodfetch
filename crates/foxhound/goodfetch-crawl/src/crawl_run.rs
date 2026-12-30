//! A crawl's record of its live Run (ADR 0145): the Run's identity and the
//! powers the crawl uses, taken once from the Run the registry hands the
//! crawl as it starts or resumes it, with the gate in admission the
//! composition passes in. Each of the crawl's functions takes the record,
//! or only the identity or the one power it uses. The record also carries
//! the page crate's record of the same Run, which the fetch tier's
//! interfaces take.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::admission::{Admission, AdmissionError};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::governor::RunGovernor;
use goodfetch_engine::home::Home;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::politeness::{Politeness, RunPoliteness};
use goodfetch_engine::response_recording::Recorder;
use goodfetch_engine::robots_txt::OwnCopies;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{
    CleanUpRefresher, Ending, Progress, ReportWarnings, RunEnd, RunKeys, RunParts, Switched,
};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::{
    BrowserRun, BuiltError, FetchTiers, HandOver, HopChecks, HttpTier, LocalSource, PooledSession,
    Requester, RobotsTxtCopies, RunHandOver, ServeRequest, SitePreferences, TierChoice, Unfollowed,
};
use goodfetch_frontier::DomainKeys;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_ANALYSIS_BUDGET_SCOPE, CRAWL_ANALYSIS_MAX_PENDING_BYTES, CrawlRequest,
};
use goodfetch_protocol::foxhound::settings::{
    POLITENESS_DOMAIN_ADAPTIVE_DELAY, POLITENESS_DOMAIN_CONCURRENCY, POLITENESS_DOMAIN_DELAY,
};
use goodfetch_protocol::page::{Navigated, PageId};
use goodfetch_protocol::response_limits::NETWORK_MAX_BODY_SIZE;
use goodfetch_protocol::run::{EndingError, RunKind};
use goodfetch_sink::{Delivery, Sinks};

/// A crawl's record of its live Run, which its delivery, its attempts and
/// the calls that reach the live crawl share.
///
/// Shared Run powers live on the private `browser` (`BrowserRun`); this struct
/// exposes only the powers and delegated fetch-tier operations a crawl needs.
pub(crate) struct CrawlRun {
    /// Its end, with whether `run.finish` let it finish.
    end: RunEnd,
    /// The page crate's record of the Run, which holds the shared Run powers
    /// and which the fetch tier's interfaces take.
    browser: Arc<BrowserRun>,
    /// Handle to adopt newer Clean-up rules versions at Safe points under
    /// `clean_up.follow_latest` (ADRs 0047 and 0139).
    clean_up_refresher: Option<CleanUpRefresher>,
    /// Its deliveries to the Sinks its settings name, which its end
    /// finishes first.
    sinks: Delivery,
    /// Its WARC 1.1 archive configuration when `warc.enabled` is true
    /// (ADRs 0105 and 0122).
    warc: Option<crate::warc::WarcSettings>,
    /// Handle to the engine's Runs registry for watching the WARC folder and
    /// triggering a resumable stop on WARC write failure (ADR 0122).
    runs: goodfetch_engine::runs::Runs,
}

impl CrawlRun {
    /// The record of the Run whose `parts` the registry handed the crawl
    /// in `context`, delivering to the Sinks of `sinks` its `settings`
    /// name, once those Sinks were probed against its
    /// `crawl.min_sink_guarantee` and started delivering (ADR 0026),
    /// before the Run does any other work; a refusal ends the Run `failed`
    /// with it, having done nothing.
    ///
    /// # Errors
    ///
    /// As [`Delivery::start`].
    ///
    /// # Cancel safety
    ///
    /// As [`Delivery::start`]'s; a refused Run's ending is
    /// [`CrawlRun::end`]'s.
    pub(crate) async fn started(
        parts: &RunParts,
        context: &CallContext,
        (sinks, settings): (Sinks, &Resolved),
        declared_datasets: Option<&BTreeSet<String>>,
        own_sinks: &BTreeSet<String>,
    ) -> Result<Arc<Self>, CallError> {
        let (run, ()) = Self::started_with(
            parts,
            context,
            (sinks, settings),
            declared_datasets,
            own_sinks,
            |_state| async {},
        )
        .await?;
        Ok(run)
    }

    /// Like [`Self::started`], running `before_activate` after every Sink
    /// probe passes and strictly before registering Dataset subscriptions,
    /// spawning Sink delivery tasks, and starting post-Sink Run tasks. If any
    /// Sink probe refuses the Run, `before_activate` is not called and the Run
    /// ends `failed`.
    ///
    /// # Errors
    ///
    /// As [`Delivery::probe`].
    ///
    /// # Cancel safety
    ///
    /// As [`Delivery::probe`]'s; a refused Run's ending is [`CrawlRun::end`]'s.
    pub(crate) async fn started_with<F, Fut, T>(
        parts: &RunParts,
        context: &CallContext,
        (sinks, settings): (Sinks, &Resolved),
        declared_datasets: Option<&BTreeSet<String>>,
        own_sinks: &BTreeSet<String>,
        before_activate: F,
    ) -> Result<(Arc<Self>, T), CallError>
    where
        F: FnOnce(RunState) -> Fut,
        Fut: Future<Output = T>,
    {
        let run = Self::of(
            parts,
            context,
            (sinks, settings),
            declared_datasets,
            own_sinks,
        );
        let probed = match run.sinks.probe().await {
            Ok(probed) => probed,
            Err(error) => {
                run.end(Ending::Failed(EndingError {
                    code: error.code().to_owned(),
                    message: error.message().to_owned(),
                    details: error.details().cloned().unwrap_or_default(),
                }))
                .await;
                return Err(error);
            }
        };
        let value = before_activate(run.browser.state.clone()).await;
        run.sinks.activate(probed).await;
        run.start_post_sink_tasks(settings).await;
        Ok((run, value))
    }

    async fn start_post_sink_tasks(&self, settings: &Resolved) {
        if let Some(warc) = &self.warc {
            let folder = warc.folder().to_owned();
            let critical = self
                .runs
                .watch_essential_folder(
                    self.browser.identity.id().clone(),
                    folder.clone(),
                    goodfetch_engine::StorageHolds::from_shared_type(
                        &goodfetch_protocol::foxhound::warc::WARC_SAMPLED_FOLDER,
                    ),
                )
                .await;
            if critical {
                tracing::warn!(
                    run_id = %self.browser.identity.id(),
                    folder = %folder.display(),
                    "WARC output filesystem is at critical storage; stopping Run resumably"
                );
            } else {
                match self.browser.state.read(crate::warc::read_committed).await {
                    Ok(committed) => {
                        let now = self.browser.identity.clock().wall();
                        let id_seed = self.browser.entropy.fork().await.next_u64();
                        let config = warc.output_config(
                            self.browser.identity.id().clone(),
                            now,
                            id_seed,
                            committed,
                        );
                        if let Err(error) = self.browser.trace.warc_configure(config).await {
                            tracing::warn!(
                                %error,
                                run_id = %self.browser.identity.id(),
                                folder = %folder.display(),
                                "WARC output initialization failed; stopping Run resumably"
                            );
                            self.storage_failed(folder).await;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            run_id = %self.browser.identity.id(),
                            "could not read committed WARC state; stopping Run resumably"
                        );
                        self.storage_failed(folder).await;
                    }
                }
            }
        }
        goodfetch_dataset::start_retention_pruning(
            settings,
            self.browser.state.clone(),
            &self.browser.identity,
        );
    }

    /// The record of the Run whose `parts` the registry handed the crawl
    /// in `context`, delivering to the Sinks of `sinks` its `settings`
    /// name, which [`CrawlRun::started`] starts.
    pub(crate) fn of(
        parts: &RunParts,
        context: &CallContext,
        (sinks, settings): (Sinks, &Resolved),
        declared_datasets: Option<&BTreeSet<String>>,
        own_sinks: &BTreeSet<String>,
    ) -> Arc<Self> {
        let host = goodfetch_sink::DeliveryHost {
            notification_turns: context.engine().notification_turns(),
            daemon: context
                .is_daemon()
                .then(|| Arc::clone(context.engine().owner())),
            http_listener_origin: context.engine().http_listener_origin().map(str::to_owned),
            home_root: Some(context.engine().home().root().to_path_buf()),
        };
        Arc::new(Self {
            sinks: sinks.deliver(
                parts,
                settings,
                context.runs(),
                host,
                declared_datasets,
                own_sinks,
            ),
            end: parts.end.clone(),
            browser: BrowserRun::of(parts, context.engine()),
            clean_up_refresher: context.runs().clean_up_refresher(parts, RunKind::Crawl),
            warc: crate::warc::WarcSettings::from_resolved(settings, parts.identity.folder()),
            runs: context.runs().clone(),
        })
    }

    /// Whether WARC 1.1 output is enabled for this Run (`warc.enabled`).
    #[must_use]
    pub(crate) fn has_warc(&self) -> bool {
        self.warc.is_some()
    }

    /// Creates a per-attempt WARC capture tap when `warc.enabled` is true
    /// (ADRs 0105 and 0122).
    pub(crate) fn warc_capture(&self) -> Option<goodfetch_fetch_tier::WarcCapture> {
        let warc = self.warc.as_ref()?;
        Some(goodfetch_fetch_tier::WarcCapture::new(
            warc.content(),
            self.browser.keys.secrets().mask().clone(),
            self.browser.identity.clock(),
            self.browser.identity.owner().state_owner(),
        ))
    }

    /// Appends captured `exchanges` to the Run's WARC files via `RunTrace`;
    /// on any I/O failure stops the Run resumably and returns `Err(())` so
    /// the caller releases the attempt without committing (ADR 0122).
    pub(crate) async fn warc_append(
        &self,
        exchanges: Vec<goodfetch_engine::response_recording::SanitizedExchange>,
    ) -> Result<Vec<goodfetch_engine::run_trace::CommittedWarcFile>, ()> {
        let Some(warc) = &self.warc else {
            return Ok(Vec::new());
        };
        if exchanges.is_empty() {
            return Ok(Vec::new());
        }
        match self.browser.trace.warc_append(exchanges).await {
            Ok(touched) => Ok(touched),
            Err(error) => {
                let folder = warc.folder().to_owned();
                tracing::warn!(
                    %error,
                    run_id = %self.browser.identity.id(),
                    folder = %folder.display(),
                    "WARC output write failed; stopping Run resumably"
                );
                self.storage_failed(folder).await;
                Err(())
            }
        }
    }

    /// Rolls back the immediately preceding [`Self::warc_append`] when its
    /// SQLite outcome did not commit; on I/O failure stops the Run resumably.
    pub(crate) async fn warc_rollback(&self) {
        let Some(warc) = &self.warc else {
            return;
        };
        if let Err(error) = self.browser.trace.warc_rollback().await {
            let folder = warc.folder().to_owned();
            tracing::warn!(
                %error,
                run_id = %self.browser.identity.id(),
                folder = %folder.display(),
                "WARC output rollback failed; stopping Run resumably"
            );
            self.storage_failed(folder).await;
        }
    }

    /// Stops this Run resumably at its next safe point after an essential
    /// write in `folder` (such as WARC output) failed (ADR 0122).
    async fn storage_failed(&self, folder: std::path::PathBuf) {
        self.runs
            .run_storage_failed(self.browser.identity.id().clone(), folder)
            .await;
    }

    /// Checks for and adopts a newly published Clean-up rules version at a
    /// Safe point when `clean_up.follow_latest` is enabled (ADRs 0047 and
    /// 0139).
    pub(crate) async fn refresh_clean_up_rules(&self) -> Option<Switched> {
        let refresher = self.clean_up_refresher.as_ref()?;
        refresher.refresh().await
    }

    /// Returns a Sink failure reason if `crawl.on_sink_failure` is `stop` and
    /// a Sink has already failed.
    pub(crate) fn sink_failure_reason(&self) -> Option<String> {
        self.sinks.failure_reason()
    }

    /// Resolves once any Sink fails under `crawl.on_sink_failure: stop`
    /// (pends forever under the default `continue`).
    pub(crate) async fn sink_failed(&self) -> String {
        self.sinks.failed().await
    }

    /// Whether `run.finish` has let this crawl Run finish.
    pub(crate) fn is_let_finish(&self) -> bool {
        self.end.is_let_finish()
    }

    /// Resolves once `run.finish` lets this crawl Run finish.
    pub(crate) async fn let_finish(&self) {
        self.end.let_finish().await;
    }

    /// Whether the Run's ending has already been decided.
    pub(crate) fn is_decided(&self) -> bool {
        self.end.is_decided()
    }

    /// The Run's identity.
    pub(crate) fn identity(&self) -> &RunIdentity {
        &self.browser.identity
    }

    /// The Run's run-state writer.
    pub(crate) fn state(&self) -> &RunState {
        &self.browser.state
    }

    /// The Run's trace.
    pub(crate) fn trace(&self) -> &RunTrace {
        &self.browser.trace
    }

    /// The Run's Resource governor slice.
    pub(crate) fn governor(&self) -> &RunGovernor {
        &self.browser.governor
    }

    /// The Run report's warnings sink.
    pub(crate) fn warnings(&self) -> &ReportWarnings {
        &self.browser.warnings
    }

    /// The Run's charging handle.
    pub(crate) fn charging(&self) -> &RunCharging {
        &self.browser.charging
    }

    /// The Run's Secrets and data key handle.
    pub(crate) fn keys(&self) -> &RunKeys {
        &self.browser.keys
    }

    /// The Run's Plugin runner.
    pub(crate) fn plugins(&self) -> &goodfetch_engine::plugin_kinds::run_plugins::RunPlugins {
        &self.browser.plugins
    }

    /// The Run's live progress reporter.
    pub(crate) fn progress(&self) -> &Progress {
        &self.browser.progress
    }

    /// Forks a fresh [`Entropy`] stream for this Run.
    pub(crate) async fn fork_entropy(&self) -> Entropy {
        self.browser.entropy.fork().await
    }

    /// The Run's Politeness handle.
    pub(crate) fn politeness(&self) -> &RunPoliteness {
        &self.browser.politeness
    }

    /// The Run's own robots.txt copies.
    pub(crate) fn own_robots_txt(&self) -> &OwnCopies {
        &self.browser.own_robots_txt
    }

    /// Whether this Run is replaying a recording (ADR 0105).
    pub(crate) fn is_replaying(&self) -> bool {
        self.browser
            .engine
            .recordings()
            .is_replaying(self.browser.identity.id())
    }

    /// The Run's response recorder when recording is active (ADR 0105).
    pub(crate) fn recorder(&self) -> Option<Arc<Recorder>> {
        self.browser
            .engine
            .recordings()
            .recorder(self.browser.identity.id())
    }

    /// Builds this Run's shared HTTP tier on `tiers`.
    pub(crate) fn build_http_tier<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        context: &'a CallContext,
        settings: &'a Resolved,
        local: Option<LocalSource>,
    ) -> impl Future<Output = Result<HttpTier, BuiltError>> + 'a {
        tiers.built(&self.browser, context, settings, local)
    }

    /// Starts preparing served-page formats on `tiers` for this Run.
    pub(crate) fn prepare_served_formats(&self, tiers: &FetchTiers) {
        tiers.prepare_served_formats(&self.browser);
    }

    /// Whether a browser is available for this Run on `tiers` without
    /// downloading a missing build.
    pub(crate) fn browser_available<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        context: &'a CallContext,
    ) -> impl Future<Output = bool> + 'a {
        tiers.browser_available(&self.browser, context)
    }

    /// Builds the shared [`RunHandOver`] carried into each attempt of this Run
    /// (ADR 0138).
    pub(crate) fn hand_over(
        &self,
        settings: &Resolved,
        http: Option<&HttpTier>,
        (egress, hops): (&Arc<Policy>, Arc<dyn HopChecks>),
        (site_preferences, robots_txt): (SitePreferences, RobotsTxtCopies),
        shared: Option<Politeness>,
        (replaying, paces): (bool, bool),
    ) -> Arc<RunHandOver> {
        Arc::new(RunHandOver {
            run: Arc::clone(&self.browser),
            keys: DomainKeys::of(settings),
            politeness: shared.clone().filter(|_| paces),
            crawl_delays: shared.map(goodfetch_frontier::CrawlDelays::new),
            domain_delay: if replaying {
                Duration::ZERO
            } else {
                settings
                    .get::<Option<Duration>>(&POLITENESS_DOMAIN_DELAY)
                    .unwrap_or_default()
            },
            adaptive_delay: !replaying && settings.get(&POLITENESS_DOMAIN_ADAPTIVE_DELAY),
            domain_concurrency: settings.get(&POLITENESS_DOMAIN_CONCURRENCY),
            pace: goodfetch_frontier::Pace::of(settings),
            site_preferences,
            robots_txt,
            egress: Arc::clone(egress),
            hops,
            addresses: http.map(HttpTier::address_check),
            following: goodfetch_fetch_tier::Following::of(settings),
            pending_bytes: goodfetch_fetch_tier::PendingBytes::for_run_with(
                self.browser.identity.metrics(),
                goodfetch_fetch_tier::BudgetScope::parse(
                    settings.get::<&str>(&CRAWL_ANALYSIS_BUDGET_SCOPE),
                )
                .expect("invariant: crawl.analysis.budget_scope is resolved from the catalog enum"),
                settings.get(&CRAWL_ANALYSIS_MAX_PENDING_BYTES),
                settings.get(&NETWORK_MAX_BODY_SIZE),
            ),
        })
    }

    /// Serves a light-browser in-memory request on `tiers` for this Run.
    pub(crate) fn light_in_memory<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        tier: &'a HttpTier,
        request: ServeRequest<'a>,
        requester: &'a Requester<'a>,
        choice: &'a TierChoice,
        hand_over: &'a Arc<HandOver>,
    ) -> impl Future<Output = Result<PageId, Unfollowed>> + 'a {
        tiers.light_in_memory(tier, &self.browser, request, requester, choice, hand_over)
    }

    /// Serves an HTTP or browser-fetch request on `tiers` for this Run.
    pub(crate) fn serve<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        tier: &'a HttpTier,
        request: ServeRequest<'a>,
        requester: &'a Requester<'a>,
        choice: &'a TierChoice,
        hand_over: &'a Arc<HandOver>,
    ) -> impl Future<Output = Result<PageId, Unfollowed>> + 'a {
        tiers.serve(tier, &self.browser, request, requester, choice, hand_over)
    }

    /// Replaces the response body of `page_id` after an `after_response` Hook
    /// returned `{ body }` (ADR 0104).
    pub(crate) fn replace_body<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        page_id: &'a PageId,
        request_id: Option<&'a str>,
        body: Vec<u8>,
        encoding: goodfetch_engine::run_files::BodyEncodingHint<'a>,
    ) -> impl Future<Output = Option<goodfetch_fetch_tier::PageFacts>> + 'a {
        tiers.replace_body(&self.browser, page_id, request_id, body, encoding)
    }

    /// Opens a light-browser page on `tiers` for this Run.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors FetchTiers::open_light while keeping BrowserRun encapsulated"
    )]
    pub(crate) fn open_light<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        tier: &'a HttpTier,
        pooled: &'a PooledSession,
        request: &'a CrawlRequest,
        choice: &'a TierChoice,
        hand_over: &'a Arc<HandOver>,
        pinned: (&'a Home, &'a PinnedBy),
        before_navigate: Option<goodfetch_fetch_tier::BeforeNavigate<'a>>,
        context: &'a CallContext,
    ) -> impl Future<Output = Result<(PageId, Navigated), CallError>> + 'a {
        tiers.open_light(
            tier,
            &self.browser,
            pooled,
            request,
            choice,
            hand_over,
            pinned,
            before_navigate,
            context,
        )
    }

    /// Serves a saved document on `tiers` for this Run (used by
    /// `crawl.run_handler`, ADR 0105).
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors FetchTiers::serve_saved while keeping BrowserRun encapsulated"
    )]
    pub(crate) fn serve_saved<'a>(
        &'a self,
        tiers: &'a FetchTiers,
        tier: &'a HttpTier,
        choice: &'a TierChoice,
        hand_over: &'a Arc<HandOver>,
        url: goodfetch_frontier::Url,
        status: u16,
        headers: Vec<(String, String)>,
        body: bytes::Bytes,
        origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    ) -> impl Future<Output = Result<PageId, goodfetch_fetch_tier::Stop>> + 'a {
        tiers.serve_saved(
            tier,
            &self.browser,
            choice,
            hand_over,
            url,
            status,
            headers,
            body,
            origin,
        )
    }

    /// Ends the Run as `ending` says, once its Sinks hold what its run
    /// file committed (ADR 0026): [`RunEnd::end`] after
    /// [`Delivery::finish`], which swaps a `replace` Sink's Records in
    /// when the Run finished.
    ///
    /// # Cancel safety
    ///
    /// As [`Delivery::finish`]'s, then as [`RunEnd::end`]'s.
    pub(crate) async fn end(&self, ending: Ending) {
        self.sinks
            .finish(matches!(ending, Ending::Finished(_)))
            .await;
        self.end.end(ending).await;
    }

    /// The Run's admission under `settings`: [`goodfetch_engine::admission::of_run`]
    /// over its run file's writer, its clock, its entropy and the Politeness it
    /// shares, through the composition's gate.
    ///
    /// # Errors
    ///
    /// As [`goodfetch_engine::admission::of_run`].
    ///
    /// # Cancel safety
    ///
    /// As [`goodfetch_engine::admission::of_run`]'s.
    pub(crate) async fn admission(
        &self,
        settings: &Resolved,
    ) -> Result<Option<Admission>, AdmissionError> {
        let replaying = self.is_replaying();
        self.runs
            .open_admission(
                (&self.browser.state, self.browser.identity.clock()),
                &self.browser.entropy,
                &self.browser.politeness,
                settings,
                replaying,
            )
            .await
    }
}
