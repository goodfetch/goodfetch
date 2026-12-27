//! The model-based test of `lease` (ADR 0060; TESTING.md, Model-based
//! tests and crashes in one process): a Run's work items in a run file on
//! real SQLite through the crash VFS, leased with the default 70 s lease on
//! the paused `Clock`, whose attempts commit, renew, release and end as the
//! generated steps say while the clock advances, and which may crash or
//! lose power. Each commit is an attempt's outcome, its one job of the
//! writer (ADR 0138): the link its attempt left to it, keyed as it is
//! added, and its Records; what its page taught the Frontier is no part of
//! it, taught at a batch's end whether the commit counts or not (#2169). A reference
//! model of the leases says whether each commit counts: only one made
//! while its lease holds, unreleased, and while the run file still holds
//! that lease of its work item; a late commit is refused with
//! `lease_lost`. After every step the run file holds each counted
//! commit's Records once and its link, and nothing of a
//! refused one, and each work item's status is the model's. A lease is
//! taken as an attempt's claim is, in a write that needs no sync of its
//! own (ADR 0138's note of #1926); after a crash, the file the next process
//! opens passes `PRAGMA integrity_check` (in `after_crash`) and still holds
//! every counted commit whole, no page half written, and each work item's
//! status but that a lease whose claim a power cut took may read pending
//! again: a lost claim costs a fetch, never an outcome that was told. It
//! runs at `full`, where each attempt's writes are a batch of their own, so
//! the file shows each commit as it is answered; the crawl's Run state
//! model covers the open batch of `batch` (ADR 0142). 16 cases in the
//! Quick suite and 256 in the Pre-merge suite (`proptest_config`). One
//! fixed run of the same steps writes the `goodfetch::lease` trace that the
//! run fencing model's trace spec validates (`trace/one-run.ndjson`).

use goodfetch_protocol::point_in_time;
use std::time::{Duration, SystemTime};

use goodfetch_engine::admission::Keys;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::LeaseCheck as _;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::run_state::{
    Durability, RunState, RunStateError, RunStateOptions, RunStateTables, Syncing,
};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::foxhound::crawl::{RequestSeed, Seed};
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_test_support::{CapturedLog, CrashKind, CrashVfs, TestEnv, after_crash, model_trace};
use proptest::prelude::*;
use proptest::sample::Index;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tracing_subscriber::layer::SubscriberExt as _;

use super::DEFAULT_LEASE;
use crate::attempt_outcome::{Ended, Ending, Outcome};
use crate::invariants::fixture;
use crate::lease::{CommitError, Leases, TARGET, WorkItemLease};
use crate::staging::Staging;
use crate::work_items::{self, Changed, Failure, Unsuccessful};

#[derive(Clone, Debug)]
enum Transition {
    /// The next pending work item is leased to a new attempt.
    Lease,
    /// The monotonic clock moves on this many seconds.
    Advance(u64),
    /// An attempt's lease is renewed for this many seconds from now.
    Renew(Pick, u64),
    /// An attempt ends and gives its lease back.
    Release(Pick),
    /// The driver settles an attempt whose lease ended: its work item
    /// returns to pending, when the run file still holds that lease.
    Settle(Pick),
    /// An attempt commits this many Records.
    Commit(Pick, u8),
    /// The process crashes or the power goes; the case ends with the file
    /// the next process opens.
    Crash(CrashKind),
}

/// The attempt a transition names: one proptest drew, or, in the trace
/// test's fixed steps, the one at a position in grant order.
#[derive(Clone, Copy, Debug)]
enum Pick {
    Drawn(Index),
    At(usize),
}

impl Pick {
    /// Its position among `count` attempts.
    fn index(self, count: usize) -> usize {
        match self {
            Self::Drawn(index) => index.index(count),
            Self::At(position) => position,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Pending,
    Leased,
    Succeeded,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Leased => "leased",
            Self::Succeeded => "succeeded",
        }
    }
}

#[derive(Clone, Debug)]
struct Item {
    status: Status,
    epoch: u64,
}

#[derive(Clone, Debug)]
struct Attempt {
    item: usize,
    epoch: u64,
    /// When its lease ends, in seconds of the clock.
    expires_at: u64,
    released: bool,
}

impl Attempt {
    fn holds_at(&self, now: u64) -> bool {
        !self.released && now < self.expires_at
    }
}

