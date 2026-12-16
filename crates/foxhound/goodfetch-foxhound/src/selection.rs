//! Review and start of a selection of independent crawl Runs (`crawl.start`,
//! ADR 0081, #4832).
//!
//! Mirrors [`goodfetch_collie_client::RunSelection`] for Foxhound crawls:
//! pre-assigns distinct 26-character lowercase Crockford Base32 ULID [`RunId`]s
//! per position, snapshots `(selection_id, revision)` in
//! [`CrawlSelectionReview`] so any mutation rejects stale reviews unsent with
//! zero wire calls, preserves `detached` eligibility on code-free crawls,
//! isolates per-entry `settings`, `tags`, `limits`, `credentials`,
//! `session_name`, and `effect_approvals`, rechecks authorization right before
//! dispatch, and suppresses automatic transport replay (`no_resend`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::IntoFuture as _;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use goodfetch_collie_client::{
    DispatchDecision, DispatchFlag, Error, Limits, SelectionCancel, SelectionCore, StartOutcome,
    UnsentReason, verify_review_header,
};
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::run::{Recording, RunId, Tags};
use tokio::sync::Semaphore;

use crate::crawl::{CrawlId, target};
use crate::settings::Settings;
use crate::{CrawlRun, CrawlTarget, Foxhound, Seed};

/// Isolated configuration for one independent crawl Run inside a
/// [`CrawlSelection`].
#[derive(Clone, Debug)]
pub struct SelectedCrawlSpec {
    pub(crate) crawl_id: CrawlId,
    pub(crate) declared: Vec<String>,
    pub(crate) params: CrawlStartParams,
    /// Optional human-readable label displayed during review.
    pub label: Option<String>,
    /// Whether the crawl Run outlives the Connection (`detached` on a Daemon).
    pub detached: bool,
    /// Optional Checkpoint path on the engine's machine.
    pub checkpoint: Option<String>,
    /// Tags carried by this crawl Run.
    pub tags: Tags,
    /// Limits applied to this crawl Run.
    pub limits: Limits,
    /// Isolated per-Run settings.
    pub settings: Settings,
    /// Optional Response recording mode and path.
    pub recording: Option<Recording>,
    /// Run lifetime timeout: `None` inherits `timeout.run`, `Some(None)` sets
    /// `no_timeout()`, and `Some(Some(d))` sets `timeout(d)`.
    pub timeout: Option<Option<Duration>>,
    /// Isolated Session name bound to this entry.
    pub session_name: Option<String>,
    /// Isolated per-entry credential bindings or references.
    pub credentials: BTreeMap<String, String>,
    /// Isolated set of approved Effect names/scopes for this entry.
    pub effect_approvals: BTreeSet<String>,
}

impl SelectedCrawlSpec {
    /// Builds an isolated crawl entry from `crawl` (`&Crawl`,
    /// `CrawlDeclaration`, or `CrawlExtraction`) and `seeds`.
    ///
    /// # Errors
    ///
    /// Returns the same local validation error `start_crawl` would raise (for
    /// example, empty seeds or an unknown Label).
    pub fn new(
        crawl: impl CrawlTarget,
        seeds: impl IntoIterator<Item = Seed>,
    ) -> Result<Self, Error> {
        let target::Started {
            id,
            declared,
            params,
        } = target::Parts::parts(crawl, seeds.into_iter().collect());
        let params = params?;
        Ok(Self {
            crawl_id: id,
            declared,
            params,
            label: None,
            detached: false,
            checkpoint: None,
            tags: Tags::default(),
            limits: Limits::new(),
            settings: Settings::new(),
            recording: None,
            timeout: None,
            session_name: None,
            credentials: BTreeMap::new(),
            effect_approvals: BTreeSet::new(),
        })
    }

    /// Sets a review display label for this entry.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Preserves `detached` eligibility on `crawl.start`.
    #[must_use]
    pub fn detached(mut self, detached: bool) -> Self {
        self.detached = detached;
        self
    }

