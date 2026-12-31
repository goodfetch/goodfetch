//! Shared crawl runtime handle and M5 partition handoff facade (ADRs 0054,
//! 0087, 0140, and 0142).
//!
//! Separated from `start` so `retry` and `batch` can reopen and spawn resumed
//! crawls directly without importing `crate::start` or inverting control
//! through an `Arc<dyn Fn>` spawner (ADR 0126).

use std::collections::BTreeSet;
use std::sync::Arc;

use goodfetch_engine::settings::RunSettings;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{RUN_NOT_FOUND, RunDetails, RunId};
use goodfetch_sink::Sinks;
use tokio::sync::mpsc::OwnedPermit;

use crate::code_free;
use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::feed_staging::{self, FeedRowSource};
use crate::partition::{DomainHandoffSnapshot, PartitionRouter, TransferredCrawlRequest};
use crate::redeclare::{BoundDelivery, Redeclared};
use crate::run_state;
use crate::serving::{Crawls, OpeningGuard};

/// A place in a live Partition's mailbox for a hold on incoming domains.
/// Dropping it unused releases the place without fencing any domain.
pub struct IncomingHold {
    run_id: RunId,
    permit: OwnedPermit<run_state::Message>,
}

impl IncomingHold {
    /// Queues the incoming fence on the Partition delivery actor before
    /// returning so `Admission`, `PartitionHandoffs`, `Invariants`, and the
    /// durable SQLite sentinel update in one actor turn. Call this after
    /// writing the map and before routing any work through it (ADR 0054,
    /// #5204).
    ///
    /// # Errors
    ///
    /// The future reports `run_not_found` if the Partition closes before
    /// acknowledging the hold, or the actor's Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future, even before its first poll, only abandons the
    /// acknowledgement. The queued hold still executes atomically on the
    /// Partition delivery actor.
    pub fn commit(
        self,
        domains: Vec<String>,
    ) -> impl Future<Output = Result<(), CallError>> + Send + 'static {
        let held = run_state::Asking::hold_incoming_domains(self.permit, domains);
        async move {
            held.await.map_err(|error| {
                map_handoff_state_error(&self.run_id, "hold incoming domains", &error)
            })
        }
    }
}

/// Shared runtime handle for Foxhound's crawl contribution, allowing
/// `goodfetch-partitioned-crawl` to start Partition Runs, route forwarded links
/// through Run-state admission, flush Run-state batches before handoff, and
/// re-attach Partition routers on resume (ADRs 0054, 0087 and 0140).
#[derive(Clone)]
pub struct CrawlRuntime {
    pub(crate) crawls: Crawls,
    pub(crate) tiers: FetchTiers,
    pub(crate) sinks: Sinks,
    pub(crate) redeclared: Redeclared,
    pub(crate) pages: code_free::Pages,
    pub(crate) feed_row_source: FeedRowSource,
}

impl Default for CrawlRuntime {
    fn default() -> Self {
        Self::new(FetchTiers::new(), Sinks::new())
    }
}

impl CrawlRuntime {
    /// Creates a new crawl runtime bound to `tiers` and `sinks`.
    #[must_use]
    pub fn new(tiers: FetchTiers, sinks: Sinks) -> Self {
        let feed_row_source = feed_staging::default_feed_row_source(tiers.clone());
        Self {
            crawls: Crawls::default(),
            tiers,
            sinks,
            redeclared: Redeclared::default(),
            pages: code_free::Pages::default(),
            feed_row_source,
        }
    }

    pub(crate) fn crawls(&self) -> &Crawls {
        &self.crawls
    }

    pub(crate) fn redeclared(&self) -> &Redeclared {
        &self.redeclared
    }

    /// Synchronously installs the driver's opening barrier and spawns
    /// `drive_resumed_crawl` with any explicitly bound redeclarations (#5205).
    pub(crate) fn spawn_resumed_crawl(
        &self,
        run: goodfetch_engine::runs::RunParts,
        context: CallContext,
        settings: RunSettings,
        bound: Option<BoundDelivery>,
    ) {
        let identity = run.identity.clone();
        identity.spawn(self.drive_resumed_crawl_future(run, context, settings, bound));
    }

    pub(crate) fn drive_resumed_crawl_future(
        &self,
        run: goodfetch_engine::runs::RunParts,
        context: CallContext,
        settings: RunSettings,
        bound: Option<BoundDelivery>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let crawls = self.crawls.clone();
        let tiers = self.tiers.clone();
        let sinks = self.sinks;
        let feed_row_source = Arc::clone(&self.feed_row_source);
        let opening = crawls.begin_opening(run.identity.id().clone());
        Box::pin(drive_resumed_crawl(ResumedCrawlArgs {
            run,
            context,
            settings,
            sinks,
            bound,
            crawls,
            tiers,
            opening,
            feed_row_source,
        }))
    }

