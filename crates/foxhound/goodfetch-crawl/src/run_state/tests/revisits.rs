//! Admission of due sources and pages after reopening a Continuous crawl.

use goodfetch_counted_work::Row;
use goodfetch_engine::admission::{Gate as _, Placement, Waiting};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::revisit::{self, RevisitRow};
use goodfetch_frontier::{DomainKeys, DomainQueues, LANE_FIRST_VISIT};
use goodfetch_protocol::foxhound::continuous::{RevisitDomainShare, RevisitOrder};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::{Connection, params};

use super::{EngineRunState, KEY, NOW, RunState, TierChoices, stored_run};
use crate::work_items;

fn schedule(connection: &Connection) -> rusqlite::Result<()> {
    let mut add = connection.prepare_cached(
        "INSERT INTO work_items
         (id, position, url, method, label, depth, status, attempts, retried_from,
          lease_epoch, domain_key, priority, forefront)
         VALUES (?1, ?2, ?3, 'GET', ?4, 0, 'succeeded', 1, 0, 1, ?5, ?6, ?7)",
    )?;
    for (id, label, position, priority, forefront) in [
        ("feed", "", 1, 0, None),
        ("sitemap", "", 2, 1, None),
        ("z", "page", 3, 0, None),
        ("a", "", 4, 0, None),
        ("priority", "page", 5, 10, None),
        ("front", "page", 6, 0, Some(6)),
        ("latest", "page", 7, 0, Some(7)),
    ] {
        let identity = format!("https://{KEY}/{id}");
        add.execute(params![
            id, position, identity, label, KEY, priority, forefront
        ])?;
        revisit::upsert(
            connection,
            &RevisitRow {
                work_item: id.to_owned(),
                identity,
                domain_key: KEY.to_owned(),
                next_visit_at: Some(NOW),
                visits: 1,
                last_tier: Some(
                    if matches!(id, "feed" | "sitemap") {
                        "source"
                    } else {
                        "http"
                    }
                    .to_owned(),
                ),
                ..RevisitRow::default()
            },
        )?;
    }
    connection.execute_batch(
        "INSERT INTO sitemaps (work_item, url, seed, rules, read, nesting)
             SELECT id, url, url, '[]', 1, 0 FROM work_items WHERE id = 'sitemap';
         INSERT INTO syndication_sources (work_item, url, rules, reads, failures)
             SELECT id, url, '[]', 1, 0 FROM work_items WHERE id = 'feed';",
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "open the Run with the test's deterministic Entropy (ADR 0059)"
)]
async fn reopened(
    env: &TestEnv,
    owner: &TaskOwner,
    budget: u64,
    metrics: &Metrics,
) -> (RunState, EngineRunState) {
    let options = RunStateOptions {
        memory_budget: budget,
        work: metrics.counted_work().clone(),
        ..RunStateOptions::default()
    };
    let (writer, stored) = stored_run(env, owner, &options, metrics).await;
    writer.write(schedule).await.unwrap();
    writer.seal().await.unwrap();
    let (pool, opening) = stored
        .open(Entropy::seeded(env.seed()), true)
        .await
        .unwrap();
    let state = RunState::owned(
        pool,
        TierChoices::default(),
        opening,
        stored,
        owner.state_owner(),
    );
    (state, writer)
}

#[expect(
    clippy::disallowed_methods,
    reason = "admit all requests at the same paused instant with seeded Entropy (ADR 0059)"
)]
fn admitted(env: &TestEnv, due: Vec<Waiting>) -> Vec<String> {
    let now = Clock::paused(env.start_time()).now();
    let mut gate = DomainQueues::new(DomainKeys::default(), 64, Entropy::seeded(env.seed()))
        .with_revisit_turn(RevisitOrder::DEFAULT, RevisitDomainShare::DEFAULT.get());
    let first = gate.enqueue(Waiting {
        id: "first".to_owned(),
        key: KEY.to_owned(),
        priority: 20,
        order: 8,
        forefront: false,
        lane: LANE_FIRST_VISIT,
    });
    assert_eq!(first, Placement::Queued);
    for waiting in due {
        assert_eq!(gate.enqueue(waiting), Placement::Queued);
    }
    std::iter::from_fn(|| gate.admit(now).map(|admitted| admitted.id)).collect()
}

/// Covers: `setting:crawl.revisit.order`, `setting:crawl.revisit.domain_share`
#[rstest]
#[case::resident(1_000_000, None, 0)]
#[case::spilled(0, None, 1)]
#[case::over_budget(512, None, 1)]
#[case::one_domain(0, Some(KEY), 1)]
fn resumed_turn_preserves_source_priority_forefront_and_position(
    #[case] budget: u64,
    #[case] domain: Option<&str>,
    #[case] window_reads: u64,
) {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let order = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, budget, &metrics).await;

        let due = state
            .due_revisits(domain, NOW, revisit::DUE_WINDOW_LIMIT)
            .await
            .unwrap();

        drop(state);
        drop(writer);
        owner.wait().await;
        admitted(&env, due)
    });
    assert_eq!(
        order,
        [
            "sitemap", "feed", "first", "latest", "front", "priority", "z", "a"
        ]
    );
    assert_eq!(
        metrics.counted_work().read(Row::RevisitsDueWindowReads),
        window_reads
    );
}

/// Covers: `setting:crawl.revisit.order`
#[test]
fn an_unwritten_revisit_keeps_its_place_after_a_spill() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let due = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, 1_000_000, &metrics).await;
        let work = metrics.counted_work().clone();
        let lease = writer
            .read(move |connection| {
                work_items::leasable_revisits(connection, &["front".to_owned()], &work)
            })
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut row = lease.revisit_row.clone().unwrap();
        row.next_visit_at = Some(NOW - 1);
        state.record_revisit(
            lease,
            row,
            (OutcomeKind::Succeeded, "page".to_owned()),
            state.stored.commits(),
        );
        state.revisits.spill();

        let due = state.due_revisits(None, NOW - 1, 1).await.unwrap();

        drop(state);
        drop(writer);
        owner.wait().await;
        due
    });
    assert_eq!(
        due,
        [Waiting {
            id: "front".to_owned(),
            key: KEY.to_owned(),
            priority: 0,
            order: 6,
            forefront: true,
            lane: goodfetch_frontier::LANE_REVISIT,
        }]
    );
}

/// Covers: `setting:crawl.revisit.order`
#[test]
fn an_earlier_source_read_keeps_its_priority_before_the_writer_commits() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let due = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, 0, &metrics).await;
        let mut source = writer
            .read(|connection| revisit::get(connection, "sitemap"))
            .await
            .unwrap()
            .unwrap();
        source.row.next_visit_at = Some(NOW - 1);
        state.bring_revisit_forward(source, state.stored.commits());

        let due = state.due_revisits(None, NOW - 1, 1).await.unwrap();

        drop(state);
        drop(writer);
        owner.wait().await;
        due
    });
    assert_eq!(
        due,
        [Waiting {
            id: "sitemap".to_owned(),
            key: KEY.to_owned(),
            priority: 1,
            order: 2,
            forefront: false,
            lane: goodfetch_frontier::LANE_SOURCE,
        }]
    );
}
