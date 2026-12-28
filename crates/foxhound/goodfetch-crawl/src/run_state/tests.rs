//! What the crawl's Run state keeps for the run file of the tier choices it
//! counts in memory (ADR 0142), on a real run file's table.

mod model;
mod pending;
mod queued_revisits;
mod revisits;

use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::admission::{Admission, Keys, Waiting};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{
    BatchRows, BatchWriter, RunState as EngineRunState, RunStateOptions,
};
use goodfetch_engine::settings::{Layers, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_fetch_tier::{HttpFrom, TierChoice};
use goodfetch_frontier::{DomainKeys, DomainQueues};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::continuous::{RevisitDomainShare, RevisitOrder};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;

use super::stored::{Stored, Within};
use super::{Learned, RunState, in_queue_order};
use crate::intake::Intake;
use crate::invariants::fixture;
use crate::staging::Staging;
use crate::tier_choice::{self, AttemptPlan, Sampling, TierChoices, Weighed};
use crate::work_items;

const KEY: &str = "tiers.test";

/// The moment every test is at, in milliseconds since the Unix epoch.
const NOW: u64 = 1_790_000_000_000;

/// A choice is sampled again once it served two requests.
const SAMPLING: Sampling = Sampling {
    count: 3,
    requests: 2,
    after_ms: 60_000,
};

/// The plan of the request of the Label `static` at `/products/{page}`.
fn plan(learned: &mut Learned, page: u32) -> AttemptPlan {
    let url = format!("http://tiers.test/products/{page}");
    learned.serve("static", KEY, &url, (HttpFrom::Browser, NOW))
}

/// The tier that plan is on, `None` for a sample.
fn tier(learned: &mut Learned, page: u32) -> Option<FetchTier> {
    match plan(learned, page) {
        AttemptPlan::On(TierChoice { tier, forced: None }) => Some(tier),
        AttemptPlan::Sample(_) => None,
        other => panic!("{other:?}"),
    }
}

/// Classifies as matched the sample the request at `/products/{page}` is.
fn sample(learned: &mut Learned, page: u32) {
    let AttemptPlan::Sample(sampled) = plan(learned, page) else {
        panic!("page {page} is no sample");
    };
    learned.classify(&sampled, Weighed::Matched, false, NOW);
}

/// What a crawl whose Label `static` matched its three samples learned.
fn learned() -> Learned {
    let mut learned = Learned::from(TierChoices::default().sampled_as(SAMPLING));
    for page in 1..=3 {
        sample(&mut learned, page);
    }
    learned
}

/// A run file with the tier choices' table.
fn run_file() -> Connection {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open_in_memory().unwrap();
    for statement in tier_choice::TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    connection
}

/// A request a learned choice served is counted in memory and kept as a
/// row for the run file once: a crawl resumed from the rows goes on
/// counting toward the choice's refresh from where the draw left it.
///
/// Covers: story:5-114, story:3-25
#[test]
fn the_count_a_draw_moved_is_a_row_a_resumed_crawl_goes_on_counting_from() {
    let file = run_file();
    let mut learned = learned();
    let before = tier(&mut learned, 4);

    learned.counted().write(&BatchWriter::over(&file)).unwrap();
    let again = learned.counted().is_empty();
    let mut resumed = Learned::from(tier_choice::read(&file).unwrap().sampled_as(SAMPLING));
    let after = [tier(&mut resumed, 5), tier(&mut resumed, 6)];

    assert_eq!(
        (before, again, after),
        (Some(FetchTier::Http), true, [Some(FetchTier::Http), None])
    );
}

/// A sample classified after its Label's choice counted requests takes
/// those counts out of what is kept for the run file: its attempt's
/// outcome writes what the Label now learned, which an older count written
/// after it would undo.
#[test]
fn a_sample_classified_after_a_count_drops_the_count_kept_for_the_run_file() {
    let mut learned = learned();
    let served = [tier(&mut learned, 4), tier(&mut learned, 5)];

    sample(&mut learned, 6);

    assert_eq!(
        (served, learned.counted().is_empty()),
        ([Some(FetchTier::Http), Some(FetchTier::Http)], true)
    );
}

/// A work item of `key` at `order`, with `priority`, to the forefront or
/// not.
fn waiting(key: &str, order: i64, priority: i64, forefront: bool) -> Waiting {
    Waiting {
        id: format!("{key}{order}"),
        key: key.to_owned(),
        priority,
        order,
        forefront,
        lane: 0,
    }
}

/// The work items the crawl knows pending, merged with those the run file
/// holds, are bounded per key in the order the run file's read takes them
/// (ADR 0004): the latest forefront one first, then the highest priority,
/// then the earliest; read for every key, they come in order.
#[test]
fn the_items_known_pending_merge_in_the_order_the_run_file_reads() {
    let merged = || {
        vec![
            waiting("b", 8, 0, false),
            waiting("a", 1, 0, false),
            waiting("a", 4, 0, true),
            waiting("b", 6, 0, false),
            waiting("a", 2, 5, false),
            waiting("b", 5, 0, false),
            waiting("a", 3, 0, true),
            waiting("b", 7, 0, false),
        ]
    };
    let ids = |waiting: Vec<Waiting>| {
        waiting
            .into_iter()
            .map(|waiting| waiting.id)
            .collect::<Vec<String>>()
    };

    let bound = super::PendingBound::PerDomain(3);
    assert_eq!(
        (
            ids(in_queue_order(merged(), bound, false)),
            ids(in_queue_order(merged(), bound, true)),
        ),
        (
            ["a4", "a3", "a2", "b5", "b6", "b7"]
                .map(String::from)
                .to_vec(),
            ["a2", "a3", "a4", "b5", "b6", "b7"]
                .map(String::from)
                .to_vec(),
        )
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "tests construct DomainQueues with seeded Entropy (ADR 0059)"
)]
pub(super) fn test_admission(
    env: &TestEnv,
    owner: &TaskOwner,
    bound: usize,
    continuous: bool,
) -> Admission {
    let mut gate = DomainQueues::new(DomainKeys::default(), bound, Entropy::seeded(env.seed()));
    if continuous {
        gate = gate.with_revisit_turn(RevisitOrder::DEFAULT, RevisitDomainShare::DEFAULT.get());
    }
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    Admission::owned(Box::new(gate), &resolved, owner.state_owner())
}

#[expect(
    clippy::disallowed_methods,
    reason = "tests use the deterministic Clock and Entropy (ADR 0059)"
)]
async fn stored_run(
    env: &TestEnv,
    owner: &TaskOwner,
    options: &RunStateOptions,
    metrics: &Metrics,
) -> (EngineRunState, Stored) {
    let writer = EngineRunState::open(
        env.folder().join("run.sqlite"),
        options,
        vec![
            work_items::TABLES,
            crate::labels::TABLES,
            goodfetch_session_pool::TABLES,
            tier_choice::TABLES,
            goodfetch_frontier::VISITED_TABLES,
            goodfetch_frontier::SCOPE_TABLES,
            goodfetch_frontier::BOUNDS_TABLES,
            goodfetch_frontier::payload::TABLES,
            fixture::PAGE_DECLARED,
            goodfetch_frontier::sitemap::TABLES,
            goodfetch_frontier::syndication::TABLES,
            goodfetch_frontier::trap_links::TABLES,
            goodfetch_frontier::RULES_TABLES,
            goodfetch_frontier::revisit::TABLES,
        ],
        1,
        owner,
    )
    .await
    .unwrap();
    let invariants = writer
        .write(|connection| fixture::within(connection, goodfetch_frontier::Scope::default()))
        .await
        .unwrap();
    let egress = Arc::new(goodfetch_engine::egress::Policy::new(&["*"], &[] as &[&str]).unwrap());
    let intake = Intake::default();
    let stored = Stored::new(
        writer.clone(),
        Within {
            egress,
            invariants,
            staging: Staging::default(),
            intake,
            recorder: None,
        },
        (
            Keys::new(|_| KEY.to_owned()),
            Clock::paused(env.start_time()),
            Entropy::seeded(env.seed()),
        ),
        metrics,
    );
    (writer, stored)
}