/// What the leases must give: the clock, each work item and attempt, the
/// Records committed, and whether the last commit counted.
#[derive(Clone, Debug)]
struct Model {
    now: u64,
    items: Vec<Item>,
    attempts: Vec<Attempt>,
    committed: Vec<Value>,
    last_commit: Option<bool>,
    crashed: bool,
}

fn record(attempt: &Attempt, number: u8) -> Value {
    json!({ "item": attempt.item + 1, "epoch": attempt.epoch, "number": number })
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Transition;

    fn init_state() -> BoxedStrategy<Self> {
        (1_usize..4)
            .prop_map(|count| Self {
                now: 0,
                items: vec![
                    Item {
                        status: Status::Pending,
                        epoch: 0,
                    };
                    count
                ],
                attempts: Vec::new(),
                committed: Vec::new(),
                last_commit: None,
                crashed: false,
            })
            .boxed()
    }

    fn transitions(_: &Self) -> BoxedStrategy<Transition> {
        prop_oneof![
            3 => Just(Transition::Lease),
            3 => (0_u64..80).prop_map(Transition::Advance),
            2 => (any::<Index>(), 1_u64..80).prop_map(|(attempt, seconds)| Transition::Renew(Pick::Drawn(attempt), seconds)),
            1 => any::<Index>().prop_map(|attempt| Transition::Release(Pick::Drawn(attempt))),
            2 => any::<Index>().prop_map(|attempt| Transition::Settle(Pick::Drawn(attempt))),
            3 => (any::<Index>(), 0_u8..3).prop_map(|(attempt, count)| Transition::Commit(Pick::Drawn(attempt), count)),
            1 => prop_oneof![Just(CrashKind::Process), Just(CrashKind::PowerCut)].prop_map(Transition::Crash),
        ]
        .boxed()
    }

    fn apply(mut model: Self, transition: &Transition) -> Self {
        model.last_commit = None;
        if model.crashed {
            return model;
        }
        let now = model.now;
        let chosen = |index: &Pick, attempts: &[Attempt]| {
            (!attempts.is_empty()).then(|| index.index(attempts.len()))
        };
        match transition {
            Transition::Lease => {
                if let Some(item) = model
                    .items
                    .iter()
                    .position(|item| item.status == Status::Pending)
                {
                    let item_state = &mut model.items[item];
                    item_state.status = Status::Leased;
                    item_state.epoch += 1;
                    model.attempts.push(Attempt {
                        item,
                        epoch: item_state.epoch,
                        expires_at: now + DEFAULT_LEASE.as_secs(),
                        released: false,
                    });
                }
            }
            Transition::Advance(seconds) => model.now += seconds,
            Transition::Renew(index, seconds) => {
                if let Some(index) = chosen(index, &model.attempts) {
                    let attempt = &mut model.attempts[index];
                    if attempt.holds_at(now) {
                        attempt.expires_at = attempt.expires_at.max(now + seconds);
                    }
                }
            }
            Transition::Release(index) => {
                if let Some(index) = chosen(index, &model.attempts) {
                    let attempt = &mut model.attempts[index];
                    if attempt.holds_at(now) {
                        attempt.released = true;
                    }
                }
            }
            Transition::Settle(index) => {
                if let Some(index) = chosen(index, &model.attempts) {
                    let attempt = &model.attempts[index];
                    let item = &mut model.items[attempt.item];
                    if !attempt.holds_at(now)
                        && item.status == Status::Leased
                        && item.epoch == attempt.epoch
                    {
                        item.status = Status::Pending;
                    }
                }
            }
            Transition::Commit(index, count) => {
                if let Some(index) = chosen(index, &model.attempts) {
                    let attempt = model.attempts[index].clone();
                    let item = &mut model.items[attempt.item];
                    let counts = attempt.holds_at(now)
                        && item.status == Status::Leased
                        && item.epoch == attempt.epoch;
                    if counts {
                        item.status = Status::Succeeded;
                        model
                            .committed
                            .extend((0..*count).map(|number| record(&attempt, number)));
                        // Its link, added pending at the next position.
                        model.items.push(Item {
                            status: Status::Pending,
                            epoch: 0,
                        });
                    }
                    model.last_commit = Some(counts);
                }
            }
            Transition::Crash(_) => model.crashed = true,
        }
        model
    }
}

/// The leases under test: a run file on the crash VFS, its writer, and the
/// lease of each attempt, in grant order.
struct Subject {
    runtime: Runtime,
    _env: TestEnv,
    vfs: CrashVfs,
    path: String,
    owner: TaskOwner,
    state: Option<RunState>,
    leases: Leases,
    staging: Staging,
    attempts: Vec<(work_items::Leased, WorkItemLease)>,
    finished: bool,
}

