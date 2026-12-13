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

/// Token-keyed opening barriers for resumed crawls whose driver has been
/// spawned but has not reached [`Crawls::open`] yet.
#[derive(Default)]
struct OpeningState {
    next_token: u64,
    barriers: BTreeMap<RunId, Vec<(u64, watch::Sender<bool>)>>,
}

/// The live crawls of one engine, plus registered Partition routers for
/// Partitioned crawl runs (so resumes re-attach their router) and opening
/// barriers for resumed crawls whose driver has been spawned but has not
/// reached [`Crawls::open`] yet.
#[derive(Clone, Default)]
pub(crate) struct Crawls {
    live: Arc<Mutex<BTreeMap<RunId, Live>>>,
    opening: Arc<crate::sync::Mutex<OpeningState>>,
    routers: Arc<crate::sync::Mutex<BTreeMap<RunId, Arc<dyn PartitionRouter>>>>,
}

/// Holds one token-keyed opening barrier for a `RunId` and clears only that
/// token on [`Self::finish`] or drop, so a losing concurrent resume or late
/// drop never overwrites, wakes or removes another resume's barrier.
pub(crate) struct OpeningGuard {
    crawls: Crawls,
    run_id: RunId,
    token: u64,
    armed: bool,
}

impl OpeningGuard {
    /// Releases this guard's barrier explicitly and disarms its drop guard.
    pub(crate) fn finish(mut self) {
        self.armed = false;
        self.crawls.finish_opening_token(&self.run_id, self.token);
    }
}

impl Drop for OpeningGuard {
    fn drop(&mut self) {
        if self.armed {
            self.armed = false;
            self.crawls
                .finish_opening_token_on_drop(&self.run_id, self.token);
        }
    }
}

