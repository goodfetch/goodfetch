//! `crawl.start` and Foxhound's crawl contribution (ADRs 0028, 0087, 0093
//! and 0102): the start resolves the Run's settings, refused before the Run
//! begins, begins a crawl's Run through the engine's Runs, its scope and
//! bounds recorded and each seed admitted by the Frontier, under the Run's
//! domain policy (`setting_invalid` for an entry that is no host), as its first work items,
//! and each seed's answer kept, in the transaction that records the Run, and hands the Run
//! to its delivery on the starting Connection's Client. A start whose
//! every seed was refused still starts, and its Run finishes at once; one
//! whose `fetch.tier` forces a tier this engine does not build is refused
//! with `capability_unavailable` (spec #579). A
//! Run ID that names a crawl of the same seeds returns it as it is; one of
//! other seeds, or of a Run that is no crawl, fails with `run_conflict`.
//! The crawl's Datasets, refused with `dataset_duplicate` or
//! `dataset_key_invalid` before the Run begins, its Labels and
//! `crawl.payload.max_size` are recorded with the Run, and a seed whose Payload does not fit them fails the start with
//! `payload_invalid` before the Run begins, and a seed or a sitemap rule
//! naming a Label the crawl does not declare with `label_unknown` (ADR
//! 0093); under a Run ID that names a Run, whose seeds are not checked
//! again, a pending request of a Label the crawl no longer declares
//! refuses the start with `label_unknown`, and a Label whose Payload schema
//! changed under a pending Payload that fails it with
//! `payload_schema_changed`, before any work (ADRs 0082 and 0102). A Label whose
//! settings can never be served is refused with `setting_not_applicable`
//! before the Run begins (ADRs 0110 and 0120), and which requests keep
//! their URLs' fragments is recorded with the Run, so a start under its ID
//! that changes `crawl.keep_url_fragment` is refused with
//! `setting_not_applicable`. Such a start that drops a Dataset holding
//! Records is refused with `dataset_unknown`, and one that changes its key
//! with `dataset_key_invalid` (ADR 0103); its declarations, its Labels and
//! a code-free crawl's extraction among them, are recorded when the Run
//! resumes. A tag only the Daemon's scheduler sets is refused with
//! `invalid_params`, and a `detached` start of a crawl the program serves,
//! by its handler or a Hook, or on an engine that is no Daemon, with
//! `detach_unsupported`, before the Run begins; a code-free crawl started
//! detached on a Daemon outlives its Connection.
//!
//! Size: one concern — `crawl.start`'s admission, settings/schema validation,
//! Checkpoint resume, and handoff into the crawl delivery loop.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use goodfetch_dataset::{Began, Datasets};
use goodfetch_engine::admission::Keys;
use goodfetch_engine::audit::Origin;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run::{
    InProgram, ResumeSource, StartLimits, check_detached_resolved, checkpoint_interval,
    client_start_preflight, resume_run, run_error, run_id, run_layer, settings_error, start_error,
};
use goodfetch_engine::run_state::run_row;
use goodfetch_engine::runs::{
    CheckpointRead, Driving, EndedBy, FromCheckpoint, Initialize, RunError, Start, StartError,
    Started,
};
use goodfetch_engine::settings::{Opening, Resolved, RunSettings};
use goodfetch_engine::{CallContext, CallError, Contribution, Handler};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_protocol::audit::Actor;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::batch::{BATCH_START, BatchStartParams, BatchStarted};
use goodfetch_protocol::foxhound::continuous::{
    CRAWL_CONTINUOUS, CRAWL_SYNDICATION_WEBSUB_MODE, WEBSUB_LISTENER_REQUIRED, WebSubMode,
};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_KEEP_ALIVE, CRAWL_SERVE, CRAWL_START, CrawlStartParams, CrawlStarted, LabelDeclaration,
    Seed,
};
use goodfetch_protocol::foxhound::frontier::{
    CRAWL_TRAP_LINKS_AVOID, Enqueued, PAYLOAD_SCHEMA_CHANGED,
};
use goodfetch_protocol::foxhound::hook::CrawlHookDeclaration;
use goodfetch_protocol::foxhound::read::{CRAWL_READ, CrawlReadParams, CrawlReadResult};
use goodfetch_protocol::foxhound::settings::{
    FEATURE_SWITCHED_OFF, PROVENANCE_LOG, SWITCHED_OFF_FEATURES,
};
use goodfetch_protocol::http_listener::PUBLIC_URL as HTTP_LISTENER_PUBLIC_URL;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::warning::PERSONAL_DATA_NOTICE as PERSONAL_DATA_WARNING;
use goodfetch_protocol::run::{
    Lifecycle, RUN_NOT_FOUND, RunDetails, RunId, RunKind, RunParams, RunReport, RunStarted,
    RunWarning, StartInput, StartedAs,
};
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer, TIMEOUT_RUN, WeakenedSetting};
use goodfetch_protocol::site_preferences::{
    PERSONAL_DATA_KEYWORD, PERSONAL_DATA_NOTICE as PERSONAL_DATA_AUDIT, SITE_PREFERENCES_PURPOSE,
};
use goodfetch_sink::Sinks;
use tokio::sync::mpsc::OwnedPermit;

use crate::batch;
use crate::batch_ledger;
use crate::code_free::{self, CodeFree, CodeFreeCrawl};
use crate::crawl_run::CrawlRun;
use crate::delivery;
use crate::direct_read;
use crate::enqueue;
use crate::hooks;
use crate::invariants::Invariants;
use crate::labels;
use crate::outcomes;
use crate::partition::{MembershipWriter, PartitionRouter, PartitionStartOptions};
use crate::policy::crawl_domain_policy;
use crate::push;
use crate::redeclare::Redeclared;
use crate::retry;
use crate::run_state;
use crate::seeding;
use crate::servable;
use crate::serving::{Crawls, OpeningGuard};
use crate::tier_choice::{self, TierChoices};
use crate::work_items::{self, CheckedSeed};

/// Callback invoked when a crawl starts or resumes with its [`CallContext`] so
/// sibling contributions (such as `goodfetch-partitioned-crawl`) can capture
/// host engine handles during auto-resume on Daemon restart (#4504).
pub type CallContextObserver = Arc<dyn Fn(&RunId, &CallContext) + Send + Sync>;

/// A place in a live Partition's mailbox for a hold on incoming domains.
/// Dropping it unused releases the place without fencing any domain.
pub struct IncomingHold {
    run_id: RunId,
    invariants: Invariants,
    permit: OwnedPermit<run_state::Message>,
}