    /// Sets the Checkpoint path to resume from on the engine's machine.
    #[must_use]
    pub fn checkpoint(mut self, path: impl Into<String>) -> Self {
        self.checkpoint = Some(path.into());
        self
    }

    /// Sets the crawl Run's tags.
    #[must_use]
    pub fn tags(mut self, tags: Tags) -> Self {
        self.tags = tags;
        self
    }

    /// Sets the crawl Run's Limits.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the crawl Run's isolated settings.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording for this crawl Run.
    #[must_use]
    pub fn recording(mut self, recording: Recording) -> Self {
        self.recording = Some(recording);
        self
    }

    /// Bounds how long the crawl Run may last (`timeout.run`).
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(Some(timeout));
        self
    }

    /// Lets the crawl Run last as long as it takes (`timeout: null`).
    #[must_use]
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    /// Binds an isolated Session name to this entry.
    #[must_use]
    pub fn session_name(mut self, session_name: impl Into<String>) -> Self {
        self.session_name = Some(session_name.into());
        self
    }

    /// Sets the isolated credentials map and inserts one binding if desired.
    #[must_use]
    pub fn credentials(mut self, credentials: BTreeMap<String, String>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Inserts one isolated credential binding on this entry.
    #[must_use]
    pub fn credential(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.credentials.insert(key.into(), value.into());
        self
    }

    /// Replaces the isolated set of approved Effects for this entry.
    #[must_use]
    pub fn effect_approvals(
        mut self,
        approvals: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.effect_approvals = approvals.into_iter().map(Into::into).collect();
        self
    }

    /// Approves one Effect identifier/scope for this entry.
    #[must_use]
    pub fn approve_effect(mut self, effect: impl Into<String>) -> Self {
        self.effect_approvals.insert(effect.into());
        self
    }

    pub(crate) fn to_started(&self) -> target::Started {
        target::Started {
            id: self.crawl_id,
            declared: self.declared.clone(),
            params: Ok(self.params.clone()),
        }
    }
}

/// One selected crawl Run snapshot inside a [`CrawlSelectionReview`].
#[derive(Clone, Debug)]
pub struct PlannedCrawl {
    /// Zero-based position in the [`CrawlSelection`] when reviewed.
    pub position: usize,
    /// Distinct pre-assigned [`RunId`] shown before dispatch.
    pub run_id: RunId,
    /// Isolated crawl specification snapshotted at review time.
    pub spec: SelectedCrawlSpec,
}

/// Immutable review snapshot of the selected entries in a [`CrawlSelection`].
#[derive(Clone, Debug)]
pub struct CrawlSelectionReview {
    selection_id: String,
    revision: u64,
    planned: Vec<PlannedCrawl>,
}

impl CrawlSelectionReview {
    /// Identifier of the [`CrawlSelection`] this review came from.
    #[must_use]
    pub fn selection_id(&self) -> &str {
        &self.selection_id
    }

    /// Revision of the [`CrawlSelection`] when this review was created.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Selected entries in position order, each with its distinct planned
    /// [`RunId`] and isolated [`SelectedCrawlSpec`].
    #[must_use]
    pub fn planned(&self) -> &[PlannedCrawl] {
        &self.planned
    }

    /// Number of selected entries in this review.
    #[must_use]
    pub fn len(&self) -> usize {
        self.planned.len()
    }

    /// Whether zero entries are selected in this review.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.planned.is_empty()
    }
}

/// Editable selection of independent Foxhound crawl Runs reviewed before
/// dispatch (ADR 0081).
#[derive(Clone, Debug, Default)]
pub struct CrawlSelection {
    core: SelectionCore<SelectedCrawlSpec>,
}

goodfetch_collie_client::__impl_selection_core!(CrawlSelection, SelectedCrawlSpec);