impl Subject {
    fn state(&self) -> &RunState {
        self.state
            .as_ref()
            .expect("invariant: the writer is open until the case ends")
    }

    fn attempt(&self, index: Pick) -> Option<(work_items::Leased, WorkItemLease)> {
        (!self.attempts.is_empty()).then(|| self.attempts[index.index(self.attempts.len())].clone())
    }

    /// The writer stops and the test's tasks end.
    fn close(&mut self) {
        self.state = None;
        self.attempts.clear();
        self.runtime.block_on(self.owner.wait());
    }
}

/// Whether every link a commit added is keyed.
fn keyed(connection: &Connection) -> bool {
    let unkeyed: i64 = connection
        .prepare("SELECT count(*) FROM work_items WHERE url LIKE '%/link/%' AND domain_key IS NOT 'shop.test'")
        .unwrap()
        .query_row([], |row| row.get(0))
        .unwrap();
    unkeyed == 0
}

/// Each Record's data, and each work item's status, as the file holds them.
fn stored(connection: &Connection) -> (Vec<Value>, Vec<String>) {
    let mut records = connection
        .prepare("SELECT data FROM records ORDER BY dataset, number")
        .unwrap();
    let records = records
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|data| serde_json::from_str(&data.unwrap()).unwrap())
        .collect();
    let mut statuses = connection
        .prepare("SELECT status FROM work_items ORDER BY position")
        .unwrap();
    let statuses = statuses
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (records, statuses)
}

fn sorted(mut values: Vec<Value>) -> Vec<Value> {
    values.sort_by_key(Value::to_string);
    values
}