impl IncomingHold {
    /// Marks `domains` as held and queues their fence on the Partition actor
    /// before returning. Call this after writing the map and before routing
    /// any work through it (ADR 0054).
    ///
    /// # Errors
    ///
    /// The future reports `run_not_found` if the Partition closes before
    /// acknowledging the hold, or the actor's Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future, even before its first poll, only abandons the
    /// acknowledgement. The hold remains in force.
    pub fn commit(
        self,
        domains: Vec<String>,
    ) -> impl Future<Output = Result<(), CallError>> + Send + 'static {
        self.invariants.mark_held_incoming(&domains);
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
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    redeclared: Redeclared,
    pages: code_free::Pages,
    context_observer: Arc<OnceLock<CallContextObserver>>,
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
        Self {
            crawls: Crawls::default(),
            tiers,
            sinks,
            redeclared: Redeclared::default(),
            pages: code_free::Pages::default(),
            context_observer: Arc::new(OnceLock::new()),
        }
    }

    /// Registers a [`CallContextObserver`] notified whenever a crawl resumes
    /// through the engine's driver (including automatic group Run resume on
    /// Worker Daemon restart before any local RPC arrives, #4504).
    pub fn on_call_context(&self, observer: CallContextObserver) {
        let _ = self.context_observer.set(observer);
    }

    /// Starts one Partition Run of a Partitioned crawl with its own
    /// [`PartitionStartOptions`] (`extra_limit_scopes`, `PartitionRouter`,
    /// membership persistence hook, and optional empty initial seeds).
    ///
    /// # Errors
    ///
    /// Any start refusal from `crawl.start`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it resolves may leave the Partition Run
    /// partially initialized or already started on the engine.
    pub async fn start_partition(
        &self,
        params: CrawlStartParams,
        initial_seeds: Vec<Seed>,
        options: PartitionStartOptions,
        context: CallContext,
    ) -> Result<RunStarted, CallError> {
        let future: std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<CrawlStarted, CallError>> + Send>,
        > = Box::pin(start_with_options(StartArgs {
            params,
            override_seeds: Some(initial_seeds),
            partition_options: Some(options),
            context,
            crawls: self.crawls.clone(),
            tiers: self.tiers.clone(),
            sinks: self.sinks,
            redeclared: self.redeclared.clone(),
            pages: self.pages.clone(),
            require_records: false,
            batch_start: None,
        }));
        future.await.map(|started| started.started)
    }

    /// Admits links forwarded from another Partition through this Partition's
    /// Run-state admission with its Run invariants (one actor round trip,
    /// deduplicated by its Frontier; ADR 0140, F3).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live on this engine, or any
    /// admission error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may still leave queued seeds admitted by the live
    /// Run-state actor.
    pub async fn admit_forwarded(
        &self,
        run_id: &RunId,
        seeds: Vec<Seed>,
    ) -> Result<usize, CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        match live.asking.admit_forwarded(seeds).await {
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
                goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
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
    ) -> Result<Vec<crate::partition::DomainHandoffSnapshot>, CallError> {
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
            invariants: live.invariants,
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
        snapshot: crate::partition::DomainHandoffSnapshot,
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
    /// the handoff has been acknowledged (ADR 0054).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once `clear_held_incoming_domains` commits in SQLite:
    /// dropping the future after the SQLite write commits and before in-memory
    /// `held_incoming` or the Partition actor unfence completes can leave the
    /// durable sentinel cleared while the live actor still holds the domain
    /// fenced until re-called or resumed. Dropping before the write commits
    /// leaves both SQLite and in-memory fences intact; a queued unfence command
    /// on the Partition actor may still lift the fence.
    pub async fn unfence_domains(
        &self,
        run_id: &RunId,
        domains: Vec<String>,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        if !domains.is_empty() {
            let domains_for_write = domains.clone();
            live.run
                .state()
                .write(move |connection| {
                    crate::partition::clear_held_incoming_domains(connection, &domains_for_write)
                })
                .await
                .map_err(|error| {
                    CallError::protocol(
                        goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                        format!(
                            "failed clearing durable held_incoming fence on `{run_id}`: {error}"
                        ),
                    )
                })?;
            live.invariants.clear_held_incoming(&domains);
        }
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
    /// delivery loop (#4512).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once the SQLite sentinel delete commits: dropping the
    /// future before in-memory fences and the delivery loop unfence complete
    /// can leave the live actor fenced until re-called or resumed.
    pub async fn activate_domain(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        let domain_for_write = domain_key.clone();
        live.run
            .state()
            .write(move |connection| {
                let slice = std::slice::from_ref(&domain_for_write);
                crate::partition::clear_held_incoming_domains(connection, slice)?;
                crate::partition::clear_draining_out_domains(connection, slice)
            })
            .await
            .map_err(|error| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!(
                        "failed clearing handoff fences on `{run_id}` for `{domain_key}`: {error}"
                    ),
                )
            })?;
        let slice = std::slice::from_ref(&domain_key);
        live.invariants.clear_held_incoming(slice);
        live.invariants.clear_draining_out(slice);
        live.asking
            .unfence_domains(vec![domain_key])
            .await
            .map_err(|error| map_handoff_state_error(run_id, "activate domain", &error))
    }

    /// Clears only a stale `draining_out` fence (`__goodfetch_draining_out` and
    /// `invariants.draining_out`) for `domain_key` on live Partition `run_id`
    /// WITHOUT deleting live `work_items`, `visited`, `payloads`, or user
    /// `partition_domain_state` (used when `domain_key` was reassigned or
    /// re-adopted back to `run_id` at a newer epoch before older-epoch
    /// withdrawn-target cleanup ran, #4512). When `preserve_held_incoming` is
    /// `false`, also unfences `domain_key` in the delivery loop so it resumes
    /// leasing immediately.
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe after the SQLite sentinel delete commits.
    pub async fn clear_draining_out_domain(
        &self,
        run_id: &RunId,
        domain_key: String,
        preserve_held_incoming: bool,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        let domain_for_write = domain_key.clone();
        live.run
            .state()
            .write(move |connection| {
                crate::partition::clear_draining_out_domains(
                    connection,
                    std::slice::from_ref(&domain_for_write),
                )
            })
            .await
            .map_err(|error| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!(
                        "failed clearing stale draining_out fence on `{run_id}` for `{domain_key}`: {error}"
                    ),
                )
            })?;
        live.invariants
            .clear_draining_out(std::slice::from_ref(&domain_key));
        if !preserve_held_incoming {
            live.asking
                .unfence_domains(vec![domain_key])
                .await
                .map_err(|error| {
                    map_handoff_state_error(run_id, "clear stale draining_out domain", &error)
                })?;
        }
        Ok(())
    }

    /// Persists the durable `__goodfetch_draining_out` sentinel in
    /// `partition_domain_state` on live source Partition `run_id` before the
    /// receiving Partition activates `domain_key`, closing the crash/resume
    /// `NoConcurrentFetch` window between receiver activation and source row
    /// cleanup (#4475, #4502).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for acknowledgement; a queued write on
    /// the Run-state writer may still commit the durable sentinel.
    pub async fn mark_draining_out_durable(
        &self,
        run_id: &RunId,
        domain_key: String,
    ) -> Result<(), CallError> {
        let Some(live) = self.crawls.live(run_id).await else {
            return Err(partition_not_live(run_id));
        };
        let domain_for_write = domain_key.clone();
        live.run
            .state()
            .write(move |connection| {
                crate::partition::mark_draining_out_domain(connection, &domain_for_write)
            })
            .await
            .map_err(|error| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!(
                        "failed persisting durable draining_out fence for `{domain_key}` on `{run_id}`: {error}"
                    ),
                )
            })?;
        live.invariants.mark_draining_out(&[domain_key]);
        Ok(())
    }

    /// Rolls back `draining_out` on surviving live source Partition `run_id`
    /// when a live handoff fails pre-activation or returns `acked: false`:
    /// clears any durable `__goodfetch_draining_out` sentinel, clears
    /// in-memory `draining_out`, and unfences `domains` in the delivery loop
    /// (even if clearing the SQLite sentinel fails after a failed pre-activation
    /// write) so the surviving Partition resumes crawling them instead of
    /// deadlocking in `Lifecycle::Running` (#4475).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe after the SQLite sentinel delete commits: dropping the
    /// future between the SQLite delete and the actor unfence may leave the
    /// live actor fenced until re-called or resumed.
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
        let domains_for_write = domains.clone();
        let sqlite_error = live
            .run
            .state()
            .write(move |connection| {
                crate::partition::clear_draining_out_domains(connection, &domains_for_write)
            })
            .await
            .err();
        live.invariants.clear_draining_out(&domains);
        let unfence_result =
            live.asking.unfence_domains(domains).await.map_err(|error| {
                map_handoff_state_error(run_id, "rollback drained domains", &error)
            });
        if let Some(error) = sqlite_error {
            return Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                format!("failed clearing durable draining_out fence on `{run_id}`: {error}"),
            ));
        }
        unfence_result
    }

    /// Commits a previously drained domain's source-side deletion on live
    /// Partition `run_id` after the receiving Partition durably acknowledged
    /// and activated the handoff (#4475): deletes pending `work_items`,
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
    /// Dropping the future stops waiting for acknowledgement; a queued delete
    /// on the Run-state writer may still commit.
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
    /// cleanup never exposes a domain still awaiting adoption (#4512).
    ///
    /// # Errors
    ///
    /// `run_not_found` when `run_id` is not live, or any Run-state error.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for acknowledgement; a queued delete
    /// on the Run-state writer may still commit.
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
        let domain_for_write = domain_key.clone();
        let drained = live
            .run
            .state()
            .write(move |connection| {
                if preserve_held_incoming {
                    work_items::remove_drained_domain_preserving_held(connection, &domain_for_write)
                } else {
                    work_items::remove_drained_domain(connection, &domain_for_write)
                }
            })
            .await
            .map_err(|error| {
                CallError::protocol(
                    goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                    format!(
                        "failed committing drained domain `{domain_key}` on `{run_id}`: {error}"
                    ),
                )
            })?;
        live.invariants
            .frontier()
            .forget_visited(&drained.deleted_pending_visits);
        live.invariants
            .commit_draining_out(&domain_key, drained.tally_delta);
        if !preserve_held_incoming {
            live.invariants
                .clear_held_incoming(std::slice::from_ref(&domain_key));
        }
        if let Err(error) = live
            .asking
            .finish_drained_domain(domain_key, preserve_held_incoming)
            .await
        {
            tracing::debug!(
                %error,
                run_id = %run_id,
                "delivery loop closed before commit_drained_domain wake arrived"
            );
        }
        Ok(())
    }
}

struct ResumedCrawlArgs {
    run: goodfetch_engine::runs::RunParts,
    context: CallContext,
    settings: RunSettings,
    sinks: Sinks,
    redeclared: Redeclared,
    crawls: Crawls,
    tiers: FetchTiers,
    opening: OpeningGuard,
}

async fn drive_resumed_crawl(args: ResumedCrawlArgs) {
    let ResumedCrawlArgs {
        run,
        context,
        settings,
        sinks,
        redeclared,
        crawls,
        tiers,
        opening,
    } = args;
    // A resumed copy probes its Sinks again (ADR 0026): one that no longer
    // meets the Run's minimum ends it. Read the Run's declared Datasets so
    // inherited Sinks that were inactive for undeclared Datasets stay inactive
    // on resume (ADR 0103).
    let declared_datasets: Option<BTreeSet<String>> = match run
        .state
        .read(goodfetch_dataset::Declarations::read)
        .await
    {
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
    };
    let empty_sinks = BTreeSet::new();
    let run = match CrawlRun::started(
        &run,
        &context,
        (sinks, settings.resolved()),
        declared_datasets.as_ref(),
        &empty_sinks,
    )
    .await
    {
        Ok(started) => started,
        Err(error) => {
            redeclared.restore_delivering(run.identity.id());
            tracing::warn!(%error, run_id = %run.identity.id(), "the resumed crawl's Sinks were refused");
            return;
        }
    };
    let hooks = redeclared.record(run.identity().id(), run.state()).await;
    // Boxed: the resumed delivery's future is large.
    Box::pin(delivery::resume(delivery::ResumeArgs {
        run,
        context,
        settings,
        crawls,
        tiers,
        opening,
        hooks,
    }))
    .await;
}

/// What Foxhound's crawl adds to the engine: `crawl.start`, `crawl.serve`,
/// a handler's enqueue and push, the seeds added to a running crawl, the reads of
/// its outcomes, the re-admission of its failures, the work items', Records' and outcomes' tables of every
/// run file, the driver a resumed crawl starts again with, and the Audit
/// record of each per-page feature a Run switches off (ADR 0138). Its crawl
/// requests are fetched on the tiers of `tiers` (spec #579), the value
/// Foxhound's composition also hands Collie's pages, and which finds the
/// Run of a raw call naming a page they serve (ADR 0099). Its crawls
/// deliver their Records to the Sinks of `sinks` (ADR 0026), the value of
/// Foxhound's composition.
pub fn contribution(tiers: FetchTiers, sinks: Sinks) -> Contribution {
    contribution_with(&CrawlRuntime::new(tiers, sinks))
}

/// Same as [`contribution`], sharing `runtime` with sibling Foxhound crates
/// such as `goodfetch-partitioned-crawl` (ADR 0087).
pub fn contribution_with(runtime: &CrawlRuntime) -> Contribution {
    let crawls = runtime.crawls.clone();
    let tiers = runtime.tiers.clone();
    let sinks = runtime.sinks;
    let (starting, serving) = (tiers.clone(), crawls.clone());
    let redeclared = runtime.redeclared.clone();
    let (redeclared_retry, redeclared_batch) = (redeclared.clone(), redeclared.clone());
    let pages = runtime.pages.clone();
    let [read_outcomes, read_failed_requests] = outcomes::handlers();
    let [add_seed, add_seeds] = seeding::handlers(&crawls);
    let [batch_append, batch_deliver, batch_snapshot, batch_retry] =
        batch::handlers(&crawls, redeclared_batch);
    let [read_links, enqueue_links, enqueue_links_by_clicking] =
        enqueue::links::handlers(&crawls, &tiers);
    let [kept_response, kept_responses] = crate::kept_responses::handlers(&crawls, &tiers);
    let [run_export_static, static_export_save_as] = crate::static_export::handlers();
    // A per-page feature switched off is recorded once per Run (ADR 0138).
    let contribution = SWITCHED_OFF_FEATURES.into_iter().fold(
        Contribution::new("goodfetch-crawl"),
        |contribution, setting| {
            contribution.with_recorded_weakening(setting, &FEATURE_SWITCHED_OFF, setting.default)
        },
    );
    let contribution = contribution
        .with_handler(start_handler(
            &crawls,
            &starting,
            sinks,
            &redeclared,
            &pages,
        ))
        .with_handler(read_handler(&crawls, &starting, sinks, &redeclared, &pages))
        .with_handler(batch_start_handler(
            &crawls,
            &starting,
            sinks,
            &redeclared,
            &pages,
        ))
        .with_handler(batch_append)
        .with_handler(batch_deliver)
        .with_handler(batch_snapshot)
        .with_handler(batch_retry)
        .with_handler(crate::map::handler(&starting))
        .with_handler(Handler::new(&CRAWL_SERVE, move |params, context| {
            serve(params, context, serving.clone())
        }))
        .with_handler(crate::run_handler::handler(crawls.clone(), tiers.clone()))
        .with_handler(crate::run_hook::handler(crawls.clone(), tiers.clone()))
        .with_handler(enqueue::handler(crawls.clone(), tiers.clone()))
        .with_handler(push::handler(crawls.clone()))
        .with_handler(read_links)
        .with_handler(enqueue_links)
        .with_handler(enqueue_links_by_clicking)
        .with_handler(kept_response)
        .with_handler(kept_responses)
        .with_handler(add_seed)
        .with_handler(add_seeds)
        .with_handler(read_outcomes)
        .with_handler(read_failed_requests)
        .with_handler(retry::handler(crawls.clone(), redeclared_retry))
        .with_handler(crate::dataset_list::handler())
        .with_handler(crate::report::handler())
        .with_handler(crate::quality_compare::handler())
        .with_handler(run_export_static)
        .with_handler(static_export_save_as);
    attach_tables_and_driver(contribution, runtime)
}

