//! The Connections that serve a crawl's handler requests (ADRs 0024 and
//! 0081): the one that started the crawl, then each that calls
//! `crawl.serve`, as `workers=N` handler processes do through an Attached
//! engine's private endpoint or a Daemon. A crawl's delivery takes each
//! Connection that joins its live Run, and leases work items to it until
//! it leaves, when its `crawl.serve` call ends, or its Connection ends. A
//! handler's enqueue, a seed added to the running crawl and a re-admission
//! reach the live crawl's Run state through it too, over the mailbox of
//! the delivery loop that owns it (ADR 0142), while its intake is open: a
//! crawl about to end closes it ([`Intake`]). Each
//! live crawl's attempts stage their outputs in its staging, which the
//! engine also stages the Key-value store writes made through an attempt
//! in, asking these live crawls by Run ID ([`AttemptStaging`]), and
//! check each Record they push or commit against its Datasets, read and
//! built once as it opened (ADR 0138).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_dataset::Datasets;
use goodfetch_engine::CallContext;
use goodfetch_engine::egress::Policy;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::{RunSettings, get_or_default};
use goodfetch_engine::staging::{AttemptStaging, AttemptWrites, StagingOf};
use goodfetch_protocol::foxhound::crawl::CRAWL_MAX_STAGED_ENQUEUES;
use goodfetch_protocol::foxhound::search::DATASET_SEARCH_INDEX;
use goodfetch_protocol::foxhound::settings::DATASET_RECORDS;
use goodfetch_protocol::run::RunId;
use tokio::sync::{mpsc, oneshot, watch};

use crate::sync::AsyncMutex as Mutex;

use crate::crawl_run::CrawlRun;
use crate::intake::Intake;
use crate::invariants::Invariants;
use crate::partition::PartitionRouter;
use crate::run_state::{self, Asked, Asking};
use crate::staging::Staging;

/// A Connection that joined a crawl, and the sign that it left: the
/// sending half of `left` drops when its `crawl.serve` call ends.
pub(crate) struct Server {
    /// The context of its call, whose Connection's Client its handler
    /// requests go to and its handlers' browser pages are opened for.
    pub(crate) context: CallContext,
    /// Closed once it no longer takes new work items.
    pub(crate) left: oneshot::Receiver<()>,
}

/// A live crawl: its Run, the way in for Connections that join it, and
/// how other tasks ask its Run state.
struct Live {
    run: Arc<CrawlRun>,
    egress: Arc<Policy>,
    invariants: Invariants,
    joining: mpsc::Sender<Server>,
    asking: Asking,
    staging: Staging,
    datasets: Datasets,
}

/// What a seed added to a live crawl, or a handler's enqueue, reaches:
/// its Run, the domain policy its Frontier judges each URL by, and how it
/// asks the crawl's Run state.
pub(crate) struct LiveCrawl {
    /// The crawl's record of its Run.
    pub(crate) run: Arc<CrawlRun>,
    /// The Run's domain policy.
    pub(crate) egress: Arc<Policy>,
    /// What each of its admissions reads, built once.
    pub(crate) invariants: Invariants,
    /// How a call asks the crawl's Run state, which its delivery loop
    /// owns.
    pub(crate) asking: Asking,
    /// Where its attempts stage their outputs.
    pub(crate) staging: Staging,
    /// The Datasets it declares, which each pushed Record is checked
    /// against.
    pub(crate) datasets: Datasets,
}

/// A crawl opened to Connections that join it and to seeds added to it.
pub(crate) struct Opened {
    /// Where joining Connections arrive.
    pub(crate) joined: mpsc::Receiver<Server>,
    /// What other tasks ask of its Run state, for its delivery loop to
    /// answer.
    pub(crate) asked: Asked,
    /// How its pages' redirect chains ask the same.
    pub(crate) asking: Asking,
    /// Where its attempts stage their outputs until they commit.
    pub(crate) staging: Staging,
    /// The Run's domain policy, which judges each redirect hop.
    pub(crate) egress: Arc<Policy>,
    /// What each of its admissions reads, built once.
    pub(crate) invariants: Invariants,
    /// Whether it still takes new work, which each job that gives it
    /// work checks, and its delivery closes before it ends the Run.
    pub(crate) intake: Intake,
    /// The Datasets it declares, which each committed Record is checked
    /// against.
    pub(crate) datasets: Datasets,
    /// Domains held fenced on start until their incoming Partition handoff is
    /// acknowledged (ADR 0054).
    pub(crate) initial_held_domains: Vec<String>,
}