impl StateMachineTest for Subject {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(model: &Model) -> Self {
        let env = TestEnv::new();
        let folder = env
            .folder()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .replace(' ', "-");
        let vfs = CrashVfs::register(&format!("lease-model-{folder}"), env.seed()).unwrap();
        let runtime = goodfetch_test_support::runtime();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let path = env.folder().join("run.sqlite");
        let seeds: Vec<Seed> = (1..=model.items.len())
            .map(|page| page_seed(&format!("https://shop.test/{page}")))
            .collect();
        let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
            name: "pages".to_owned(),
            schema: None,
            key: Vec::new(),
        }])
        .unwrap();
        let declared = datasets.clone();
        let staging = Staging::default();
        let staged = staging.clone();
        let (state, leases) = runtime.block_on(async {
            let state = RunState::open(
                path.clone(),
                &RunStateOptions {
                    vfs: Some(vfs.name().to_owned()),
                    durability: Durability::FULL,
                    ..RunStateOptions::default()
                },
                vec![
                    work_items::TABLES,
                    crate::labels::TABLES,
                    goodfetch_dataset::TABLES,
                    goodfetch_frontier::VISITED_TABLES,
                    goodfetch_frontier::SCOPE_TABLES,
                    goodfetch_frontier::BOUNDS_TABLES,
                    goodfetch_frontier::RULES_TABLES,
                    goodfetch_frontier::payload::TABLES,
                    crate::invariants::fixture::PAGE_DECLARED,
                    goodfetch_frontier::sitemap::TABLES,
                    goodfetch_frontier::syndication::TABLES,
                    goodfetch_frontier::trap_links::TABLES,
                ],
                1,
                &owner,
            )
            .await
            .unwrap();
            state
                .write(move |connection| {
                    datasets.record(connection)?;
                    let invariants =
                        fixture::within(connection, goodfetch_frontier::Scope::default())?;
                    work_items::admit_seeds(
                        connection,
                        &mut work_items::Positions::of(connection)?,
                        &invariants,
                        &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                        &fixture::checked(&invariants, seeds),
                    )
                    .map(drop)
                })
                .await
                .unwrap();
            (
                state,
                Leases::new(Clock::paused(env.start_time()), "model", 1)
                    .checking_against(declared)
                    .staging_in(staged)
                    .keyed_by(Keys::new(|_| "shop.test".to_owned())),
            )
        });
        Self {
            runtime,
            _env: env,
            vfs,
            path: path.to_string_lossy().into_owned(),
            owner,
            state: Some(state),
            leases,
            staging,
            attempts: Vec::new(),
            finished: false,
        }
    }

    fn apply(mut subject: Self, model: &Model, transition: Transition) -> Self {
        if subject.finished {
            return subject;
        }
        match transition {
            Transition::Lease => {
                let state = subject.state().clone();
                let leased = subject
                    .runtime
                    .block_on(state.write_with(Syncing::Deferred { charged: 0 }, |connection| {
                        let first: Vec<String> = connection
                            .prepare("SELECT id FROM work_items WHERE status = 'pending' ORDER BY position LIMIT 1")?
                            .query_map([], |row| row.get(0))?
                            .collect::<rusqlite::Result<_>>()?;
                        work_items::lease(connection, &first)
                    }))
                    .unwrap();
                for leased in leased {
                    let _clock = subject.runtime.enter();
                    let lease = subject.leases.grant(
                        crate::lease::request_ref(&leased.crawl_request),
                        leased.lease_epoch,
                        DEFAULT_LEASE,
                    );
                    subject.attempts.push((leased, lease));
                }
            }
            Transition::Advance(seconds) => subject
                .runtime
                .block_on(tokio::time::advance(Duration::from_secs(seconds))),
            Transition::Renew(index, seconds) => {
                if let Some((_, lease)) = subject.attempt(index) {
                    let _clock = subject.runtime.enter();
                    lease.renew(Duration::from_secs(seconds));
                }
            }
            Transition::Release(index) => {
                if let Some((_, lease)) = subject.attempt(index) {
                    let _clock = subject.runtime.enter();
                    lease.release();
                }
            }
            Transition::Settle(index) => {
                if let Some((leased, lease)) = subject.attempt(index)
                    && subject.runtime.block_on(async { lease.check() }).is_err()
                {
                    let id = leased.crawl_request.id;
                    let epoch = model.attempts[index.index(model.attempts.len())].epoch;
                    let state = subject.state().clone();
                    subject
                        .runtime
                        .block_on(state.write(move |connection| {
                            work_items::end(
                                connection,
                                &id,
                                epoch,
                                Unsuccessful::Retried(Failure::new("handler_lost", "no answer")),
                                ended_at(),
                                &mut Changed::default(),
                            )
                        }))
                        .unwrap();
                }
            }
            Transition::Commit(index, count) => {
                if let Some(attempt) = subject.attempt(index) {
                    let counted = commit(&subject, model, attempt, (index, count));
                    assert_eq!(
                        Some(counted),
                        model.last_commit,
                        "the commit counted where the model says otherwise: {model:?}"
                    );
                }
            }
            Transition::Crash(kind) => {
                subject.vfs.crash(kind);
                subject.close();
                let connection = after_crash(&subject.vfs, &subject.path).unwrap();
                let (records, statuses) = stored(&connection);
                assert_eq!(
                    (sorted(records), keyed(&connection)),
                    (sorted(model.committed.clone()), true)
                );
                assert_eq!(statuses.len(), model.items.len(), "{statuses:?}");
                for (stored, item) in statuses.iter().zip(&model.items) {
                    let lost_claim = item.status == Status::Leased && stored == "pending";
                    assert!(
                        stored == item.status.as_str() || lost_claim,
                        "a work item reads {stored} where the model says {}: {statuses:?}",
                        item.status.as_str()
                    );
                }
                subject.finished = true;
            }
        }
        subject
    }

    fn check_invariants(subject: &Self, model: &Model) {
        if subject.finished {
            return;
        }
        let connection = Connection::open_with_flags_and_vfs(
            &subject.path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            subject.vfs.name(),
        )
        .unwrap();
        let (records, statuses) = stored(&connection);
        let expected: Vec<String> = model
            .items
            .iter()
            .map(|item| item.status.as_str().to_owned())
            .collect();
        assert_eq!(
            (sorted(records), statuses, keyed(&connection)),
            (sorted(model.committed.clone()), expected, true)
        );
    }

    fn teardown(mut subject: Self, _: Model) {
        if !subject.finished {
            subject.close();
        }
    }
}

prop_state_machine! {
    #![proptest_config(goodfetch_test_support::proptest_config())]

    /// Covers: story:3-40, story:3-41
    #[test]
    fn a_lease_counts_only_commits_made_while_it_holds_through_timeouts_renewals_and_crashes(
        sequential 1..30 => Subject
    );
}

/// The trace of one run's leases, as the model trace layer writes it: a
/// renewed lease commits, a lease that ran out refuses its late commit and
/// its work item is leased again, a released lease refuses its commit, and
/// the link the first commit added commits. `just tlc-validate run-fencing`
/// validates it against the run fencing model's trace spec.
const ONE_RUN: &str = include_str!("trace/one-run.ndjson");