fn remove_opening_token(state: &mut OpeningState, run_id: &RunId, token: u64) {
    let mut empty = false;
    if let Some(entries) = state.barriers.get_mut(run_id) {
        if let Some(pos) = entries.iter().position(|(t, _)| *t == token) {
            let (_, tx) = entries.remove(pos);
            let _ = tx.send(true);
        }
        empty = entries.is_empty();
    }
    if empty {
        state.barriers.remove(run_id);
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
pub(crate) fn indexes_records(run: &RunIdentity) -> bool {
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
        let initial_held = invariants.held_incoming_domains();
        self.open_with_held(run, egress, invariants, datasets, initial_held)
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
        invariants.mark_held_incoming(&initial_held_domains);
        let identity = run.identity();
        let datasets = datasets.keeping_records(keeps_records(identity), indexes_records(identity));
        let (joining, joined) = mpsc::channel(JOINING);
        let (asking, asked) = run_state::mailbox(identity.metrics().counted_work().clone());
        let staging = Staging::bounded(get_or_default(
            identity.settings().map(RunSettings::resolved),
            &CRAWL_MAX_STAGED_ENQUEUES,
        ));
        let egress = Arc::new(egress);
        let intake = Intake::default();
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

    /// Marks `run_id` as opening under a fresh monotonic token so
    /// [`Self::live`], [`Self::join`] and [`AttemptStaging::staging_of`] wait
    /// for its spawned resume driver to register in `live` (or exit) before
    /// answering `None`.
    pub(crate) fn begin_opening(&self, run_id: RunId) -> OpeningGuard {
        let mut state = self.opening.lock();
        state.next_token += 1;
        let token = state.next_token;
        let (tx, _rx) = watch::channel(false);
        state
            .barriers
            .entry(run_id.clone())
            .or_default()
            .push((token, tx));
        OpeningGuard {
            crawls: self.clone(),
            run_id,
            token,
            armed: true,
        }
    }

    fn finish_opening_token(&self, run_id: &RunId, token: u64) {
        let mut state = self.opening.lock();
        remove_opening_token(&mut state, run_id, token);
    }

    fn finish_opening_token_on_drop(&self, run_id: &RunId, token: u64) {
        let Some(mut state) = self.opening.lock_on_drop() else {
            return;
        };
        remove_opening_token(&mut state, run_id, token);
    }

    /// Waits until every active opening barrier for `run_id` has released.
    async fn wait_if_opening(&self, run_id: &RunId) {
        loop {
            let waiting = self
                .opening
                .lock()
                .barriers
                .get(run_id)
                .and_then(|entries| entries.first())
                .map(|(_, tx)| tx.subscribe());
            let Some(mut rx) = waiting else {
                return;
            };
            let _ = rx.wait_for(|done| *done).await;
        }
    }

    async fn live_now(&self, run_id: &RunId) -> Option<LiveCrawl> {
        self.live.lock().await.get(run_id).map(|live| LiveCrawl {
            run: Arc::clone(&live.run),
            egress: Arc::clone(&live.egress),
            invariants: live.invariants.clone(),
            asking: live.asking.clone(),
            staging: live.staging.clone(),
            datasets: live.datasets.clone(),
        })
    }

    async fn joining_now(&self, run_id: &RunId) -> Option<mpsc::Sender<Server>> {
        self.live
            .lock()
            .await
            .get(run_id)
            .map(|live| live.joining.clone())
    }

    async fn staging_now(&self, run_id: &RunId) -> Option<Arc<dyn AttemptWrites>> {
        let crawls = self.live.lock().await;
        let live = crawls.get(run_id).filter(|live| !live.run.is_decided())?;
        let writes: Arc<dyn AttemptWrites> = Arc::new(live.staging.clone());
        Some(writes)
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
        if let Some(live) = self.live_now(run_id).await {
            return Some(live);
        }
        self.wait_if_opening(run_id).await;
        self.live_now(run_id).await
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
        let joining = if let Some(joining) = self.joining_now(run_id).await {
            joining
        } else {
            self.wait_if_opening(run_id).await;
            self.joining_now(run_id).await?
        };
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
            if let Some(writes) = self.staging_now(run_id).await {
                return Some(writes);
            }
            self.wait_if_opening(run_id).await;
            self.staging_now(run_id).await
        })
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::run_state::RunStateOptions;
    use goodfetch_engine::staging::AttemptStaging as _;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{
        CallContext, Channel, Composition, Contribution, Dependencies, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::crawl::CRAWL_SERVE;
    use goodfetch_protocol::run::{RunId, RunParams, RunReport};
    use goodfetch_test_support::TestEnv;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::oneshot;

    use super::Crawls;

    fn poll_once<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        future.poll(&mut cx)
    }

    #[test]
    fn opening_barrier_isolates_concurrent_tokens_and_blocks_live_and_staging_of() {
        goodfetch_test_support::runtime().block_on(async {
            let crawls = Crawls::default();
            let run_id = RunId::parse("raced").unwrap();

            let winner = crawls.begin_opening(run_id.clone());
            let loser = crawls.begin_opening(run_id.clone());

            let mut live_wait = pin!(crawls.live(&run_id));
            let mut staging_wait = pin!(crawls.staging_of(&run_id));
            assert!(poll_once(live_wait.as_mut()).is_pending());
            assert!(poll_once(staging_wait.as_mut()).is_pending());

            // Losing concurrent resume drops its guard: must NOT wake or remove
            // the winner's barrier.
            drop(loser);
            tokio::task::yield_now().await;
            assert!(poll_once(live_wait.as_mut()).is_pending());
            assert!(poll_once(staging_wait.as_mut()).is_pending());

            winner.finish();
            assert!(live_wait.await.is_none());
            assert!(staging_wait.await.is_none());
        });
    }

    #[test]
    fn opening_barrier_blocks_join_until_opened_and_later_resume_stays_isolated() {
        let env = TestEnv::new();
        goodfetch_test_support::runtime().block_on(async {
            let crawls = Crawls::default();
            let run_id = RunId::parse("join-opening").unwrap();
            let (tx_ctx, rx_ctx) = oneshot::channel::<CallContext>();
            let tx_slot = Arc::new(crate::sync::Mutex::new(Some(tx_ctx)));

            let contribution = Contribution::new("test-serving").with_handler(Handler::new(
                &CRAWL_SERVE,
                move |_params: RunParams, context: CallContext| {
                    let tx_slot = Arc::clone(&tx_slot);
                    async move {
                        if let Some(tx) = tx_slot.lock().take() {
                            let _ = tx.send(context);
                        }
                        Err::<RunReport, _>(goodfetch_engine::CallError::protocol(
                            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                            "captured context".to_owned(),
                        ))
                    }
                },
            ));
            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("1.4.0").unwrap(),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(contribution);
            let engine = Engine::new(identity, &composition).unwrap();

            #[expect(
                clippy::disallowed_methods,
                reason = "unit test runs on the test Clock and Entropy (ADR 0059)"
            )]
            let dependencies = Dependencies {
                environment: std::collections::BTreeMap::new(),
                keychain: goodfetch_engine::secrets::Keychain::absent(),
                home: Home::new(env.home().to_owned()),
                clock: Clock::paused(env.start_time()),
                entropy: Entropy::seeded(env.seed()),
                blocking: BlockingPolicy::Inline,
                run_state_location: RunStateLocation::PerMajor,
                run_state: RunStateOptions::default(),
                politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            };

            let (network, dialer) = transport::in_memory();
            let client = async {
                let (reader, mut writer) = dialer.connect().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let hello = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "rust",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                    }
                });
                writer
                    .write_all(format!("{hello}\n").as_bytes())
                    .await
                    .unwrap();
                let _ = lines.next_line().await.unwrap();
                let serve = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "crawl.serve",
                    "params": { "run_id": "join-opening" }
                });
                writer
                    .write_all(format!("{serve}\n").as_bytes())
                    .await
                    .unwrap();
                let _ = lines.next_line().await.unwrap();

                let context = rx_ctx.await.unwrap();
                let winner = crawls.begin_opening(run_id.clone());
                let loser = crawls.begin_opening(run_id.clone());
                let mut join_wait = pin!(crawls.join(&run_id, context.clone()));
                assert!(poll_once(join_wait.as_mut()).is_pending());

                drop(loser);
                tokio::task::yield_now().await;
                assert!(poll_once(join_wait.as_mut()).is_pending());

                drop(winner);
                assert!(join_wait.await.is_none());

                // A later resume's barrier stays armed independently.
                let second = crawls.begin_opening(run_id.clone());
                let mut second_join = pin!(crawls.join(&run_id, context));
                assert!(poll_once(second_join.as_mut()).is_pending());
                drop(second);
                assert!(second_join.await.is_none());
            };
            let (served, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client
            );
            served.unwrap();
        });
    }

    #[test]
    fn opening_guard_drop_while_unwinding_on_poisoned_mutex_does_not_abort() {
        let crawls = Crawls::default();
        let run_id = RunId::parse("poisoned").unwrap();
        let guard = crawls.begin_opening(run_id);

        // Poison `crawls.opening` by panicking while holding the lock.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = crawls.opening.lock();
            panic!("simulated panic while holding opening lock");
        }));

        // Unwind with `guard` in scope: `OpeningGuard::drop` must use
        // `lock_on_drop` / `lock_if_live` so unwinding does not double-panic.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = guard;
            panic!("outer unwind with armed OpeningGuard");
        }));
        assert!(result.is_err());
    }
}