/// How many joining Connections wait for a crawl's delivery to take them:
/// one more waits in its `crawl.serve` call until the delivery takes one.
const JOINING: usize = 16;

/// The live crawls of one engine, plus registered Partition routers for
/// Partitioned crawl runs (so resumes re-attach their router) and opening
/// barriers for resumed crawls whose driver has been spawned but has not
/// reached [`Crawls::open`] yet.
#[derive(Clone, Default)]
pub(crate) struct Crawls {
    live: Arc<Mutex<BTreeMap<RunId, Live>>>,
    opening: Arc<crate::sync::Mutex<BTreeMap<RunId, watch::Sender<bool>>>>,
    routers: Arc<crate::sync::Mutex<BTreeMap<RunId, Arc<dyn PartitionRouter>>>>,
}

/// Clears a crawl's opening barrier on drop unless disarmed, so an early exit
/// or failed resume never leaves callers of [`Crawls::live`] waiting.
pub(crate) struct OpeningGuard {
    crawls: Crawls,
    run_id: RunId,
    armed: bool,
}

impl OpeningGuard {
    /// Hands responsibility for clearing the barrier to the spawned driver.
    pub(crate) fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        if self.armed {
            self.crawls.finish_opening(&self.run_id);
        }
    }
}

/// Whether the crawl `run` keeps Records, its `dataset.records` (ADR 0138):
/// off, it checks and commits none.
pub(crate) fn keeps_records(run: &RunIdentity) -> bool {
    get_or_default(run.settings().map(RunSettings::resolved), &DATASET_RECORDS)
}

/// Whether the crawl `run` indexes the Records it keeps for full-text
/// search, its `dataset.search.index` (ADR 0138): off, it writes no index
/// row.
fn indexes_records(run: &RunIdentity) -> bool {
    get_or_default(
        run.settings().map(RunSettings::resolved),
        &DATASET_SEARCH_INDEX,
    )
}

impl Crawls {
    /// Opens the crawl `run`, under its domain policy `egress`, with the
    /// `invariants` its admissions read and the Datasets it declares,
    /// keeping Records in them as its `dataset.records` says, to
    /// Connections that join it and to seeds added to it, and answers where
    /// each arrives.
    pub(crate) async fn open(
        &self,
        run: &Arc<CrawlRun>,
        egress: Policy,
        invariants: Invariants,
        datasets: Datasets,
    ) -> Opened {
        self.open_with_held(run, egress, invariants, datasets, Vec::new())
            .await
    }

    pub(crate) async fn open_with_held(
        &self,
        run: &Arc<CrawlRun>,
        egress: Policy,
        invariants: Invariants,
        datasets: Datasets,
        initial_held_domains: Vec<String>,
    ) -> Opened {
        let identity = &run.browser.identity;
        let datasets = datasets.keeping_records(keeps_records(identity), indexes_records(identity));
        let (joining, joined) = mpsc::channel(JOINING);
        let (asking, asked) = run_state::mailbox(identity.metrics().counted_work().clone());
        let staging = Staging::bounded(get_or_default(
            identity.settings().map(RunSettings::resolved),
            &CRAWL_MAX_STAGED_ENQUEUES,
        ));
        let egress = Arc::new(egress);
        let intake = Intake::default();
        {
            self.live.lock().await.insert(
                identity.id().clone(),
                Live {
                    run: Arc::clone(run),
                    egress: Arc::clone(&egress),
                    invariants: invariants.clone(),
                    joining,
                    asking: asking.clone(),
                    staging: staging.clone(),
                    datasets: datasets.clone(),
                },
            );
        }
        self.finish_opening(identity.id());
        Opened {
            joined,
            asked,
            asking,
            staging,
            egress,
            invariants,
            intake,
            datasets,
            initial_held_domains,
        }
    }