/// Covers: story:3-40, story:3-41
#[test]
fn the_leases_trace_each_transition_the_run_fencing_model_names() {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let _traced = tracing::subscriber::set_default(subscriber);
    let steps = [
        Transition::Lease,
        Transition::Renew(Pick::At(0), 75),
        Transition::Commit(Pick::At(0), 1),
        Transition::Lease,
        Transition::Advance(71),
        Transition::Commit(Pick::At(1), 1),
        Transition::Settle(Pick::At(1)),
        Transition::Lease,
        Transition::Release(Pick::At(2)),
        Transition::Commit(Pick::At(2), 0),
        Transition::Lease,
        Transition::Commit(Pick::At(3), 2),
    ];
    let mut model = Model {
        now: 0,
        items: vec![
            Item {
                status: Status::Pending,
                epoch: 0,
            };
            2
        ],
        attempts: Vec::new(),
        committed: Vec::new(),
        last_commit: None,
        crashed: false,
    };
    let mut subject = Subject::init_test(&model);

    for step in steps {
        model = Model::apply(model, &step);
        subject = Subject::apply(subject, &model, step);
        Subject::check_invariants(&subject, &model);
    }
    Subject::teardown(subject, model);

    assert_eq!(String::from_utf8(captured.written()).unwrap(), ONE_RUN);
}

const MULTI_HOST_HANDOFF: &str = include_str!("trace/multi-host-handoff.ndjson");
const THREE_HOST_FENCING: &str = include_str!("trace/three-host-fencing.ndjson");

fn run_state_tables() -> Vec<RunStateTables> {
    vec![
        work_items::TABLES,
        crate::labels::TABLES,
        goodfetch_dataset::TABLES,
        goodfetch_frontier::VISITED_TABLES,
        goodfetch_frontier::SCOPE_TABLES,
        goodfetch_frontier::BOUNDS_TABLES,
        goodfetch_frontier::RULES_TABLES,
        goodfetch_frontier::payload::TABLES,
        crate::invariants::fixture::PAGE_DECLARED,
        goodfetch_frontier::sitemap::TABLES,
        goodfetch_frontier::syndication::TABLES,
        goodfetch_frontier::trap_links::TABLES,
    ]
}

struct HostWriter {
    owner: TaskOwner,
    state: RunState,
    leases: Leases,
    staging: Staging,
}

impl HostWriter {
    fn open(
        runtime: &Runtime,
        path: &std::path::Path,
        run_id: &str,
        epoch: u64,
        clock: Clock,
        datasets: &goodfetch_dataset::Datasets,
    ) -> Self {
        tracing::info!(
            target: TARGET,
            transition = "take_epoch",
            run_id,
            run_epoch = epoch,
            "took the Run's writer role"
        );
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let staging = Staging::default();
        let state = runtime
            .block_on(RunState::open(
                path.to_owned(),
                &RunStateOptions {
                    durability: Durability::FULL,
                    ..RunStateOptions::default()
                },
                run_state_tables(),
                epoch,
                &owner,
            ))
            .unwrap();
        let leases = {
            let _clock = runtime.enter();
            Leases::new(clock, run_id, epoch)
                .checking_against(datasets.clone())
                .staging_in(staging.clone())
                .keyed_by(Keys::new(|_| "shop.test".to_owned()))
        };
        Self {
            owner,
            state,
            leases,
            staging,
        }
    }

    fn lease_next(&self, runtime: &Runtime) -> (work_items::Leased, WorkItemLease) {
        let leased = runtime
            .block_on(self.state.write(|connection| {
                let first: Vec<String> = connection
                    .prepare(
                        "SELECT id FROM work_items WHERE status = 'pending' ORDER BY position LIMIT 1",
                    )?
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                work_items::lease(connection, &first)
            }))
            .unwrap();
        let [leased] = <[work_items::Leased; 1]>::try_from(leased).expect("one pending item");
        let _clock = runtime.enter();
        let lease = self.leases.grant(
            crate::lease::request_ref(&leased.crawl_request),
            leased.lease_epoch,
            DEFAULT_LEASE,
        );
        (leased, lease)
    }