impl CrawlSelection {
    /// Replaces the isolated Effect approvals for `position` and bumps
    /// [`Self::revision`].
    ///
    /// # Errors
    ///
    /// `invalid_params` if `position` is out of range.
    pub fn set_effect_approvals(
        &mut self,
        position: usize,
        approvals: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<(), Error> {
        let updated: BTreeSet<String> = approvals.into_iter().map(Into::into).collect();
        self.core
            .update_spec("selection.set_effect_approvals", position, |spec| {
                spec.effect_approvals = updated;
            })
    }

    /// Snapshots all currently selected crawl entries with
    /// `(selection_id, revision)` and their distinct planned [`RunId`]s.
    #[must_use]
    pub fn review(&self) -> CrawlSelectionReview {
        let planned = self
            .core
            .selected_entries()
            .map(|(position, run_id, spec)| PlannedCrawl {
                position,
                run_id: run_id.clone(),
                spec: spec.clone(),
            })
            .collect();
        CrawlSelectionReview {
            selection_id: self.core.selection_id().to_owned(),
            revision: self.core.revision(),
            planned,
        }
    }

    /// Checks that `review` matches this selection's `(selection_id, revision)`
    /// and carries distinct planned Run IDs.
    ///
    /// # Errors
    ///
    /// `invalid_params` when `review` is stale, from another selection, or
    /// contains duplicate planned Run IDs.
    pub fn verify_review(&self, review: &CrawlSelectionReview) -> Result<(), Error> {
        verify_review_header(
            self.core.selection_id(),
            self.core.revision(),
            &review.selection_id,
            review.revision,
            review.planned.iter().map(|entry| &entry.run_id),
        )
    }

    /// Starts every selected crawl Run in `review` over `foxhound` with
    /// automatic transport replay suppressed (`no_resend`).
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to this selection.
    pub async fn start(
        &self,
        review: &CrawlSelectionReview,
        foxhound: &Foxhound,
        options: StartCrawlSelectionOptions,
    ) -> Result<Vec<StartCrawlOutcome>, Error> {
        self.verify_review(review)?;
        if review.planned.is_empty() {
            return Ok(Vec::new());
        }
        let concurrency = options.max_concurrency.max(1);
        if concurrency == 1 {
            let mut outcomes = Vec::with_capacity(review.planned.len());
            for entry in &review.planned {
                outcomes.push(start_one_crawl(entry, foxhound, &options).await);
            }
            return Ok(outcomes);
        }

        let semaphore = Arc::new(Semaphore::new(concurrency));
        let options_ref = &options;
        let futures = review.planned.iter().map(|entry| {
            let semaphore = Arc::clone(&semaphore);
            async move {
                let permit = match options_ref.cancel.as_ref() {
                    Some(cancel) => {
                        if cancel.is_cancelled() {
                            None
                        } else {
                            semaphore.acquire_owned().await.ok()
                        }
                    }
                    None => semaphore.acquire_owned().await.ok(),
                };
                let Some(_permit) = permit else {
                    return StartCrawlOutcome::Unsent {
                        position: entry.position,
                        run_id: entry.run_id.clone(),
                        reason: UnsentReason::Cancelled,
                        error: None,
                    };
                };
                start_one_crawl(entry, foxhound, options_ref).await
            }
        });
        Ok(join_all(futures).await)
    }
}

type CrawlAuthorizeHook = Arc<dyn Fn(&PlannedCrawl) -> DispatchDecision + Send + Sync>;

/// Options governing dispatch of a reviewed [`CrawlSelection`].
#[derive(Clone)]
pub struct StartCrawlSelectionOptions {
    /// Maximum number of `crawl.start` calls dispatched concurrently (default
    /// `1`).
    pub max_concurrency: usize,
    /// Cooperative cancellation handle.
    pub cancel: Option<SelectionCancel>,
    /// Optional client-side wait/dispatch timeout for each `crawl.start` call.
    pub dispatch_timeout: Option<Duration>,
    authorize: Option<CrawlAuthorizeHook>,
}

impl Default for StartCrawlSelectionOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            cancel: None,
            dispatch_timeout: None,
            authorize: None,
        }
    }
}

