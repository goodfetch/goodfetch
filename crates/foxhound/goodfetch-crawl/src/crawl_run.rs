//! A crawl's record of its live Run (ADR 0145): the Run's identity and the
//! powers the crawl uses, taken once from the Run the registry hands the
//! crawl as it starts or resumes it, with the gate in admission the
//! composition passes in. Each of the crawl's functions takes the record,
//! or only the identity or the one power it uses. The record also carries
//! the page crate's record of the same Run, which the fetch tier's
//! interfaces take.

use std::collections::BTreeSet;
use std::sync::Arc;

use goodfetch_engine::admission::{self, Admission, AdmissionError, Gates};
use goodfetch_engine::entropy::RunEntropy;
use goodfetch_engine::governor::RunGovernor;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::politeness::RunPoliteness;
use goodfetch_engine::robots_txt::OwnCopies;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunState;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{
    CleanUpRefresher, Ending, Progress, ReportWarnings, RunEnd, RunKeys, RunParts, Switched,
};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::BrowserRun;
use goodfetch_protocol::run::{EndingError, RunKind};
use goodfetch_sink::{Delivery, Sinks};

/// A crawl's record of its live Run, which its delivery, its attempts and
/// the calls that reach the live crawl share.
pub(crate) struct CrawlRun {
    /// Its identity.
    pub(crate) identity: RunIdentity,
    /// Its run file's writer.
    pub(crate) state: RunState,
    /// Its charging.
    pub(crate) charging: RunCharging,
    /// Its Secrets and data key.
    pub(crate) keys: RunKeys,
    /// Its Run report's warnings.
    pub(crate) warnings: ReportWarnings,
    /// Its end, with whether `run.finish` let it finish.
    pub(crate) end: RunEnd,
    /// Its part of the Resource governor.
    pub(crate) governor: RunGovernor,
    /// Its entropy.
    pub(crate) entropy: RunEntropy,
    /// The Politeness it shares.
    pub(crate) politeness: RunPoliteness,
    /// Its progress.
    pub(crate) progress: Progress,
    /// Its Run trace.
    pub(crate) trace: RunTrace,
    /// Its own robots.txt copies.
    pub(crate) own_robots_txt: OwnCopies,
    /// The gate in admission the composition passes in, if any.
    gates: Option<Arc<dyn Gates>>,
    /// The page crate's record of the Run, which the fetch tier's
    /// interfaces take.
    pub(crate) browser: Arc<BrowserRun>,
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
        let run = Self::of(
            parts,
            context,
            (sinks, settings),
            declared_datasets,
            own_sinks,
        );
        let Err(error) = run.sinks.start().await else {
            if let Some(warc) = &run.warc {
                let folder = warc.folder().to_owned();
                let critical = run
                    .runs
                    .watch_essential_folder(
                        run.identity.id().clone(),
                        folder.clone(),
                        goodfetch_engine::StorageHolds::from_shared_type(
                            &goodfetch_protocol::foxhound::warc::WARC_SAMPLED_FOLDER,
                        ),
                    )
                    .await;
                if critical {
                    tracing::warn!(
                        run_id = %run.identity.id(),
                        folder = %folder.display(),
                        "WARC output filesystem is at critical storage; stopping Run resumably"
                    );
                } else {
                    match run.state.read(crate::warc::read_committed).await {
                        Ok(committed) => {
                            let now = run.identity.clock().wall();
                            let id_seed = run.entropy.fork().await.next_u64();
                            let config = warc.output_config(
                                run.identity.id().clone(),
                                now,
                                id_seed,
                                committed,
                            );
                            if let Err(error) = run.trace.warc_configure(config).await {
                                tracing::warn!(
                                    %error,
                                    run_id = %run.identity.id(),
                                    folder = %folder.display(),
                                    "WARC output initialization failed; stopping Run resumably"
                                );
                                run.storage_failed(folder).await;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                run_id = %run.identity.id(),
                                "could not read committed WARC state; stopping Run resumably"
                            );
                            run.storage_failed(folder).await;
                        }
                    }
                }
            }
            goodfetch_dataset::start_retention_pruning(settings, run.state.clone(), &run.identity);
            return Ok(run);
        };
        run.end(Ending::Failed(EndingError {
            code: error.code().to_owned(),
            message: error.message().to_owned(),
            details: error.details().cloned().unwrap_or_default(),
        }))
        .await;
        Err(error)
    }

    /// The record of the Run whose `parts` the registry handed the crawl
    /// in `context`, delivering to the Sinks of `sinks` its `settings`
    /// name, which [`CrawlRun::started`] starts.
    fn of(
        parts: &RunParts,
        context: &CallContext,
        (sinks, settings): (Sinks, &Resolved),
        declared_datasets: Option<&BTreeSet<String>>,
        own_sinks: &BTreeSet<String>,
    ) -> Arc<Self> {
        let host = goodfetch_sink::DeliveryHost {
            daemon: context
                .is_daemon()
                .then(|| Arc::clone(context.engine().owner())),
            http_listener_origin: context.engine().http_listener_origin().map(str::to_owned),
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
            identity: parts.identity.clone(),
            state: parts.state.clone(),
            charging: parts.charging.clone(),
            keys: parts.keys.clone(),
            warnings: parts.warnings.clone(),
            end: parts.end.clone(),
            governor: parts.governor.clone(),
            entropy: parts.entropy.clone(),
            politeness: parts.politeness.clone(),
            progress: parts.progress.clone(),
            trace: parts.trace.clone(),
            own_robots_txt: parts.own_robots_txt.clone(),
            gates: context.runs().admission_gates().cloned(),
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
            self.keys.secrets().mask().clone(),
            self.identity.clock(),
            self.identity.owner().state_owner(),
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
        match self.trace.warc_append(exchanges).await {
            Ok(touched) => Ok(touched),
            Err(error) => {
                let folder = warc.folder().to_owned();
                tracing::warn!(
                    %error,
                    run_id = %self.identity.id(),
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
        if let Err(error) = self.trace.warc_rollback().await {
            let folder = warc.folder().to_owned();
            tracing::warn!(
                %error,
                run_id = %self.identity.id(),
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
            .run_storage_failed(self.identity.id().clone(), folder)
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

    /// The Run's admission under `settings`: [`admission::of_run`] over its
    /// run file's writer, its clock, its entropy and the Politeness it
    /// shares, through the composition's gate.
    ///
    /// # Errors
    ///
    /// As [`admission::of_run`].
    ///
    /// # Cancel safety
    ///
    /// As [`admission::of_run`]'s.
    pub(crate) async fn admission(
        &self,
        settings: &Resolved,
    ) -> Result<Option<Admission>, AdmissionError> {
        let replaying = self
            .browser
            .engine
            .recordings()
            .is_replaying(self.identity.id());
        admission::of_run(
            self.gates.as_ref(),
            (&self.state, self.identity.clock()),
            &self.entropy,
            &self.politeness,
            settings,
            replaying,
        )
        .await
    }
}