    fn commit_item(
        &self,
        runtime: &Runtime,
        leased: &work_items::Leased,
        lease: &WorkItemLease,
        discover_url: Option<&str>,
    ) -> Result<bool, RunStateError> {
        if let Some(url) = discover_url {
            let link = url.to_owned();
            let _ = self.staging.defer(
                &leased.crawl_request.id,
                leased.lease_epoch,
                move |connection, positions| {
                    let invariants =
                        fixture::within(connection, goodfetch_frontier::Scope::default())?;
                    work_items::admit_seeds(
                        connection,
                        positions,
                        &invariants,
                        &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                        &fixture::checked(&invariants, [page_seed(&link)]),
                    )?;
                    Ok(Vec::new())
                },
            );
        }
        let masks = Masks::new();
        let committing = {
            let _clock = runtime.enter();
            lease.committing(&self.state, &masks, ended_at())
        };
        let commit = match committing {
            Ok(commit) => commit,
            Err(CommitError::LeaseLost) => return Ok(false),
            Err(CommitError::RunState(error)) => return Err(error),
        };
        let outcome = Outcome {
            scored: goodfetch_session_pool::Changes::default(),
            chosen: None,
            revisit: None,
            touch_visited: false,
            claim_judgement: None,
            discovered_feeds: None,
            warc_files: Vec::new(),
            ending: Ending::Commit(commit),
        };
        let written = runtime.block_on(
            self.state
                .write(move |conn| outcome.write_with_batch(conn, false)),
        );
        match written {
            Ok(written) => match written.ended {
                Ended::Committed(committed) => {
                    let _clock = runtime.enter();
                    lease.committed(Ok(Some(committed))).unwrap();
                    Ok(true)
                }
                Ended::LeaseLost => {
                    let _clock = runtime.enter();
                    let _ = lease.committed(Ok(None));
                    Ok(false)
                }
                other => panic!("unexpected commit ending: {other:?}"),
            },
            Err(error) => {
                let _clock = runtime.enter();
                let _ = lease.committed(Err(error.clone()));
                Err(error)
            }
        }
    }

    fn close(self, runtime: &Runtime) {
        drop(self.state);
        runtime.block_on(self.owner.stop());
    }
}

fn handoff_run_epoch(path: &std::path::Path, next_epoch: u64) {
    let connection = Connection::open(path).unwrap();
    connection
        .execute(
            "UPDATE run SET epoch = ?1",
            [i64::try_from(next_epoch).unwrap()],
        )
        .unwrap();
    connection
        .execute(
            "UPDATE work_items SET status = 'pending' WHERE status = 'leased'",
            [],
        )
        .unwrap();
}

fn seed_multi_host_run(
    runtime: &Runtime,
    host: &HostWriter,
    datasets: &goodfetch_dataset::Datasets,
    run_id: &str,
) {
    let ds = datasets.clone();
    let run_id = run_id.to_owned();
    runtime
        .block_on(host.state.write(move |connection| {
            connection.execute(
                "INSERT INTO run (run_id, kind, needs, caller, epoch, inputs, lifecycle, started_at)
                 VALUES (?1, 'foxhound', 'foxhound', 'os_user', 1, '{}', 'running', 't')",
                [run_id],
            )?;
            ds.record(connection)?;
            let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
            work_items::admit_seeds(
                connection,
                &mut work_items::Positions::of(connection)?,
                &invariants,
                &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                &fixture::checked(
                    &invariants,
                    [
                        page_seed("https://shop.test/1"),
                        page_seed("https://shop.test/2"),
                    ],
                ),
            )
            .map(drop)
        }))
        .unwrap();
}