fn attach_tables_and_driver(contribution: Contribution, runtime: &CrawlRuntime) -> Contribution {
    let crawls = runtime.crawls.clone();
    let tiers = runtime.tiers.clone();
    let sinks = runtime.sinks;
    let context_observer = Arc::clone(&runtime.context_observer);
    let redeclaring = runtime.redeclared.clone();
    let resuming = crawls.clone();
    contribution
        .with_run_state_tables(work_items::TABLES)
        .with_run_state_tables(batch_ledger::TABLES)
        .with_run_state_tables(crate::warc::TABLES)
        .with_run_state_tables(labels::TABLES)
        .with_run_state_tables(code_free::TABLES)
        .with_run_state_tables(hooks::TABLES)
        .with_run_state_tables(tier_choice::TABLES)
        .with_report_part(Arc::new(crate::report::CrawlParts))
        .with_report_part(Arc::new(crate::completeness::StoppedParts))
        .with_progress_part(Arc::new(crate::progress::CrawlProgress))
        .with_run_of_call(Arc::new(tiers.clone()))
        .with_attempt_staging(Arc::new(crawls))
        .with_sampled_folder(
            goodfetch_engine::StorageHolds::from_shared_type(
                &goodfetch_protocol::foxhound::warc::WARC_SAMPLED_FOLDER,
            ),
            Arc::new(|settings| {
                settings
                    .get::<Option<&str>>(&goodfetch_protocol::foxhound::warc::WARC_FOLDER)
                    .filter(|path| !path.is_empty())
                    .map(std::path::PathBuf::from)
            }),
        )
        .with_driver(
            RunKind::Crawl,
            Arc::new(move |run, context, settings| {
                if let Some(observer) = context_observer.get() {
                    observer(run.identity.id(), &context);
                }
                let (redeclared, crawls, tiers) =
                    (redeclaring.clone(), resuming.clone(), tiers.clone());
                let opening = crawls.begin_opening(run.identity.id().clone());
                Box::pin(drive_resumed_crawl(ResumedCrawlArgs {
                    run,
                    context,
                    settings,
                    sinks,
                    redeclared,
                    crawls,
                    tiers,
                    opening,
                }))
            }),
            DRIVING,
        )
}

fn start_handler(
    crawls: &Crawls,
    tiers: &FetchTiers,
    sinks: Sinks,
    redeclared: &Redeclared,
    pages: &code_free::Pages,
) -> Handler {
    let (crawls, tiers, redeclared, pages) = (
        crawls.clone(),
        tiers.clone(),
        redeclared.clone(),
        pages.clone(),
    );
    Handler::new(&CRAWL_START, move |params, context| {
        start(
            params,
            context,
            crawls.clone(),
            tiers.clone(),
            sinks,
            redeclared.clone(),
            pages.clone(),
        )
    })
}

fn read_handler(
    crawls: &Crawls,
    tiers: &FetchTiers,
    sinks: Sinks,
    redeclared: &Redeclared,
    pages: &code_free::Pages,
) -> Handler {
    let (crawls, tiers, redeclared, pages) = (
        crawls.clone(),
        tiers.clone(),
        redeclared.clone(),
        pages.clone(),
    );
    Handler::new(&CRAWL_READ, move |params, context| {
        read_direct(
            params,
            context,
            crawls.clone(),
            tiers.clone(),
            sinks,
            redeclared.clone(),
            pages.clone(),
        )
    })
}

fn batch_start_handler(
    crawls: &Crawls,
    tiers: &FetchTiers,
    sinks: Sinks,
    redeclared: &Redeclared,
    pages: &code_free::Pages,
) -> Handler {
    let (crawls, tiers, redeclared, pages) = (
        crawls.clone(),
        tiers.clone(),
        redeclared.clone(),
        pages.clone(),
    );
    Handler::new(&BATCH_START, move |params, context| {
        start_batch(
            params,
            context,
            crawls.clone(),
            tiers.clone(),
            sinks,
            redeclared.clone(),
            pages.clone(),
        )
    })
}

/// How a crawl goes, which the engine learns with its driver (ADR 0099):
/// its driver ends it once its work is done, its claims defer their charges
/// (ADR 0138's note of #1926), so its start declares their bound (#2117),
/// `provenance.log` says whether it keeps a Provenance log, and its delivery
/// opens and serves its admission, which holds a Politeness of the Run's own
/// (#2171), and a reopen no start declared its Hooks in code again for is
/// refused when it has any (ADR 0104's note of #2912).
const DRIVING: Driving = Driving {
    ended_by: EndedBy::Driver,
    defers_charges: true,
    provenance_log: Some(&PROVENANCE_LOG),
    admits: true,
    reopen_check: Some(reopen_check),
};

/// Validates a crawl reopen (`run.resume` or `run.retry_failed`) against
/// persisted Hooks (when not redeclared) and `fetch.strict_http` / tier /
/// servable / Label browser-source rules before reopening the Run (ADR 0104's
/// note of #2912; Spec #4754 / #4850).
fn reopen_check(
    connection: &rusqlite::Connection,
    run_id: &RunId,
    settings: Option<&Resolved>,
    redeclared: bool,
) -> rusqlite::Result<Result<(), CallError>> {
    if !redeclared && let Err(error) = hooks::undeclared(connection, run_id)? {
        return Ok(Err(error));
    }
    if let Some(settings) = settings {
        if !redeclared {
            let declared = labels::read(connection)?;
            if let Err(error) = check_reopen_settings(settings, &declared, None) {
                return Ok(Err(error));
            }
        } else {
            let empty = BTreeMap::new();
            if let Err(error) = check_reopen_settings(settings, &empty, None) {
                return Ok(Err(error));
            }
        }
    }
    Ok(Ok(()))
}

/// Validates `fetch.strict_http`, tier rules, servability, and Label browser
/// session sources for a resumed or retried crawl before opening delivery
/// (Spec #4754 / #4850).
pub(crate) fn check_reopen_settings(
    settings: &Resolved,
    declared: &BTreeMap<String, goodfetch_protocol::foxhound::crawl::LabelDeclaration>,
    context: Option<&CallContext>,
) -> Result<(), CallError> {
    let label_settings = goodfetch_fetch_tier::LabelSettings::of(declared)?;
    let label_pools = goodfetch_session_pool::LabelPools::of(declared)?;
    servable::check(settings, &label_settings)?;
    check_strict_http_label_sources(settings, &label_pools)?;
    match context {
        Some(context) => FetchTiers::check(settings, &label_settings, context),
        None => FetchTiers::check_without_context(settings, &label_settings),
    }
}

/// Refuses Label-scoped browser-backed `session.source` or
/// `session.pool.sources` when `fetch.strict_http` is enabled (Spec #4754 / #4850).
pub(crate) fn check_strict_http_label_sources(
    settings: &Resolved,
    label_pools: &goodfetch_session_pool::LabelPools,
) -> Result<(), CallError> {
    if !FetchTiers::strict_http(settings) {
        return Ok(());
    }
    for entry in label_pools.own_source_entries() {
        if entry
            .source
            .is_some_and(goodfetch_fetch_tier::source_requires_browser)
        {
            return Err(CallError::new(
                &goodfetch_protocol::settings::SETTING_NOT_APPLICABLE,
                format!(
                    "`fetch.strict_http` prohibits browser work, which conflicts with Label `{}` setting a browser-backed `session.source`: remove the browser source or disable `fetch.strict_http`.",
                    entry.label
                ),
                &goodfetch_protocol::settings::SettingNotApplicableDetails {
                    key: goodfetch_protocol::settings::SESSION_SOURCE.name.to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "`fetch.strict_http: false` or remove the browser `session.source`"
                        .to_owned(),
                },
            ));
        }
        if entry
            .sources
            .iter()
            .any(goodfetch_fetch_tier::source_requires_browser)
        {
            return Err(CallError::new(
                &goodfetch_protocol::settings::SETTING_NOT_APPLICABLE,
                format!(
                    "`fetch.strict_http` prohibits browser work, which conflicts with Label `{}` setting a browser-backed entry in `session.pool.sources`: remove browser sources or disable `fetch.strict_http`.",
                    entry.label
                ),
                &goodfetch_protocol::settings::SettingNotApplicableDetails {
                    key: goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES
                        .name
                        .to_owned(),
                    layer: SettingsLayer::Run,
                    fix: "`fetch.strict_http: false` or remove the browser `session.pool.sources` entry".to_owned(),
                },
            ));
        }
    }
    Ok(())
}

/// Joins the calling Connection's handler to the live crawl the params
/// name, until the Run ends, whose report it answers, or the call ends.
async fn serve(
    params: RunParams,
    context: CallContext,
    crawls: Crawls,
) -> Result<RunReport, CallError> {
    let Some(_stays) = crawls.join(&params.run_id, context.clone()).await else {
        return Err(CallError::new(
            &RUN_NOT_FOUND,
            format!(
                "This engine runs no crawl `{}` to serve: it ended, or another engine runs it.",
                params.run_id
            ),
            &RunDetails {
                run_id: params.run_id,
                path: None,
            },
        ));
    };
    context
        .runs()
        .ended(params.run_id)
        .await
        .map_err(|error| run_error(error, &context))
}

/// What gives the crawl `params` start a handler in the program, if
/// anything does: its program's crawl handler when it has neither
/// `extraction` nor `declaration`, else its Hooks in code (ADRs 0102 and
/// 0104).
fn in_program(params: &CrawlStartParams) -> Option<InProgram> {
    if params.extraction.is_none() && params.declaration.is_none() {
        return Some(InProgram {
            key: "extraction",
            fix: "Give the crawl an `extraction` or a `declaration`, so the engine handles each request itself, or start it without `detached`.",
        });
    }
    (!params.hooks.is_empty()).then_some(InProgram {
        key: "hooks",
        fix: "Start the crawl without its Hooks in code, `hooks`, or without `detached`.",
    })
}