    /// Replaces the [`FeedRowSource`] used to parse feed responses into staged
    /// Dataset Records when `crawl.feed_dataset` is set.
    #[must_use]
    pub fn with_feed_row_source(mut self, source: FeedRowSource) -> Self {
        self.feed_row_source = source;
        self
    }

    /// Admits transferred Crawl requests forwarded from another Partition
    /// through this Partition's Run-state admission with its Run invariants
    /// (one actor round trip, enforcing Scope, Bounds, and deduplication;
    /// ADRs 0054, 0093, and 0140 F3).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live on this engine, or any
    /// admission error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may still leave queued requests admitted by the live
    /// Run-state actor.
    pub async fn admit_forwarded(
        &self,
        run_id: &RunId,
        requests: Vec<TransferredCrawlRequest>,
    ) -> Result<usize, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        match live.asking.admit_forwarded(requests).await {
            Ok(Ok(count)) => Ok(count),
            Ok(Err(refused)) => Err(refused),
            Err(error) => Err(map_handoff_state_error(
                run_id,
                "admit forwarded links",
                &error,
            )),
        }
    }

    /// Flushes the current Run-state batch of live Partition `run_id` (required
    /// before a Partition handoff, 2026-11-07 Foxhound refactor amendment).
    ///
    /// # Errors
    ///
    /// `run_not_found` when not live, or a run-state flush error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the seal confirmation; the seal
    /// request already sent to the Run-state actor may still complete.
    pub async fn flush_run_state(&self, run_id: &RunId) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.run.state().seal().await.map_err(|error| {
            CallError::protocol(
                ProtocolFailure::InternalError,
                format!("failed to flush Run state for `{run_id}`: {error}"),
            )
        })
    }

    /// Registers `router` for `run_id` so resuming `run_id` re-attaches it.
    pub fn register_router(&self, run_id: RunId, router: Arc<dyn PartitionRouter>) {
        self.crawls.register_router(run_id, router);
    }

    /// Returns the current run epoch of live Partition `run_id`, if live.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read lookup.
    pub async fn live_run_epoch(&self, run_id: &RunId) -> Option<u64> {
        self.crawls
            .live(run_id)
            .await
            .map(|live| live.run.state().epoch())
    }

    /// Returns the run folder of live Partition `run_id`, if live.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read lookup.
    pub async fn live_folder(&self, run_id: &RunId) -> Option<std::path::PathBuf> {
        self.crawls
            .live(run_id)
            .await
            .map(|live| live.run.identity().folder().to_path_buf())
    }

    /// Returns whether Partition `run_id` is currently live on this engine.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: performs only a read lookup.
    pub async fn is_live(&self, run_id: &RunId) -> bool {
        self.crawls.live(run_id).await.is_some()
    }

    /// Synchronously fences `domains` on live Partition `run_id` so no new
    /// request for them is admitted before draining begins (ADR 0054).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for acknowledgement; the fence command
    /// already queued on the Partition actor may still take effect.
    pub async fn fence_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .fence_domains(domains)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "fence domains", &error))
    }

    /// Fences `domains` on live Partition `run_id`, waits for their in-flight
    /// requests to end, seals the current Run-state batch, and exports their
    /// pending URLs, seen fingerprints and per-domain state without deleting
    /// source rows until [`Self::commit_drained_domain`] runs post-ack (ADR
    /// 0054, ADR 0142, #4475).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe: dropping the future after the command is sent may
    /// leave the domains fenced or draining out without returning their
    /// handoff snapshots to the caller.
    pub async fn fence_and_drain_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<Vec<DomainHandoffSnapshot>, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .fence_and_drain_domains(domains)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "drain domains", &error))
    }

    /// Seals the open Run-state batch on live Partition `run_id` and returns
    /// every distinct domain key currently held in memory or persisted in its
    /// run file (ADRs 0054 and 0142).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the domain list; the seal already
    /// queued on the Partition actor may still complete.
    pub async fn seal_and_list_domains(&self, run_id: &RunId) -> Result<Vec<String>, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .seal_and_list_domains()
            .await
            .map_err(|error| map_handoff_state_error(run_id, "list domains", &error))
    }

    /// Reserves a place for an incoming hold before writing a Partition map.
    /// Returns `None` if this engine has no live Partition for `run_id`.
    ///
    /// # Errors
    ///
    /// `run_not_found` if the Partition closes while waiting for a place.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future or the unused reservation leaves all domains
    /// unchanged.
    pub async fn reserve_incoming_hold(
        &self,
        run_id: &RunId,
    ) -> Result<Option<IncomingHold>, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Ok(None);
        };
        let permit =
            live.asking.reserve_incoming_hold().await.map_err(|error| {
                map_handoff_state_error(run_id, "hold incoming domains", &error)
            })?;
        Ok(Some(IncomingHold {
            run_id: run_id.clone(),
            permit,
        }))
    }

    /// Fences incoming `domains` on live Partition `run_id` until their
    /// handoff is acknowledged (ADR 0054).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future while waiting for a place leaves the domains
    /// unchanged. Once queued, the hold survives cancellation.
    pub async fn hold_incoming_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        let Some(hold) = self.reserve_incoming_hold(run_id).await? else {
            return Err(partition_not_live(run_id));
        };
        hold.commit(domains).await
    }

    /// Installs one moving domain's pending URLs, seen fingerprints and
    /// per-domain state on live Partition `run_id` while keeping the domain
    /// fenced until unfenced after acknowledgement (ADR 0054).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for the count; the queued install
    /// command may still commit the domain snapshot on the Partition actor.
    pub async fn install_domain_handoff(
        &self,
        run_id: &RunId,
        snapshot: DomainHandoffSnapshot,
    ) -> Result<usize, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .install_domain_handoff(snapshot)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "install domain handoff", &error))
    }

    /// Lifts the handoff fence on `domains` on live Partition `run_id` once
    /// the handoff has been acknowledged (ADR 0054, #5204).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future before enqueueing leaves SQLite,
    /// `Invariants`, `PartitionHandoffs`, and `Admission` untouched; dropping
    /// after enqueueing only drops the reply channel while the delivery actor
    /// applies the full transition atomically in one turn.
    pub async fn unfence_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .unfence_domains(domains)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "unfence domains", &error))
    }

    /// Activates `domain_key` on live Partition `run_id` once its incoming
    /// handoff or `runs adopt` completes: atomically deletes both durable
    /// `__goodfetch_held_incoming` and any stale older-epoch
    /// `__goodfetch_draining_out` sentinels in one SQLite write, clears both
    /// in-memory fences on `Invariants`, and unfences `domain_key` in the
    /// delivery loop (#4512, #5204).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor executes the full activation atomically in one turn.
    pub async fn activate_domain(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .activate_domain(domain_key)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "activate domain", &error))
    }

    /// Clears only a stale `draining_out` fence (`__goodfetch_draining_out` and
    /// `invariants.draining_out`) for `domain_key` on live Partition `run_id`
    /// WITHOUT deleting live `work_items`, `visited`, `payloads`, or user
    /// `partition_domain_state` (used when `domain_key` was reassigned or
    /// re-adopted back to `run_id` at a newer epoch before older-epoch
    /// withdrawn-target cleanup ran, #4512, #5204). When
    /// `preserve_held_incoming` is `false`, also unfences `domain_key` in the
    /// delivery loop so it resumes leasing immediately.
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor completes the transition atomically in one turn.
    pub async fn clear_draining_out_domain(
        &self,
        run_id: &RunId,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .clear_draining_out_domain(domain_key, preserve_held_incoming)
            .await
            .map_err(|error| {
                map_handoff_state_error(run_id, "clear stale draining_out domain", &error)
            })
    }

    /// Persists the durable `__goodfetch_draining_out` sentinel in
    /// `partition_domain_state` on live source Partition `run_id` before the
    /// receiving Partition activates `domain_key`, closing the crash/resume
    /// `NoConcurrentFetch` window between receiver activation and source row
    /// cleanup (#4475, #4502, #5204).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor writes the sentinel and updates `Invariants` and
    /// `Admission` atomically in one turn.
    pub async fn mark_draining_out_durable(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .mark_draining_out_durable(domain_key)
            .await
            .map_err(|error| {
                map_handoff_state_error(run_id, "persist durable draining_out fence", &error)
            })
    }

    /// Rolls back `draining_out` on surviving live source Partition `run_id`
    /// when a live handoff fails pre-activation or returns `acked: false`:
    /// clears any durable `__goodfetch_draining_out` sentinel, clears
    /// in-memory `draining_out`, and unfences `domains` in the delivery loop
    /// (even if clearing the SQLite sentinel fails after a failed pre-activation
    /// write) so the surviving Partition resumes crawling them instead of
    /// deadlocking in `Lifecycle::Running` (#4475, #5204).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor executes the full rollback atomically in one turn.
    pub async fn rollback_drained_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        if domains.is_empty() {
            return Ok(());
        }
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .rollback_drained_domains(domains)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "rollback drained domains", &error))
    }

    /// Commits a previously drained domain's source-side deletion on live
    /// Partition `run_id` after the receiving Partition durably acknowledged
    /// and activated the handoff (#4475, #5204): deletes pending `work_items`,
    /// `payloads`, pending `visited`, and `partition_domain_state` (including
    /// `__goodfetch_draining_out`), updates `request_counts`, evicts deleted
    /// pending visits from in-memory `UnwrittenVisits`, lifts the draining-out
    /// fence, drops the domain from `Admission` and pending caches, and wakes
    /// the delivery loop so an emptied Partition can finish.
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor completes the full deletion and cache update atomically
    /// in one turn.
    pub async fn commit_drained_domain(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        self.commit_drained_domain_inner(run_id, domain_key, false)
            .await
    }

    /// Like [`Self::commit_drained_domain`], except any newer-epoch
    /// `held_incoming` fence (durable `__goodfetch_held_incoming` sentinel,
    /// `invariants.held_incoming`, and delivery-loop `handoffs.held_incoming`
    /// and `Admission` fence) is preserved so older-epoch withdrawn-target
    /// cleanup never exposes a domain still awaiting adoption (#4512, #5204).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping before enqueueing leaves all stores untouched;
    /// dropping after enqueueing only drops the reply channel while the
    /// delivery actor completes the full transition atomically in one turn.
    pub async fn commit_drained_domain_preserving_held(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        self.commit_drained_domain_inner(run_id, domain_key, true)
            .await
    }

    async fn commit_drained_domain_inner(
        &self,
        run_id: &RunId,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        live.asking
            .commit_drained_domain(domain_key, preserve_held_incoming)
            .await
            .map_err(|error| map_handoff_state_error(run_id, "commit drained domain", &error))
    }
}