/// Two overlapping Daemons hand off a shared run file (`run_epoch` 1 -> 2):
/// Host B takes over while Host A still holds an in-flight lease on work item
/// `"2"`, Host A's stale commit is fenced by `RunStateError::Fenced`
/// (`reason = "run_epoch"`), and Host B commits `"2"` and `"3"`.
/// `just tlc-validate run-fencing` validates `trace/multi-host-handoff.ndjson`.
///
/// Covers: story:3-40, story:3-41
#[test]
fn two_overlapping_daemons_trace_handoff_and_zombie_fencing() {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let _traced = tracing::subscriber::set_default(subscriber);

    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let path = env.folder().join("run.sqlite");
    let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let clock = runtime.block_on(async { Clock::paused(env.start_time()) });

    let host_a = HostWriter::open(&runtime, &path, "multi-host", 1, clock, &datasets);
    seed_multi_host_run(&runtime, &host_a, &datasets, "multi-host");

    // Host A leases, renews, and commits item "1" (discovering item "3"), then leases "2".
    let (item1, lease1) = host_a.lease_next(&runtime);
    {
        let _clock = runtime.enter();
        lease1.renew(Duration::from_secs(75));
    }
    assert_eq!(
        host_a.commit_item(&runtime, &item1, &lease1, Some("https://shop.test/3")),
        Ok(true)
    );
    let (item2_a, lease2_a) = host_a.lease_next(&runtime);

    // Host B takes over run_epoch = 2 while Host A stays live as a zombie.
    handoff_run_epoch(&path, 2);
    let host_b = HostWriter::open(&runtime, &path, "multi-host", 2, clock, &datasets);
    let (item2_b, lease2_b) = host_b.lease_next(&runtime);

    // Zombie Host A tries to commit "2" under stale run_epoch = 1 -> Fenced!
    assert_eq!(
        host_a.commit_item(&runtime, &item2_a, &lease2_a, None),
        Err(RunStateError::Fenced { held: 1, found: 2 })
    );

    // Host B commits "2", then leases and commits discovered item "3".
    assert_eq!(
        host_b.commit_item(&runtime, &item2_b, &lease2_b, None),
        Ok(true)
    );
    let (item3_b, lease3_b) = host_b.lease_next(&runtime);
    assert_eq!(
        host_b.commit_item(&runtime, &item3_b, &lease3_b, None),
        Ok(true)
    );

    host_a.close(&runtime);
    host_b.close(&runtime);

    assert_eq!(
        String::from_utf8(captured.written()).unwrap(),
        MULTI_HOST_HANDOFF
    );
}

/// Three overlapping Daemons chain two handoffs (`run_epoch` 1 -> 2 -> 3) with
/// concurrent zombie fencing at both epoch boundaries plus a lease expiry and
/// recovery on the third Daemon.
/// `just tlc-validate run-fencing` validates `trace/three-host-fencing.ndjson`.
///
/// Covers: story:3-40, story:3-41
#[test]
fn three_overlapping_daemons_trace_chained_fencing_and_lease_expiry() {
    let captured = CapturedLog::default();
    let writer = captured.clone();
    let subscriber =
        tracing_subscriber::registry().with(model_trace(&[TARGET], move || writer.clone()));
    let _traced = tracing::subscriber::set_default(subscriber);

    let env = TestEnv::new();
    let runtime = goodfetch_test_support::runtime();
    let path = env.folder().join("run.sqlite");
    let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let clock = runtime.block_on(async { Clock::paused(env.start_time()) });

    let host_a = HostWriter::open(&runtime, &path, "three-host", 1, clock, &datasets);
    seed_multi_host_run(&runtime, &host_a, &datasets, "three-host");

    // Host A commits "1" (discovering "3"), then leases "2".
    let (item1_a, lease1_a) = host_a.lease_next(&runtime);
    assert_eq!(
        host_a.commit_item(&runtime, &item1_a, &lease1_a, Some("https://shop.test/3")),
        Ok(true)
    );
    let (item2_a, lease2_a) = host_a.lease_next(&runtime);

    // Host B takes over epoch 2, leases & renews "2", leases "3".
    handoff_run_epoch(&path, 2);
    let host_b = HostWriter::open(&runtime, &path, "three-host", 2, clock, &datasets);
    let (item2_b, lease2_b) = host_b.lease_next(&runtime);
    {
        let _clock = runtime.enter();
        lease2_b.renew(Duration::from_secs(75));
    }
    let (item3_b, lease3_b) = host_b.lease_next(&runtime);

    // Zombie Host A fenced on "2"; Host B commits "2".
    assert_eq!(
        host_a.commit_item(&runtime, &item2_a, &lease2_a, None),
        Err(RunStateError::Fenced { held: 1, found: 2 })
    );
    assert_eq!(
        host_b.commit_item(&runtime, &item2_b, &lease2_b, None),
        Ok(true)
    );

    // Host C takes over epoch 3 while Host B still holds "3".
    handoff_run_epoch(&path, 3);
    let host_c = HostWriter::open(&runtime, &path, "three-host", 3, clock, &datasets);

    // Zombie Host B fenced on "3".
    assert_eq!(
        host_b.commit_item(&runtime, &item3_b, &lease3_b, None),
        Err(RunStateError::Fenced { held: 2, found: 3 })
    );

    // Host C leases "3", lets it expire, sees lease_lost refusal, re-leases, and commits.
    let (item3_c1, lease3_c1) = host_c.lease_next(&runtime);
    runtime.block_on(tokio::time::advance(Duration::from_secs(71)));
    assert_eq!(
        host_c.commit_item(&runtime, &item3_c1, &lease3_c1, None),
        Ok(false)
    );
    let id3 = item3_c1.crawl_request.id.clone();
    let ep3 = item3_c1.lease_epoch;
    runtime
        .block_on(host_c.state.write(move |connection| {
            work_items::end(
                connection,
                &id3,
                ep3,
                Unsuccessful::Retried(Failure::new("handler_lost", "no answer")),
                ended_at(),
                &mut Changed::default(),
            )
        }))
        .unwrap();
    let (item3_c2, lease3_c2) = host_c.lease_next(&runtime);
    assert_eq!(
        host_c.commit_item(&runtime, &item3_c2, &lease3_c2, None),
        Ok(true)
    );

    host_a.close(&runtime);
    host_b.close(&runtime);
    host_c.close(&runtime);

    assert_eq!(
        String::from_utf8(captured.written()).unwrap(),
        THREE_HOST_FENCING
    );
}