/// Learned tier choices stay in memory across `RunState::spill()`: spilling
/// drops only the pending work items from memory, while subsequent requests
/// still serve the learned tier from memory without reading `tier_choices`
/// from the run file (issue 2384; ADR 0142).
///
/// Covers: story:5-114
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "tests use the deterministic Clock and Entropy (ADR 0059)"
)]
fn learned_tier_choices_stay_in_memory_across_spill() {
    let env = TestEnv::new();
    let work = CountedWork::default();
    let (was_whole, is_whole_after_spill, served_after_spill, writer_reads_delta) =
        goodfetch_test_support::runtime().block_on(async {
            let owner = TaskOwner::root(BlockingPolicy::Inline);
            let (writer, stored) = stored_run(
                &env,
                &owner,
                &RunStateOptions {
                    work: work.clone(),
                    ..RunStateOptions::default()
                },
                &Metrics::none(),
            )
            .await;
            let (pool, opening) = stored
                .open(Entropy::seeded(env.seed()), false)
                .await
                .unwrap();

            // Learn `FetchTier::Http` in memory only (the run file's
            // `tier_choices` table is empty).
            let mut choices = TierChoices::default().sampled_as(SAMPLING);
            for page in 1..=3 {
                let url = format!("http://tiers.test/products/{page}");
                let (AttemptPlan::Sample(sampled), _) =
                    choices.serve_attempt("static", KEY, &url, HttpFrom::Browser, NOW)
                else {
                    panic!("expected sample for page {page}");
                };
                choices.classify(&sampled, Weighed::Matched, false, NOW);
            }

            let admission = test_admission(&env, &owner, 64, false);
            let mut state = RunState::owned(
                admission,
                pool,
                choices,
                opening,
                stored,
                owner.state_owner(),
            );
            let was_whole = state.kept.whole().is_some();

            state.spill();
            let is_whole_after_spill = state.kept.whole().is_some();

            let reads_before = work.read(Row::WriterReads);
            let served_after_spill = tier(&mut state.learned, 4);
            let writer_reads_delta = work.read(Row::WriterReads) - reads_before;

            drop(state);
            drop(writer);
            owner.wait().await;
            (
                was_whole,
                is_whole_after_spill,
                served_after_spill,
                writer_reads_delta,
            )
        });

    assert_eq!(
        (
            was_whole,
            is_whole_after_spill,
            served_after_spill,
            writer_reads_delta
        ),
        (true, false, Some(FetchTier::Http), 0)
    );
}