impl fmt::Debug for StartCrawlSelectionOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartCrawlSelectionOptions")
            .field("max_concurrency", &self.max_concurrency)
            .field("cancel", &self.cancel)
            .field("dispatch_timeout", &self.dispatch_timeout)
            .field("has_authorize", &self.authorize.is_some())
            .finish()
    }
}

impl StartCrawlSelectionOptions {
    /// Creates default start options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets maximum concurrent `crawl.start` calls (`0` is clamped to `1`).
    #[must_use]
    pub fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency.max(1);
        self
    }

    /// Attaches a cooperative cancellation handle.
    #[must_use]
    pub fn cancel(mut self, cancel: SelectionCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Bounds the client wait for each `crawl.start` call.
    #[must_use]
    pub fn dispatch_timeout(mut self, timeout: Duration) -> Self {
        self.dispatch_timeout = Some(timeout);
        self
    }

    /// Registers a pre-dispatch authorization and Effect-approval recheck hook.
    #[must_use]
    pub fn authorize<F>(mut self, authorize: F) -> Self
    where
        F: Fn(&PlannedCrawl) -> DispatchDecision + Send + Sync + 'static,
    {
        self.authorize = Some(Arc::new(authorize));
        self
    }

    pub(crate) fn check_authorize(&self, planned: &PlannedCrawl) -> DispatchDecision {
        match &self.authorize {
            Some(hook) => hook(planned),
            None => DispatchDecision::Allow,
        }
    }
}

/// Independent per-entry outcome reported by starting a reviewed
/// [`CrawlSelection`].
pub type StartCrawlOutcome = StartOutcome<CrawlRun>;

async fn start_one_crawl(
    planned: &PlannedCrawl,
    foxhound: &Foxhound,
    options: &StartCrawlSelectionOptions,
) -> StartCrawlOutcome {
    if options
        .cancel
        .as_ref()
        .is_some_and(SelectionCancel::is_cancelled)
    {
        return StartCrawlOutcome::Unsent {
            position: planned.position,
            run_id: planned.run_id.clone(),
            reason: UnsentReason::Cancelled,
            error: None,
        };
    }
    if let DispatchDecision::Deny(reason) = options.check_authorize(planned) {
        return StartCrawlOutcome::Unsent {
            position: planned.position,
            run_id: planned.run_id.clone(),
            reason,
            error: None,
        };
    }

    let dispatched = DispatchFlag::new();
    let mut builder = foxhound
        .start_crawl_from_started(planned.spec.to_started())
        .run_id(&planned.run_id)
        .tags(planned.spec.tags.clone())
        .limits(planned.spec.limits.clone())
        .settings(planned.spec.settings.clone())
        .no_resend()
        .on_dispatch(dispatched.clone());
    if planned.spec.detached {
        builder = builder.detached();
    }
    if let Some(checkpoint) = &planned.spec.checkpoint {
        builder = builder.checkpoint(checkpoint.clone());
    }
    if let Some(recording) = &planned.spec.recording {
        builder = builder.recording(recording.clone());
    }
    match planned.spec.timeout {
        Some(Some(timeout)) => builder = builder.timeout(timeout),
        Some(None) => builder = builder.no_timeout(),
        None => {}
    }
    if let Some(timeout) = options.dispatch_timeout {
        builder = builder.dispatch_timeout(timeout);
    }

    let result = builder.into_future().await;
    StartCrawlOutcome::from_result(
        planned.position,
        planned.run_id.clone(),
        result,
        dispatched.is_marked(),
    )
}

/// C-SEND-SYNC: crawl selection types move across threads freely (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<SelectedCrawlSpec>();
    send_sync_static::<PlannedCrawl>();
    send_sync_static::<CrawlSelectionReview>();
    send_sync_static::<CrawlSelection>();
    send_sync_static::<StartCrawlSelectionOptions>();
    send_sync_static::<StartCrawlOutcome>();
};