/// When the model's attempts end: their outcomes are not its subject.
fn ended_at() -> SystemTime {
    point_in_time::from_rfc3339("2026-01-05T09:00:00Z").unwrap()
}

/// A seed of a page at `url`.
fn page_seed(url: &str) -> Seed {
    Seed::Request(RequestSeed {
        url: url.to_owned(),
        label: "page".to_owned(),
        payload: None,
        priority: 0,
        forefront: false,
        method: HttpMethod::get(),
        body: None,
        headers: std::collections::BTreeMap::new(),
        secret_headers: std::collections::BTreeMap::new(),
        key: None,
    })
}

/// Commits `count` Records of the attempt of `leased` under `lease`, the
/// model's attempt at `index`, as an attempt's outcome: what its page
/// taught, the link it left to its outcome and its Records, in one job.
/// Answers whether the commit counted.
fn commit(
    subject: &Subject,
    model: &Model,
    (leased, lease): (work_items::Leased, WorkItemLease),
    (index, count): (Pick, u8),
) -> bool {
    let attempt = &model.attempts[index.index(model.attempts.len())];
    if count > 0 {
        let datasets = goodfetch_dataset::Datasets::declare(&[DatasetDeclaration {
            name: "pages".to_owned(),
            schema: None,
            key: Vec::new(),
        }])
        .unwrap();
        let records: Vec<RecordData> = (0..count)
            .map(|number| RecordData::of(&record(attempt, number)).unwrap())
            .collect();
        let checked = datasets
            .check_pushed(
                "pages",
                records,
                &goodfetch_counted_work::CountedWork::default(),
            )
            .unwrap();
        let _ = subject.staging.push_with_fields(
            &leased.crawl_request.id,
            leased.lease_epoch,
            checked,
            None,
        );
    }
    let link = format!(
        "https://shop.test/link/{}-{}",
        attempt.item + 1,
        attempt.epoch
    );
    // The attempt leaves its link to its outcome, as a
    // code-free attempt does.
    let _ = subject.staging.defer(
        &leased.crawl_request.id,
        leased.lease_epoch,
        move |connection, positions| {
            let invariants = fixture::within(connection, goodfetch_frontier::Scope::default())?;
            work_items::admit_seeds(
                connection,
                positions,
                &invariants,
                &goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap(),
                &fixture::checked(&invariants, [page_seed(&link)]),
            )?;
            Ok(Vec::new())
        },
    );
    let (state, masks) = (subject.state().clone(), Masks::new());
    let committing = {
        let _clock = subject.runtime.enter();
        lease.committing(&state, &masks, ended_at())
    };
    match committing {
        Err(CommitError::LeaseLost) => false,
        Err(error) => panic!("the commit failed: {error:?}"),
        Ok(commit) => {
            let outcome = Outcome {
                scored: goodfetch_session_pool::Changes::default(),
                chosen: None,
                revisit: None,
                touch_visited: false,
                claim_judgement: None,
                discovered_feeds: None,
                warc_files: Vec::new(),
                ending: Ending::Commit(commit),
            };
            let written = subject.runtime.block_on(
                state.write(move |connection| outcome.write_with_batch(connection, false)),
            );
            match written.map(|written| written.ended) {
                Ok(Ended::Committed(committed)) => {
                    let _clock = subject.runtime.enter();
                    lease.committed(Ok(Some(committed))).unwrap();
                    true
                }
                Ok(Ended::LeaseLost) => false,
                Ok(ended) => {
                    panic!("the commit ended otherwise: {ended:?}")
                }
                Err(error) => panic!("the run file failed: {error}"),
            }
        }
    }
}