/// A start's inputs: its `seeds`, and its `recording` when given (carrying
/// pinned `archive_sha256` and `restrictions_fingerprint` for `strict_replay`).
fn seed_inputs(
    seeds: &[Seed],
    recording: Option<&goodfetch_protocol::run::Recording>,
    strict_input: Option<&goodfetch_engine::response_recording::StrictRecordingInput>,
) -> BTreeMap<StartInput, serde_json::Value> {
    let mut inputs = BTreeMap::from([(
        StartInput::Seeds,
        serde_json::to_value(seeds).expect("invariant: seeds encode as JSON"),
    )]);
    if let Some(strict) = strict_input {
        inputs.insert(
            StartInput::Recording,
            serde_json::to_value(strict).expect("invariant: strict recording input encodes"),
        );
    } else if let Some(recording) = recording {
        inputs.insert(
            StartInput::Recording,
            serde_json::to_value(recording).expect("invariant: a recording encodes as JSON"),
        );
    }
    inputs
}

async fn start(
    params: CrawlStartParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    redeclared: Redeclared,
    pages: code_free::Pages,
) -> Result<CrawlStarted, CallError> {
    Box::pin(start_with_options(StartArgs {
        params,
        override_seeds: None,
        partition_options: None,
        context,
        crawls,
        tiers,
        sinks,
        redeclared,
        pages,
        require_records: false,
        batch_start: None,
    }))
    .await
}

async fn read_direct(
    params: CrawlReadParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    redeclared: Redeclared,
    pages: code_free::Pages,
) -> Result<CrawlReadResult, CallError> {
    let (start_params, prepared) = direct_read::prepare(params);
    let started = Box::pin(start_with_options(StartArgs {
        params: start_params,
        override_seeds: None,
        partition_options: None,
        context: context.clone(),
        crawls,
        tiers,
        sinks,
        redeclared,
        pages,
        require_records: true,
        batch_start: None,
    }))
    .await?;
    direct_read::finish(prepared, started, &context).await
}

async fn start_batch(
    params: BatchStartParams,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    redeclared: Redeclared,
    pages: code_free::Pages,
) -> Result<BatchStarted, CallError> {
    let (start_params, batch_init) = batch::prepare_start(params, &context)?;
    let result_cell = Arc::clone(&batch_init.result);
    let started = Box::pin(start_with_options(StartArgs {
        params: start_params,
        override_seeds: None,
        partition_options: None,
        context: context.clone(),
        crawls,
        tiers,
        sinks,
        redeclared,
        pages,
        require_records: false,
        batch_start: Some(batch_init),
    }))
    .await?;
    batch::finish_start(started, result_cell, &context).await
}

struct UnpackedPartitionOptions {
    extra_limit_scopes: Vec<goodfetch_protocol::run::LimitScope>,
    router: Option<Arc<dyn PartitionRouter>>,
    membership_writer: Option<MembershipWriter>,
    initial_held_domains: Vec<String>,
}

impl UnpackedPartitionOptions {
    fn from_option(options: Option<PartitionStartOptions>) -> Self {
        match options {
            Some(opts) => Self {
                extra_limit_scopes: opts.extra_limit_scopes,
                router: Some(opts.router),
                membership_writer: opts.membership_writer,
                initial_held_domains: opts.initial_held_domains,
            },
            None => Self {
                extra_limit_scopes: Vec::new(),
                router: None,
                membership_writer: None,
                initial_held_domains: Vec::new(),
            },
        }
    }
}

fn record_output_path(recording: Option<&goodfetch_protocol::run::Recording>) -> Option<String> {
    recording
        .filter(|r| r.mode == goodfetch_protocol::run::RecordingMode::Record)
        .map(|r| r.path.clone())
}

struct ValidatedCrawlConfig {
    fragments: labels::Fragments,
    avoid_trap_links: labels::TrapLinksAvoidance,
    labels: labels::Declared,
    datasets: Datasets,
    label_names: Vec<String>,
    label_resolved: Vec<Resolved>,
}

/// Validates settings, Labels, Datasets, Fetch tiers and Sinks before opening
/// a crawl Run, returning the resolved Label fragments, trap-link policy,
/// declared Labels, Dataset declarations, and per-label resolved settings.
async fn validate_crawl_config(
    params: &CrawlStartParams,
    settings: &RunSettings,
    pages: Option<Datasets>,
    sinks: Sinks,
    own_sinks: &BTreeSet<String>,
    context: &CallContext,
) -> Result<ValidatedCrawlConfig, CallError> {
    check_websub_listener(settings.resolved())?;
    check_analysis_budget(settings.resolved())?;
    let label_settings = goodfetch_fetch_tier::LabelSettings::of(&params.labels)?;
    let label_pools = goodfetch_session_pool::LabelPools::of(&params.labels)?;
    let (label_names, label_resolved) =
        check_label_session_settings(settings, &label_settings, &label_pools, context)?;
    if params.detached {
        check_detached_resolved(settings.resolved(), &label_resolved, context)?;
    }
    servable::check(settings.resolved(), &label_settings)?;
    let fragments = labels::Fragments::of(settings.resolved(), &label_settings);
    let avoid_trap_links = labels::TrapLinksAvoidance::of(settings.resolved(), &label_settings);
    let labels = labels::Declared::of(&params.labels, fragments.clone(), settings.resolved())?;
    check_strict_http_label_sources(settings.resolved(), &label_pools)?;
    labels.sends_from_login_pools(settings.resolved())?;
    let datasets = pages.map_or_else(|| Datasets::declare(&params.datasets), Ok)?;
    crate::yield_check::validate(settings.resolved(), &params.labels, &datasets)?;
    hooks::validate(
        &params.hooks,
        &params.labels,
        &datasets,
        &label_settings,
        settings.resolved(),
    )?;
    check_fetch_tiers(settings.resolved(), &label_settings, context).await?;
    let registered_sinks: BTreeSet<String> = context
        .runs()
        .sdk_handlers()
        .await
        .and_then(|handlers| {
            handlers
                .declared()
                .get(goodfetch_protocol::foxhound::sink::SINK_KIND.as_str())
                .cloned()
        })
        .unwrap_or_default();
    sinks.check(
        settings.resolved(),
        datasets.declarations(),
        own_sinks,
        &registered_sinks,
    )?;
    Ok(ValidatedCrawlConfig {
        fragments,
        avoid_trap_links,
        labels,
        datasets,
        label_names,
        label_resolved,
    })
}

struct StartArgs {
    params: CrawlStartParams,
    override_seeds: Option<Vec<Seed>>,
    partition_options: Option<PartitionStartOptions>,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    redeclared: Redeclared,
    pages: code_free::Pages,
    require_records: bool,
    batch_start: Option<batch::BatchStartInit>,
}

struct StartSetup {
    invariants: Invariants,
    datasets: Datasets,
    avoid_trap_links: labels::TrapLinksAvoidance,
    unpacked: UnpackedPartitionOptions,
    existing_seeds: Option<Vec<Enqueued>>,
    declarations: StartDeclarations,
    recording: RecordingSetup,
    egress: Policy,
    param_seeds: Vec<Seed>,
    tags: goodfetch_protocol::run::Tags,
    detached: bool,
    extraction: Option<goodfetch_protocol::foxhound::crawl::CrawlExtraction>,
}

async fn build_start_setup(
    params: CrawlStartParams,
    prep: &mut PreparedStartBudget,
    sinks: Sinks,
    partition_options: Option<PartitionStartOptions>,
    context: &CallContext,
) -> Result<StartSetup, CallError> {
    let ValidatedCrawlConfig {
        fragments,
        avoid_trap_links,
        labels,
        datasets,
        label_names,
        label_resolved,
    } = validate_crawl_config(
        &params,
        &prep.budget.settings,
        prep.pages.take(),
        sinks,
        &prep.own_sinks,
        context,
    )
    .await?;
    let unpacked = UnpackedPartitionOptions::from_option(partition_options);
    let invariants = Invariants::of_settings(
        prep.budget.settings.resolved(),
        &params.labels,
        fragments,
        avoid_trap_links.clone(),
    )?
    .with_partition_router(unpacked.router.clone());
    let existing_seeds = schema_unchanged(
        context,
        prep.run_id.as_ref(),
        prep.checkpoint.as_deref(),
        &invariants,
        &datasets,
    )
    .await?;
    let (recording, egress) = prepare_recording_and_egress(
        &params,
        prep.checkpoint.as_deref().and_then(std::path::Path::to_str),
        prep.budget.settings.resolved(),
        ResolvedLabelSettings {
            names: &label_names,
            resolved: &label_resolved,
        },
        context,
    )
    .await?;
    let declarations = StartDeclarations {
        opening: datasets.clone(),
        declared: params.labels,
        serving: invariants.clone(),
        crawl: CodeFreeCrawl::of(params.extraction.clone(), params.declaration.clone()),
        labels,
        hooks: params.hooks,
    };
    Ok(StartSetup {
        invariants,
        datasets,
        avoid_trap_links,
        unpacked,
        existing_seeds,
        declarations,
        recording,
        egress,
        param_seeds: params.seeds.iter().cloned().collect(),
        tags: params.tags,
        detached: params.detached,
        extraction: params.extraction,
    })
}

async fn start_with_options(args: StartArgs) -> Result<CrawlStarted, CallError> {
    let mut params = args.params;
    let work = args.context.runs().counted_work();
    let mut prep = prepare_start_budget(
        &mut params,
        &args.pages,
        &work,
        args.require_records,
        &args.context,
    )
    .await?;
    let rec_param = params.recording.clone();
    let setup = build_start_setup(
        params,
        &mut prep,
        args.sinks,
        args.partition_options,
        &args.context,
    )
    .await?;
    let seeds = args.override_seeds.unwrap_or(setup.param_seeds);
    let inputs = seed_inputs(
        &seeds,
        rec_param.as_ref(),
        setup.recording.strict_input.as_ref(),
    );
    if let Some(checkpoint) = prep.checkpoint {
        let run_id = prep
            .run_id
            .expect("invariant: checkpoint requires run_id, checked above");
        verify_strict_replay_checkpoint(
            &args.context,
            &run_id,
            &checkpoint,
            setup.recording.strict_input.as_ref(),
        )
        .await?;
        let target = ResumeTarget::new(&args.context, run_id, Some(checkpoint), setup.detached);
        return resume_from_checkpoint(
            target,
            setup.recording,
            prep.budget,
            args.redeclared,
            &args.crawls,
            setup.declarations,
            setup.existing_seeds,
        )
        .await;
    }
    let admitted = match args.batch_start {
        Some(_) => Vec::new(),
        None => admitted_seeds(
            setup.existing_seeds.is_some(),
            setup.extraction.as_ref(),
            &setup.invariants,
            seeds,
            &work,
        )?,
    };
    open_and_finish_start(OpenAndFinishStartArgs {
        run_id: prep.run_id,
        tags: setup.tags,
        inputs,
        detached: setup.detached,
        invariants: setup.invariants,
        datasets: setup.datasets,
        avoid_trap_links: setup.avoid_trap_links,
        admitted,
        unpacked: setup.unpacked,
        recording: setup.recording,
        context: args.context,
        crawls: args.crawls,
        tiers: args.tiers,
        sinks: args.sinks,
        own_sinks: prep.own_sinks,
        redeclared: args.redeclared,
        budget: prep.budget,
        egress: setup.egress,
        declarations: setup.declarations,
        existing_seeds: setup.existing_seeds,
        batch_start: args.batch_start,
    })
    .await
}