struct ResumedCrawlArgs {
    run: goodfetch_engine::runs::RunParts,
    context: CallContext,
    settings: RunSettings,
    sinks: Sinks,
    bound: Option<BoundDelivery>,
    crawls: Crawls,
    tiers: FetchTiers,
    opening: OpeningGuard,
    feed_row_source: FeedRowSource,
}

async fn drive_resumed_crawl(args: ResumedCrawlArgs) {
    let ResumedCrawlArgs {
        run,
        context,
        settings,
        sinks,
        mut bound,
        crawls,
        tiers,
        opening,
        feed_row_source,
    } = args;
    // A resumed copy probes its Sinks again (ADR 0026): one that no longer
    // meets the Run's minimum ends it. Derive effective declared Datasets from
    // the winning token-owned redeclared Datasets when present, falling back to
    // persisted declarations only when no redeclared Datasets were attached
    // (such as `run.resume` or un-redeclared retry reopens), so inherited Sinks
    // targeting newly added Datasets stay active while genuinely undeclared
    // Datasets stay inactive (ADR 0103).
    let (redeclared_datasets, effective_own_sinks) = bound
        .as_ref()
        .map_or((None, BTreeSet::new()), BoundDelivery::sink_inputs);
    let declared_datasets: Option<BTreeSet<String>> = match redeclared_datasets {
        Some(datasets) => Some(datasets),
        None => match run.state.read(goodfetch_dataset::Declarations::read).await {
            Ok(declarations) => Some(
                declarations
                    .declarations()
                    .iter()
                    .map(|declaration| declaration.name.clone())
                    .collect(),
            ),
            Err(error) => {
                tracing::warn!(%error, run_id = %run.identity.id(), "resumed crawl could not read declared Datasets before starting Sinks");
                None
            }
        },
    };
    let (run, hooks) = match CrawlRun::started_with(
        &run,
        &context,
        (sinks, settings.resolved()),
        declared_datasets.as_ref(),
        &effective_own_sinks,
        |state| {
            let bound = bound.take();
            async move {
                match bound {
                    Some(bound) => bound.record(&state).await,
                    None => Vec::new(),
                }
            }
        },
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            if let Some(bound) = bound {
                bound.restore();
            }
            tracing::warn!(%error, run_id = %run.identity.id(), "the resumed crawl's Sinks were refused");
            return;
        }
    };
    // Boxed: the resumed delivery's future is large.
    Box::pin(delivery::resume(
        delivery::Launch {
            run,
            context,
            settings,
            crawls,
            tiers,
            feed_row_source,
        },
        hooks,
        opening,
    ))
    .await;
}

fn partition_not_live(run_id: &RunId) -> CallError {
    CallError::new(
        &RUN_NOT_FOUND,
        format!("Partition Run `{run_id}` is not live on this Group member."),
        &RunDetails {
            run_id: run_id.clone(),
            path: None,
        },
    )
}

pub(crate) fn map_handoff_state_error(
    run_id: &RunId,
    action: &str,
    error: &run_state::StateError,
) -> CallError {
    if matches!(
        error,
        run_state::StateError::Closed
            | run_state::StateError::RunFile(goodfetch_engine::run_state::RunStateError::Closed)
    ) {
        partition_not_live(run_id)
    } else {
        CallError::protocol(
            ProtocolFailure::InternalError,
            format!("failed to {action} on `{run_id}`: {error}"),
        )
    }
}