    /// Marks `run_id` as opening so [`Self::live`] waits for its spawned
    /// resume driver to register in `live` (or exit) before answering `None`.
    pub(crate) fn begin_opening(&self, run_id: RunId) -> OpeningGuard {
        let (tx, _rx) = watch::channel(false);
        if let Some(previous) = self.opening.lock().insert(run_id.clone(), tx) {
            let _ = previous.send(true);
        }
        OpeningGuard {
            crawls: self.clone(),
            run_id,
            armed: true,
        }
    }

    /// Returns a drop guard that clears any opening barrier for `run_id` when
    /// a resumed crawl driver exits before calling [`Self::open`].
    pub(crate) fn finish_opening_on_drop(&self, run_id: RunId) -> OpeningGuard {
        OpeningGuard {
            crawls: self.clone(),
            run_id,
            armed: true,
        }
    }

    /// Releases any callers waiting in [`Self::live`] for `run_id` to open.
    pub(crate) fn finish_opening(&self, run_id: &RunId) {
        if let Some(tx) = self.opening.lock().remove(run_id) {
            let _ = tx.send(true);
        }
    }

    /// Registers a [`PartitionRouter`] for `run_id` so a resume re-attaches it.
    pub(crate) fn register_router(&self, run_id: RunId, router: Arc<dyn PartitionRouter>) {
        self.routers.lock().insert(run_id, router);
    }

    /// Looks up the registered [`PartitionRouter`] for `run_id`, if any.
    pub(crate) fn router(&self, run_id: &RunId) -> Option<Arc<dyn PartitionRouter>> {
        self.routers.lock().get(run_id).cloned()
    }

    /// What adds to the live crawl `run_id`, if this engine runs it.
    pub(crate) async fn live(&self, run_id: &RunId) -> Option<LiveCrawl> {
        let waiting = self
            .opening
            .lock()
            .get(run_id)
            .map(watch::Sender::subscribe);
        if let Some(mut rx) = waiting {
            let _ = rx.wait_for(|done| *done).await;
        }
        self.live.lock().await.get(run_id).map(|live| LiveCrawl {
            run: Arc::clone(&live.run),
            egress: Arc::clone(&live.egress),
            invariants: live.invariants.clone(),
            asking: live.asking.clone(),
            staging: live.staging.clone(),
            datasets: live.datasets.clone(),
        })
    }

    /// Closes the crawl `run_id`: no Connection joins it again.
    pub(crate) async fn close(&self, run_id: &RunId) {
        self.live.lock().await.remove(run_id);
    }

    /// Joins the Connection of the call `context` to the live crawl
    /// `run_id`, until the answered sender drops; `None` when no such crawl
    /// is open, or it ended before its delivery took the Connection. While
    /// [`JOINING`] Connections already wait for its delivery, it waits too.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before it answers joins nothing.
    pub(crate) async fn join(
        &self,
        run_id: &RunId,
        context: CallContext,
    ) -> Option<oneshot::Sender<()>> {
        let (stays, left) = oneshot::channel();
        let joining = self.live.lock().await.get(run_id)?.joining.clone();
        joining.send(Server { context, left }).await.ok()?;
        Some(stays)
    }
}

impl AttemptStaging for Crawls {
    /// The staging of the live crawl `run_id`, while its Run's end is not
    /// decided: a crawl is closed only after its delivery ended its Run,
    /// or never when its delivery is cancelled, and a write staged once
    /// `Runs::live` no longer finds the Run answers `run_not_found`.
    fn staging_of<'a>(&'a self, run_id: &'a RunId) -> StagingOf<'a> {
        Box::pin(async move {
            let crawls = self.live.lock().await;
            let live = crawls
                .get(run_id)
                .filter(|live| !live.run.end.is_decided())?;
            let writes: Arc<dyn AttemptWrites> = Arc::new(live.staging.clone());
            Some(writes)
        })
    }
}