async fn verify_strict_replay_checkpoint(
    context: &CallContext,
    run_id: &RunId,
    checkpoint: &Path,
    strict_input: Option<&goodfetch_engine::response_recording::StrictRecordingInput>,
) -> Result<(), CallError> {
    let Some(stored_recording) = context
        .runs()
        .recorded_recording(run_id, Some(checkpoint))
        .await
    else {
        return Ok(());
    };
    if stored_recording
        .get("mode")
        .and_then(serde_json::Value::as_str)
        != Some("strict_replay")
    {
        return Ok(());
    }
    let expected = strict_input.map(|strict| {
        serde_json::to_value(strict).expect("invariant: strict recording input encodes")
    });
    if expected.as_ref() != Some(&stored_recording) {
        return Err(CallError::new(
            &goodfetch_protocol::run::RUN_CONFLICT,
            format!(
                "The Run ID `{run_id}` names a `strict_replay` Run whose recording archive or effective restrictions changed."
            ),
            &goodfetch_protocol::run::RunConflictDetails {
                run_id: run_id.clone(),
                differences: vec![StartInput::Recording],
                reason: None,
            },
        ));
    }
    Ok(())
}

struct PreparedStartBudget {
    run_id: Option<RunId>,
    checkpoint: Option<PathBuf>,
    pages: Option<Datasets>,
    own_sinks: BTreeSet<String>,
    budget: StartBudget,
}

async fn prepare_start_budget(
    params: &mut CrawlStartParams,
    pages_pool: &code_free::Pages,
    work: &goodfetch_counted_work::CountedWork,
    require_records: bool,
    context: &CallContext,
) -> Result<PreparedStartBudget, CallError> {
    let (run_id, checkpoint) = parse_start_identity(params)?;
    client_start_preflight(&params.tags, params.detached, in_program(params))?;
    let given_timeout = parse_given_timeout(params)?;
    let limits =
        StartLimits::checked(std::mem::take(&mut params.limits), run_id.as_ref(), context).await?;
    let pages = code_free::declare(params, pages_pool, work, context).await?;
    let own_sinks = run_own_sinks(&params.settings);
    let budget = open_start_budget(params, given_timeout, limits, context).await?;
    if require_records {
        direct_read::require_records_enabled(budget.settings.resolved())?;
    }
    Ok(PreparedStartBudget {
        run_id,
        checkpoint,
        pages,
        own_sinks,
        budget,
    })
}

async fn resume_from_checkpoint(
    target: ResumeTarget<'_>,
    recording: RecordingSetup,
    budget: StartBudget,
    redeclared: Redeclared,
    crawls: &Crawls,
    declarations: StartDeclarations,
    existing_seeds: Option<Vec<Enqueued>>,
) -> Result<CrawlStarted, CallError> {
    let software = software_label(target.context);
    let (kept, hooks) = declarations.into_kept();
    resume_from_start(ResumeFromStartArgs {
        target,
        recording,
        software,
        budget,
        redeclared,
        crawls,
        kept,
        hooks,
        seeds: existing_seeds.unwrap_or_default(),
    })
    .await
}

fn admitted_seeds(
    has_existing: bool,
    extraction: Option<&goodfetch_protocol::foxhound::crawl::CrawlExtraction>,
    invariants: &Invariants,
    seeds: Vec<Seed>,
    work: &goodfetch_counted_work::CountedWork,
) -> Result<Vec<work_items::CheckedSeed>, CallError> {
    if has_existing {
        return Ok(Vec::new());
    }
    Ok(code_free::admitted(
        extraction,
        work_items::check_seeds(invariants, seeds, work)?,
    ))
}

struct OpenAndFinishStartArgs {
    run_id: Option<RunId>,
    tags: goodfetch_protocol::run::Tags,
    inputs: BTreeMap<StartInput, serde_json::Value>,
    detached: bool,
    invariants: Invariants,
    datasets: Datasets,
    avoid_trap_links: labels::TrapLinksAvoidance,
    admitted: Vec<CheckedSeed>,
    unpacked: UnpackedPartitionOptions,
    recording: RecordingSetup,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    own_sinks: BTreeSet<String>,
    redeclared: Redeclared,
    budget: StartBudget,
    egress: Policy,
    declarations: StartDeclarations,
    existing_seeds: Option<Vec<Enqueued>>,
    batch_start: Option<batch::BatchStartInit>,
}

async fn open_and_finish_start(args: OpenAndFinishStartArgs) -> Result<CrawlStarted, CallError> {
    let keys = args.context.runs().keys(args.budget.settings.resolved());
    let new_answers: Arc<OnceLock<Vec<Enqueued>>> = Arc::default();
    let init = initialize(InitializeArgs {
        invariants: args.invariants,
        declared: args.declarations.declared.clone(),
        datasets: args.datasets,
        recording: args.declarations.crawl.clone(),
        hooks: args.declarations.hooks.clone(),
        keys,
        seeding: args.egress.clone(),
        admitted: args.admitted,
        membership_writer: args.unpacked.membership_writer,
        kept_answers: Arc::clone(&new_answers),
        batch_start: args.batch_start,
    });
    let started = open_crawl_run(OpenCrawlRunArgs {
        context: &args.context,
        run_id: args.run_id,
        tags: args.tags,
        inputs: args.inputs,
        detached: args.detached,
        timeout: args.budget.timeout,
        settings: &args.budget.settings,
        avoid_trap_links: &args.avoid_trap_links,
        init,
        extra_limit_scopes: args.unpacked.extra_limit_scopes,
    })
    .await?;
    Box::pin(finish_started(FinishStartedArgs {
        started,
        detached: args.detached,
        recording: args.recording,
        partition: PartitionTarget {
            router: args.unpacked.router,
            initial_held_domains: args.unpacked.initial_held_domains,
        },
        context: args.context,
        crawls: args.crawls,
        tiers: args.tiers,
        sinks: args.sinks,
        own_sinks: args.own_sinks,
        redeclared: args.redeclared,
        budget: args.budget,
        egress: args.egress,
        declarations: args.declarations,
        new_answers,
        existing_seeds: args.existing_seeds,
    }))
    .await
}

async fn open_start_budget(
    params: &mut CrawlStartParams,
    given_timeout: GivenTimeout,
    limits: StartLimits,
    context: &CallContext,
) -> Result<StartBudget, CallError> {
    let settings = opened_settings(params, context).await?;
    let timeout = match given_timeout {
        GivenTimeout::Explicit(timeout) => timeout,
        GivenTimeout::Inherit => settings.resolved().get(&TIMEOUT_RUN),
    };
    Ok(StartBudget {
        settings,
        limits,
        timeout,
    })
}

struct ResolvedLabelSettings<'a> {
    names: &'a [String],
    resolved: &'a [Resolved],
}

struct OpenReplayArgs<'a> {
    recording: Option<&'a goodfetch_protocol::run::Recording>,
    recording_bytes: Option<&'a str>,
    crawl_hooks: &'a [goodfetch_protocol::foxhound::hook::CrawlHookDeclaration],
    checkpoint: Option<&'a str>,
    settings: &'a goodfetch_engine::settings::Resolved,
    labels: ResolvedLabelSettings<'a>,
    context: &'a CallContext,
}

async fn prepare_recording_and_egress(
    params: &CrawlStartParams,
    checkpoint: Option<&str>,
    resolved: &Resolved,
    labels: ResolvedLabelSettings<'_>,
    context: &CallContext,
) -> Result<(RecordingSetup, Policy), CallError> {
    let record_path = record_output_path(params.recording.as_ref());
    let (replayed, strict_input) = open_replay(OpenReplayArgs {
        recording: params.recording.as_ref(),
        recording_bytes: params.recording_bytes.as_deref(),
        crawl_hooks: &params.hooks,
        checkpoint,
        settings: resolved,
        labels,
        context,
    })
    .await?;
    let egress = crawl_domain_policy(resolved, replayed.is_some())?;
    Ok((
        RecordingSetup {
            replayed,
            record_path,
            strict_input,
        },
        egress,
    ))
}

/// The Sink names explicitly set in the crawl Run's own `settings` map (either
/// nested under `"sinks": { "<name>": ... }` or dotted `"sinks.<name>..."`).
fn run_own_sinks(settings: &serde_json::Map<String, serde_json::Value>) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if let Some(sinks) = settings.get("sinks").and_then(serde_json::Value::as_object) {
        names.extend(sinks.keys().cloned());
    }
    for key in settings.keys() {
        if let Some(rest) = key.strip_prefix("sinks.")
            && let Some(name) = rest.split('.').next()
            && !name.is_empty()
        {
            names.insert(name.to_owned());
        }
    }
    names
}

fn parse_start_identity(
    params: &mut CrawlStartParams,
) -> Result<(Option<RunId>, Option<PathBuf>), CallError> {
    let run_id = run_id(params.run_id.as_deref())?;
    let checkpoint = params.checkpoint.take().map(PathBuf::from);
    if checkpoint.is_some() && run_id.is_none() {
        return Err(CallError::protocol(
            ProtocolFailure::InvalidParams,
            "`checkpoint` requires `run_id` to name the Run it resumes.",
        ));
    }
    Ok((run_id, checkpoint))
}

enum GivenTimeout {
    Inherit,
    Explicit(Option<std::time::Duration>),
}

/// Validates a per-call `timeout` argument before any Run opens; `0` is refused
/// as `setting_invalid` naming `timeout.run` (ADR 0080).
fn parse_given_timeout(params: &CrawlStartParams) -> Result<GivenTimeout, CallError> {
    match params.timeout {
        None => Ok(GivenTimeout::Inherit),
        Some(None) => Ok(GivenTimeout::Explicit(None)),
        Some(Some(millis)) => {
            let own = Deadline::argument(&TIMEOUT_RUN, millis)?;
            Ok(GivenTimeout::Explicit(Some(own.duration())))
        }
    }
}

struct OpenCrawlRunArgs<'a> {
    context: &'a CallContext,
    run_id: Option<RunId>,
    tags: goodfetch_protocol::run::Tags,
    inputs: BTreeMap<StartInput, serde_json::Value>,
    detached: bool,
    timeout: Option<Duration>,
    settings: &'a RunSettings,
    avoid_trap_links: &'a labels::TrapLinksAvoidance,
    init: Initialize,
    extra_limit_scopes: Vec<goodfetch_protocol::run::LimitScope>,
}

async fn open_crawl_run(args: OpenCrawlRunArgs<'_>) -> Result<Started, CallError> {
    let OpenCrawlRunArgs {
        context,
        run_id,
        tags,
        inputs,
        detached,
        timeout,
        settings,
        avoid_trap_links,
        init,
        extra_limit_scopes,
    } = args;
    let weakened = weakened_settings(settings.resolved(), avoid_trap_links);
    context
        .runs()
        .start_with_scopes(
            Start {
                run_id,
                tags,
                kind: RunKind::Crawl,
                needs: Product::Foxhound,
                inputs,
                ended_by: DRIVING.ended_by,
                initialize: Some(init),
                policy_version: settings.resolved().policy_version().map(str::to_owned),
                weakened,
                binding: None,
                clean_up_digest: None,
                checkpoint_interval: checkpoint_interval(settings.resolved()),
                timeout,
                settings: Some(settings.clone()),
                detached,
            },
            extra_limit_scopes,
        )
        .await
        .map_err(start_error)
}

fn software_label(context: &CallContext) -> String {
    format!(
        "{} {}",
        context.identity().product.name(),
        context.identity().product_version
    )
}

fn check_label_session_settings(
    settings: &RunSettings,
    label_settings: &goodfetch_fetch_tier::LabelSettings,
    label_pools: &goodfetch_session_pool::LabelPools,
    context: &CallContext,
) -> Result<(Vec<String>, Vec<Resolved>), CallError> {
    let session_map: BTreeMap<&str, goodfetch_engine::settings::Values> =
        label_settings.labels_with_session_values().collect();
    let source_map: BTreeMap<&str, goodfetch_session_pool::OwnSourceEntry<'_>> = label_pools
        .own_source_entries()
        .map(|entry| (entry.label, entry))
        .collect();
    let label_union: BTreeSet<&str> = session_map
        .keys()
        .copied()
        .chain(source_map.keys().copied())
        .collect();
    let mut names = Vec::with_capacity(label_union.len());
    let mut resolved = Vec::with_capacity(label_union.len());
    for name in label_union {
        let mut table = serde_json::Map::new();
        if let Some(session_values) = session_map.get(name) {
            for (key, value) in session_values.applied() {
                table.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(entry) = source_map.get(name) {
            if entry.source_set {
                let value = match entry.source {
                    Some(source) => serde_json::to_value(source)
                        .expect("invariant: Label SessionSource serializes to JSON"),
                    None => serde_json::Value::Null,
                };
                table.insert(
                    goodfetch_protocol::settings::SESSION_SOURCE.name.to_owned(),
                    value,
                );
            }
            if entry.sources_set {
                let value = if entry.sources.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::to_value(entry.sources)
                        .expect("invariant: Label session.pool.sources serializes to JSON")
                };
                table.insert(
                    goodfetch_protocol::foxhound::session_pool::SESSION_POOL_SOURCES
                        .name
                        .to_owned(),
                    value,
                );
            }
        }
        let own =
            goodfetch_engine::settings::Values::read(SettingsLayer::Run, &table, Product::Foxhound)
                .map_err(|error| settings_error(&error, context))?
                .from_origin(RunOrigin::Settings);
        let own = if context.surface().acts_for_model() {
            own.from_model()
        } else {
            own
        };
        let label_view = settings
            .resolved()
            .beneath(&own)
            .map_err(|error| settings_error(&error, context))?;
        names.push(name.to_owned());
        resolved.push(label_view);
    }
    Ok((names, resolved))
}

/// Opens a replay Response recording from `recording_bytes` (Base64) or
/// `recording_path` on disk, mapping invalid Base64 to `recording_invalid`
/// and preserving `recording_path` even for 0-byte recordings (ADR 0105).
/// For `strict_replay`, validates all incompatible outbound services (both
/// Run-level and per-Label resolved settings plus crawl Hooks in code) and
/// computes pinned `StrictRecordingInput` digests (#4868).
async fn open_replay(
    args: OpenReplayArgs<'_>,
) -> Result<
    (
        Option<goodfetch_engine::response_recording::Replayed>,
        Option<goodfetch_engine::response_recording::StrictRecordingInput>,
    ),
    CallError,
> {
    let OpenReplayArgs {
        recording,
        recording_bytes,
        crawl_hooks,
        checkpoint,
        settings,
        labels:
            ResolvedLabelSettings {
                names: label_names,
                resolved: label_resolved,
            },
        context,
    } = args;
    let Some(recording) = recording.filter(|r| {
        matches!(
            r.mode,
            goodfetch_protocol::run::RecordingMode::Replay
                | goodfetch_protocol::run::RecordingMode::StrictReplay
        )
    }) else {
        return Ok((None, None));
    };
    let strict = recording.mode == goodfetch_protocol::run::RecordingMode::StrictReplay;
    let fingerprint = if strict {
        if let Some(first_hook) = crawl_hooks.first() {
            return Err(CallError::new(
                &goodfetch_protocol::response_cache::REPLAY_NOT_ALLOWED,
                format!(
                    "Strict replay refuses crawl Hook in code `{}` (stage `{}`) because SDK handlers run outside strict-replay confinement.",
                    first_hook.name,
                    first_hook.stage.as_str()
                ),
                &goodfetch_protocol::response_cache::ReplayNotAllowedDetails {
                    reason: Some("incompatible_callback".to_owned()),
                    setting: None,
                    service: Some("callback".to_owned()),
                    layer: None,
                    fix: Some(
                        "Remove crawl Hooks in code (`hooks`) before starting or resuming a `strict_replay` Run."
                            .to_owned(),
                    ),
                },
            ));
        }
        let base_fp = goodfetch_engine::run::validate_strict_replay_for_context(
            settings,
            recording.allow_remote_transfer,
            checkpoint,
            context,
        )
        .await?;
        let mut label_fps: Vec<(&str, String)> = Vec::with_capacity(label_resolved.len());
        for (label_name, resolved) in label_names.iter().zip(label_resolved) {
            let fp = goodfetch_engine::run::validate_strict_replay_for_context(
                resolved,
                recording.allow_remote_transfer,
                checkpoint,
                context,
            )
            .await?;
            label_fps.push((label_name.as_str(), fp));
        }
        let label_fp = (!label_fps.is_empty()).then(|| {
            use sha2::Digest as _;
            let payload = serde_json::json!(label_fps).to_string();
            data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(payload.as_bytes()))
        });
        Some((base_fp, label_fp))
    } else {
        None
    };
    let replayed = crate::policy::open_replay_bytes_or_path(
        &recording.path,
        recording_bytes,
        settings,
        context,
    )
    .await?
    .with_strict(strict);
    let strict_input = fingerprint.map(|(restrictions_fingerprint, label_fingerprint)| {
        goodfetch_engine::response_recording::StrictRecordingInput::new(
            recording,
            replayed.archive_sha256().to_owned(),
            restrictions_fingerprint,
        )
        .with_label_restrictions_fingerprint(label_fingerprint)
    });
    Ok((Some(replayed), strict_input))
}

struct RecordingSetup {
    replayed: Option<goodfetch_engine::response_recording::Replayed>,
    record_path: Option<String>,
    strict_input: Option<goodfetch_engine::response_recording::StrictRecordingInput>,
}

struct StartBudget {
    settings: RunSettings,
    limits: StartLimits,
    timeout: Option<Duration>,
}

struct PartitionTarget {
    router: Option<Arc<dyn PartitionRouter>>,
    initial_held_domains: Vec<String>,
}

struct StartDeclarations {
    opening: Datasets,
    declared: BTreeMap<String, LabelDeclaration>,
    serving: Invariants,
    crawl: Option<CodeFreeCrawl>,
    labels: labels::Declared,
    hooks: Vec<CrawlHookDeclaration>,
}

impl StartDeclarations {
    fn into_kept(self) -> (KeptDeclarations, Vec<CrawlHookDeclaration>) {
        (
            KeptDeclarations {
                datasets: self.opening,
                declared: self.declared,
                payloads: self.serving.payloads().clone(),
                crawl: self.crawl,
            },
            self.hooks,
        )
    }
}

struct KeptDeclarations {
    datasets: Datasets,
    declared: BTreeMap<String, LabelDeclaration>,
    payloads: goodfetch_frontier::payload::PayloadRules,
    crawl: Option<CodeFreeCrawl>,
}

impl KeptDeclarations {
    fn into_tuple(
        self,
    ) -> (
        Datasets,
        BTreeMap<String, LabelDeclaration>,
        goodfetch_frontier::payload::PayloadRules,
        Option<CodeFreeCrawl>,
    ) {
        (self.datasets, self.declared, self.payloads, self.crawl)
    }
}

struct FinishStartedArgs {
    started: Started,
    detached: bool,
    recording: RecordingSetup,
    partition: PartitionTarget,
    context: CallContext,
    crawls: Crawls,
    tiers: FetchTiers,
    sinks: Sinks,
    own_sinks: BTreeSet<String>,
    redeclared: Redeclared,
    budget: StartBudget,
    egress: Policy,
    declarations: StartDeclarations,
    new_answers: Arc<OnceLock<Vec<Enqueued>>>,
    existing_seeds: Option<Vec<Enqueued>>,
}

fn attach_start_recording(
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    recording: RecordingSetup,
    software: String,
) {
    if let Some(replayed) = recording.replayed {
        context
            .engine()
            .recordings()
            .attach(run.identity.id().clone(), replayed);
    } else if let Some(path) = recording.record_path {
        let recorder = context.engine().new_recorder(
            path,
            run.identity.id().clone(),
            software,
            true,
            !context.is_daemon(),
        );
        recorder.attach_run_state(run.state.clone());
        context
            .engine()
            .recordings()
            .attach_recorder(run.identity.id().clone(), recorder);
    }
}

async fn finish_started(args: FinishStartedArgs) -> Result<CrawlStarted, CallError> {
    let FinishStartedArgs {
        started,
        detached,
        recording,
        partition,
        context,
        crawls,
        tiers,
        sinks,
        own_sinks,
        redeclared,
        budget,
        egress,
        declarations,
        new_answers,
        existing_seeds,
    } = args;
    let software = software_label(&context);
    match started {
        Started::New(run) => {
            attach_start_recording(&context, &run, recording, software);
            start_new(StartNewArgs {
                run,
                context: &context,
                limits: budget.limits,
                settings: budget.settings,
                new_answers,
                sinks,
                own_sinks,
                crawls,
                egress,
                serving: declarations.serving,
                opening: declarations.opening,
                partition,
                tiers,
                labels: declarations.labels,
                crawl: declarations.crawl,
                hooks: declarations.hooks,
            })
            .await
        }
        // An interrupted Run resumes under the declarations this start
        // checked (ADR 0102), its driver recording them.
        Started::Interrupted(run_id) => {
            let (kept, hooks) = declarations.into_kept();
            resume_from_start(ResumeFromStartArgs {
                target: ResumeTarget {
                    context: &context,
                    run_id,
                    checkpoint: None,
                    detached,
                },
                recording,
                software,
                budget,
                redeclared,
                crawls: &crawls,
                kept,
                hooks,
                seeds: existing_seeds.unwrap_or_default(),
            })
            .await
        }
        Started::Ended(ended) => {
            let (kept, hooks) = declarations.into_kept();
            redeclared
                .keep(&ended.run_id, kept.into_tuple(), hooks, &crawls)
                .await;
            budget.limits.give(&ended, &context).await?;
            Ok(CrawlStarted {
                started: ended,
                seeds: existing_seeds.unwrap_or_default(),
                partitions: Vec::new(),
            })
        }
    }
}

/// Shows ADR 0016's advisory personal-data notice once for a new crawl whose
/// declared Datasets mark one or more fields with `"x-goodfetch-personal":
/// true`, and records one `personal_data_notice` Audit log entry. Never blocks
/// or delays the Run.
async fn notify_personal_data(
    run: &CrawlRun,
    datasets: &Datasets,
    resolved: &Resolved,
    context: &CallContext,
) {
    let per_dataset = datasets.personal_fields();
    if per_dataset.is_empty() {
        return;
    }
    let fields: Vec<String> = per_dataset
        .iter()
        .flat_map(|(_, fields)| fields.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let purpose: &str = resolved.get(&SITE_PREFERENCES_PURPOSE);
    let joined = fields.join(", ");
    let notice = format!(
        "The Run's schema marks personal-data field(s) {joined} (`\"{PERSONAL_DATA_KEYWORD}\": true`; Purpose: `{purpose}`): review your data-protection obligations (including the CNIL measures for AI training when Purpose is `ai-train`). The Run is not blocked (ADR 0016)."
    );
    tracing::warn!(
        run_id = %run.identity().id(),
        fields = %joined,
        purpose = %purpose,
        "{notice}"
    );
    let warning = RunWarning {
        code: PERSONAL_DATA_WARNING.to_owned(),
        message: notice,
        sessions: Vec::new(),
        folder: None,
        path: None,
        details: None,
    };
    if let Err(error) = run.warnings().warn_once(warning).await {
        tracing::warn!(
            %error,
            run_id = %run.identity().id(),
            "the personal-data notice warning was not kept"
        );
    }
    let datasets_json: Vec<serde_json::Value> = per_dataset
        .into_iter()
        .map(|(dataset, fields)| serde_json::json!({ "dataset": dataset, "fields": fields }))
        .collect();
    let origin = Origin {
        actor: Actor::Engine,
        surface: Some(context.surface()),
        layer: None,
        run_id: Some(run.identity().id().clone()),
    };
    if let Err(error) = context
        .engine()
        .audit()
        .record(
            &origin,
            &PERSONAL_DATA_AUDIT,
            serde_json::json!({
                "fields": fields,
                "datasets": datasets_json,
                "purpose": purpose,
            }),
            run.identity().clock().timestamp(),
        )
        .await
    {
        tracing::error!(
            %error,
            run_id = %run.identity().id(),
            "the personal-data notice was not recorded in the Audit log"
        );
    }
}

/// Weakened settings of a crawl: the Run's own, plus `crawl.trap_links.avoid`
/// when a declared Label switches it off while the Run leaves it on.
fn weakened_settings(
    resolved: &Resolved,
    avoid_trap_links: &labels::TrapLinksAvoidance,
) -> Vec<WeakenedSetting> {
    let mut weakened = resolved.weakened();
    if avoid_trap_links.any_label_off()
        && !weakened
            .iter()
            .any(|setting| setting.key == CRAWL_TRAP_LINKS_AVOID.name)
    {
        weakened.push(WeakenedSetting {
            key: CRAWL_TRAP_LINKS_AVOID.name.to_owned(),
            value: serde_json::Value::Bool(false),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Settings),
            preset: None,
        });
    }
    weakened
}

/// Records `feature_switched_off` in the Audit log once for a new crawl when
/// a declared Label switches `crawl.trap_links.avoid` off while the Run
/// itself leaves it on (when the Run switches it off, the engine's recorded
/// weakening writes the entry).
async fn record_label_trap_links_off(
    run: &CrawlRun,
    labels: &labels::Declared,
    resolved: &Resolved,
    context: &CallContext,
) {
    let avoidance = labels.trap_links_avoidance(resolved);
    if !resolved.get::<bool>(&CRAWL_TRAP_LINKS_AVOID) || !avoidance.any_label_off() {
        return;
    }
    let origin = Origin {
        actor: Actor::Engine,
        surface: Some(context.surface()),
        layer: Some(SettingsLayer::Run),
        run_id: Some(run.identity().id().clone()),
    };
    if let Err(error) = context
        .engine()
        .audit()
        .record(
            &origin,
            &FEATURE_SWITCHED_OFF,
            serde_json::json!({
                "setting": CRAWL_TRAP_LINKS_AVOID.name,
                "value": false,
                "default": (CRAWL_TRAP_LINKS_AVOID.default)(),
            }),
            run.identity().clock().timestamp(),
        )
        .await
    {
        tracing::error!(
            %error,
            run_id = %run.identity().id(),
            "the Label-level trap-links switch-off was not recorded in the Audit log"
        );
    }
}

/// Validates `fetch.*` settings and any proved capabilities required by
/// `fetch.backend_capabilities` (ADRs 0020 and 0033; issue 1124).
async fn check_fetch_tiers(
    settings: &Resolved,
    labels: &goodfetch_fetch_tier::LabelSettings,
    context: &CallContext,
) -> Result<(), CallError> {
    FetchTiers::check(settings, labels, context)?;
    FetchTiers::check_backend_capabilities(
        settings,
        context.engine().home(),
        &context.engine().owner().blocking_threads(),
    )
    .await
}

struct StartNewArgs<'a> {
    run: goodfetch_engine::runs::RunParts,
    context: &'a CallContext,
    limits: StartLimits,
    settings: RunSettings,
    new_answers: Arc<OnceLock<Vec<Enqueued>>>,
    sinks: Sinks,
    own_sinks: BTreeSet<String>,
    crawls: Crawls,
    egress: Policy,
    serving: Invariants,
    opening: Datasets,
    partition: PartitionTarget,
    tiers: FetchTiers,
    labels: labels::Declared,
    crawl: Option<CodeFreeCrawl>,
    hooks: Vec<CrawlHookDeclaration>,
}

/// Starts delivery for a newly created crawl Run after applying its Limits.
async fn start_new(args: StartNewArgs<'_>) -> Result<CrawlStarted, CallError> {
    let StartNewArgs {
        run,
        context,
        limits,
        settings,
        new_answers,
        sinks,
        own_sinks,
        crawls,
        egress,
        serving,
        opening,
        partition:
            PartitionTarget {
                router: partition_router,
                initial_held_domains,
            },
        tiers,
        labels,
        crawl,
        hooks,
    } = args;
    if let Some(router) = partition_router {
        crawls.register_router(run.identity.id().clone(), router);
    }
    // A Sink below the Run's `crawl.min_sink_guarantee` refuses it
    // before it does any work (ADR 0026).
    let declared_datasets: BTreeSet<String> = opening
        .declarations()
        .iter()
        .map(|declaration| declaration.name.clone())
        .collect();
    let run = CrawlRun::started(
        &run,
        context,
        (sinks, settings.resolved()),
        Some(&declared_datasets),
        &own_sinks,
    )
    .await?;
    notify_personal_data(&run, &opening, settings.resolved(), context).await;
    record_label_trap_links_off(&run, &labels, settings.resolved(), context).await;
    let started = RunStarted {
        run_id: run.identity().id().clone(),
        started_as: StartedAs::New,
        lifecycle: Lifecycle::Running,
        needs: Product::Foxhound,
    };
    // Its Limits hold it before its driver sends a request; a
    // crawl they cannot hold ends `failed` rather than run unheld.
    if let Err(error) = limits.give(&started, context).await {
        run.end(delivery::failed(run.identity(), &error)).await;
        return Err(error);
    }
    let seeds = new_answers.get().cloned().unwrap_or_default();
    mark_initial_idle(&run, &settings, &seeds);
    let code_free = CodeFree::of(crawl, &crawls, &tiers, run.identity());
    let yield_policy = crate::yield_check::YieldPolicy::from_resolved(Some(settings.resolved()));
    run.identity().spawn(delivery::drive(delivery::DriveArgs {
        run: Arc::clone(&run),
        context: context.clone(),
        arrivals: crawls
            .open_with_held(&run, egress, serving, opening, initial_held_domains)
            .await,
        crawls,
        settings,
        tiers,
        labels,
        choices: TierChoices::default(),
        code_free,
        hooks,
        yield_policy,
    }));
    Ok(CrawlStarted {
        started,
        seeds,
        partitions: Vec::new(),
    })
}

/// Refuses a Continuous crawl start with `websub_listener_required` when
/// `crawl.syndication.websub.mode: on` and no public HTTP listener address
/// (`http_listener.public_url`) is configured (ADR 0139, issue 1880).
fn check_websub_listener(resolved: &goodfetch_engine::settings::Resolved) -> Result<(), CallError> {
    if !resolved.get::<bool>(&CRAWL_CONTINUOUS) {
        return Ok(());
    }
    let mode = WebSubMode::from_setting(resolved.get::<&str>(&CRAWL_SYNDICATION_WEBSUB_MODE));
    let public_url = resolved
        .get::<Option<&str>>(&HTTP_LISTENER_PUBLIC_URL)
        .filter(|value| !value.trim().is_empty());
    if mode == WebSubMode::On && public_url.is_none() {
        return Err(CallError::new(
            &WEBSUB_LISTENER_REQUIRED,
            "`crawl.syndication.websub.mode: on` requires a public HTTP listener address (`http_listener.public_url`)",
            &serde_json::json!({}),
        ));
    }
    Ok(())
}

/// Refuses `crawl.analysis.budget_scope: all_bodies` when
/// `crawl.analysis.max_pending_bytes` is unset or smaller than
/// `network.max_body_size`, naming both settings and their layers (spec #2194;
/// #3247).
fn check_analysis_budget(resolved: &goodfetch_engine::settings::Resolved) -> Result<(), CallError> {
    goodfetch_engine::response_limits::check_analysis_budget(resolved)
}

/// Marks a newly started keep-alive crawl `idle: true` before its delivery task
/// runs when every initial seed was refused, so an immediate `run.progress()`
/// read sees `idle: true`.
fn mark_initial_idle(run: &CrawlRun, settings: &RunSettings, seeds: &[Enqueued]) {
    if (settings.resolved().get::<bool>(&CRAWL_KEEP_ALIVE)
        || settings.resolved().get::<bool>(&CRAWL_CONTINUOUS))
        && seeds
            .iter()
            .all(|answer| !matches!(answer, Enqueued::Added { .. }))
    {
        crate::progress::show_idle(run, true, None);
    }
}

struct ResumeTarget<'a> {
    context: &'a CallContext,
    run_id: RunId,
    checkpoint: Option<PathBuf>,
    detached: bool,
}

impl<'a> ResumeTarget<'a> {
    fn new(
        context: &'a CallContext,
        run_id: RunId,
        checkpoint: Option<PathBuf>,
        detached: bool,
    ) -> Self {
        Self {
            context,
            run_id,
            checkpoint,
            detached,
        }
    }
}

struct ResumeFromStartArgs<'a> {
    target: ResumeTarget<'a>,
    recording: RecordingSetup,
    software: String,
    budget: StartBudget,
    redeclared: Redeclared,
    crawls: &'a Crawls,
    kept: KeptDeclarations,
    hooks: Vec<CrawlHookDeclaration>,
    seeds: Vec<Enqueued>,
}

/// Attaches any Response recording for a resuming `crawl.start`, resumes the
/// Run (from its local run file or `checkpoint`), and detaches the recording
/// if the resume fails.
async fn resume_from_start(args: ResumeFromStartArgs<'_>) -> Result<CrawlStarted, CallError> {
    let ResumeFromStartArgs {
        target,
        recording,
        software,
        budget,
        redeclared,
        crawls,
        kept,
        hooks,
        seeds,
    } = args;
    let run_id = target.run_id.clone();
    let context = target.context;
    if let Some(replayed) = recording.replayed {
        context
            .engine()
            .recordings()
            .attach(run_id.clone(), replayed);
    } else if let Some(path) = recording.record_path {
        let recorder = context.engine().new_recorder(
            path,
            run_id.clone(),
            software,
            true,
            !context.is_daemon(),
        );
        context
            .engine()
            .recordings()
            .attach_recorder(run_id.clone(), recorder);
    }
    match resume_started(ResumeStartedArgs {
        target,
        budget,
        redeclared,
        crawls,
        kept,
        hooks,
        seeds,
    })
    .await
    {
        Ok(resumed) => Ok(resumed),
        Err(error) => {
            let _ = context.engine().recordings().take_report_of(&run_id);
            Err(error)
        }
    }
}

struct ResumeStartedArgs<'a> {
    target: ResumeTarget<'a>,
    budget: StartBudget,
    redeclared: Redeclared,
    crawls: &'a Crawls,
    kept: KeptDeclarations,
    hooks: Vec<CrawlHookDeclaration>,
    seeds: Vec<Enqueued>,
}

/// Resumes an interrupted crawl under the declarations checked by `crawl.start`.
async fn resume_started(args: ResumeStartedArgs<'_>) -> Result<CrawlStarted, CallError> {
    let ResumeStartedArgs {
        target:
            ResumeTarget {
                context,
                run_id,
                checkpoint,
                detached,
            },
        budget:
            StartBudget {
                settings,
                limits,
                timeout,
            },
        redeclared,
        crawls,
        kept,
        hooks,
        seeds,
    } = args;
    let has_hooks = !hooks.is_empty();
    // A crawl still ending the Run keeps nothing: the reopen is then
    // checked as no start's (ADR 0104's note of #2912). Stage directly for
    // the resumed driver so a concurrent `run.retry_failed` cannot claim it.
    let pending = redeclared
        .keep_for_resume(&run_id, kept.into_tuple(), hooks, crawls)
        .await;
    // When resuming from a Checkpoint, skip `Driving::reopen_check` only when
    // the start kept its declarations AND declared Hooks in code (ADR 0104's
    // note of #3541): a Checkpoint of a crawl with no Hooks still passes
    // `hooks::undeclared`, while a start that declares no Hooks (such as the
    // CLI) cannot silently bypass a Checkpoint's recorded Hooks.
    let redeclared_hooks = pending.is_some() && (checkpoint.is_none() || has_hooks);
    let from_checkpoint = checkpoint.map(|path| FromCheckpoint {
        path,
        rollback: None,
    });
    let opening_guard = crawls.begin_opening(run_id.clone());
    let resumed = match resume_run(
        context,
        run_id,
        from_checkpoint,
        settings,
        timeout,
        ResumeSource::Start {
            redeclared: redeclared_hooks,
            detached,
        },
        Vec::new(),
    )
    .await
    {
        Ok(resumed) => {
            // `with_driver` already installed the driver's own token-keyed
            // opening barrier synchronously before `resume_run` returned
            // `StartedAs::Resumed`, so finishing this caller's guard leaves
            // the driver's barrier armed until `Crawls::open` (or early exit)
            // while releasing immediately on `Ended`.
            opening_guard.finish();
            if let Some(pending) = pending {
                match resumed.started_as {
                    StartedAs::Resumed => pending.commit(),
                    StartedAs::Ended => pending.move_to_kept(),
                    StartedAs::New => pending.cancel(),
                }
            }
            resumed
        }
        Err(error) => {
            opening_guard.finish();
            if let Some(pending) = pending {
                pending.cancel();
            }
            return Err(error);
        }
    };
    limits.give(&resumed, context).await?;
    Ok(CrawlStarted {
        started: resumed,
        seeds,
        partitions: Vec::new(),
    })
}

/// The crawl's settings, opened as a Foxhound Run's from the start's
/// `project` and `settings` layers.
async fn opened_settings(
    params: &mut CrawlStartParams,
    context: &CallContext,
) -> Result<RunSettings, CallError> {
    let (settings, _) = context
        .engine()
        .settings()
        .open(Opening {
            run: Some(Product::Foxhound),
            project: params.project.take(),
            recipe: None,
            settings: run_layer(&params.settings, context)?,
            origin: Some(RunOrigin::Settings),
            registered: context.registered_settings().clone(),
            acting_for_model: context.surface().acts_for_model(),
            exposed: context.exposed(),
        })
        .await
        .map_err(|error| settings_error(&error, context))?;
    Ok(settings)
}

struct InitializeArgs {
    invariants: Invariants,
    declared: BTreeMap<String, LabelDeclaration>,
    datasets: Datasets,
    recording: Option<CodeFreeCrawl>,
    hooks: Vec<CrawlHookDeclaration>,
    keys: Option<Keys>,
    seeding: Policy,
    admitted: Vec<CheckedSeed>,
    membership_writer: Option<MembershipWriter>,
    kept_answers: Arc<OnceLock<Vec<Enqueued>>>,
    batch_start: Option<batch::BatchStartInit>,
}

/// A new crawl's first rows: its `invariants`, declared Labels, Datasets,
/// code-free extraction or declaration and Hooks in code, then its
/// `admitted` seeds, keyed with `keys` when its gates key work items and
/// under the `seeding` egress policy.
fn initialize(args: InitializeArgs) -> Initialize {
    let InitializeArgs {
        invariants,
        declared,
        datasets,
        recording,
        hooks,
        keys,
        seeding,
        admitted,
        membership_writer,
        kept_answers,
        batch_start,
    } = args;
    Box::new(move |connection| {
        invariants.record(connection)?;
        labels::record(connection, &declared)?;
        datasets.record(connection)?;
        code_free::record(connection, recording.as_ref())?;
        hooks::record(connection, &hooks)?;
        if let Some(writer) = membership_writer {
            writer(connection)?;
        }
        let mut positions = match keys {
            Some(keys) => work_items::Positions::keying(connection, keys)?,
            None => work_items::Positions::of(connection)?,
        };
        if let Some(batch_init) = batch_start {
            batch_ledger::init_meta(connection, &batch_init.meta)?;
            let admitted_batch = batch_ledger::admit_inputs(
                connection,
                &mut positions,
                &invariants,
                &seeding,
                &batch_init.work,
                &batch_init.inputs,
                &batch_init.default_label,
            )?;
            let run_epoch = run_row::epoch(connection)?;
            goodfetch_frontier::seeds::answered(connection, &[])?;
            let _ = kept_answers.set(Vec::new());
            let _ = batch_init.result.set(batch::BatchStartResult {
                run_epoch,
                admitted: admitted_batch,
            });
            return Ok(());
        }
        let answers = run_state::admission::admit_seeds(
            connection,
            &mut positions,
            (&seeding, &invariants),
            &admitted,
        )?;
        goodfetch_frontier::seeds::answered(connection, &answers)?;
        let _ = kept_answers.set(answers);
        Ok(())
    })
}

/// Whether a Run `run_id` exists (never when the start names none), returning
/// its original seed answers when it does, which a start under its ID goes on
/// with (ADR 0102), its seeds not admitted again, once it may go on under the
/// crawl's `invariants`: refused with `label_unknown` before any work when
/// a pending request names a Label the crawl no longer declares (ADR
/// 0102), with `payload_schema_changed` when a declared Label's Payload
/// schema changed and a pending
/// Payload of it fails the new one (ADR 0082), with
/// `setting_not_applicable` when the Labels' fragments differ from those
/// the Run began with (ADR 0120), and with `dataset_unknown` or
/// `dataset_key_invalid` when `datasets` drop or key anew a Dataset that
/// holds Records (ADR 0103).
async fn schema_unchanged(
    context: &CallContext,
    run_id: Option<&RunId>,
    checkpoint: Option<&Path>,
    invariants: &Invariants,
    datasets: &Datasets,
) -> Result<Option<Vec<Enqueued>>, CallError> {
    let Some(run_id) = run_id else {
        return Ok(None);
    };
    let declared = invariants.payloads().clone();
    let failed = |error: RunError| run_error(error, context);
    let mut reader = match context.runs().reader(run_id.clone()).await {
        Ok(reader) => reader,
        Err(RunError::NotFound(_)) => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let inspect = move |connection: &rusqlite::Connection| {
        let began = labels::Fragments::read(connection)?;
        let pending = work_items::pending_labels(connection)?;
        let changed = declared.schema_changed(connection, |label| {
            work_items::pending_of(connection, label)
        })?;
        let seeds = goodfetch_frontier::seeds::read(connection)?;
        Ok((began, Began::read(connection)?, pending, changed, seeds))
    };
    let found = if let Some(checkpoint) = checkpoint {
        match reader
            .read_checkpoint(checkpoint.to_path_buf(), RunKind::Crawl, inspect)
            .await
        {
            Ok(Some(CheckpointRead::Matched(found))) => found,
            Ok(Some(CheckpointRead::WrongKind)) => {
                return Err(start_error(StartError::Conflict {
                    run_id: run_id.clone(),
                    differences: vec![StartInput::Kind],
                }));
            }
            Ok(None) => return Ok(None),
            Err(error) => return Err(failed(error)),
        }
    } else {
        match reader.read(inspect).await {
            Ok(found) => found,
            Err(RunError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(failed(error)),
        }
    };
    let (began, began_with, pending, changed, seeds) = found;
    invariants.payloads().resumes(&pending, run_id.as_str())?;
    invariants.fragments().unchanged(&began, run_id)?;
    datasets.resumes(&began_with, run_id.as_str())?;
    match changed {
        None => Ok(Some(seeds)),
        Some(changed) => Err(CallError::new(
            &PAYLOAD_SCHEMA_CHANGED,
            format!(
                "The Label `{}`'s Payload schema changed since the Run `{run_id}` began, and {} of its {} pending Payloads fail it, the first that of crawl request `{}`, so the Run did no work: give the new field a default in the schema, or start a new Run.",
                changed.label, changed.failing, changed.pending, changed.crawl_request_id
            ),
            &changed,
        )),
    }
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

fn map_handoff_state_error(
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

#[cfg(test)]
pub(crate) mod tests;
