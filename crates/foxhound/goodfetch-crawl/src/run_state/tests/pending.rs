//! Pending sources and first visits must both reach a Continuous domain turn.

use goodfetch_counted_work::Row;
use goodfetch_engine::admission::Waiting;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{Durability, RunStateOptions};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::queue_position::PendingBound;
use goodfetch_frontier::{LANE_FIRST_VISIT, LANE_SOURCE};
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::Connection;

use super::{EngineRunState, KEY, RunState, TierChoices, stored_run};
use crate::work_items;

const FEEDS: &str = "feeds.test";
const BOUND: usize = 64;

/// The 65th item at the first site is its only sitemap. At the second
/// site it is the only page among feeds. Both sites allow an empty Label.
fn seed(db: &Connection) -> rusqlite::Result<()> {
    db.prepare_cached(
        "WITH RECURSIVE items(position) AS (
             VALUES(1) UNION ALL SELECT position + 1 FROM items WHERE position < 132
         ), sites AS (
             SELECT position, CASE position % 2 WHEN 1 THEN ?1 ELSE ?2 END AS site FROM items
         )
         INSERT INTO work_items
         (id, position, url, method, label, depth, status, attempts, retried_from,
          lease_epoch, domain_key, priority)
         SELECT CAST(position AS TEXT), position, 'https://' || site || '/' || position,
                'GET', '', 0, 'pending', 0, 0, 0, site, 0 FROM sites",
    )?
    .execute([KEY, FEEDS])?;
    db.execute_batch(
        "INSERT INTO sitemaps (work_item, url, seed, rules, read, nesting)
             SELECT id, url, url, '[]', 0, 0 FROM work_items WHERE position = 129;
         INSERT INTO syndication_sources (work_item, url, rules, reads, failures)
             SELECT id, url, '[]', 0, 0 FROM work_items WHERE position % 2 = 0 AND position <> 130;",
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "open with the test's deterministic Entropy (ADR 0059)"
)]
fn with_pending(
    continuous: bool,
    budget: u64,
    test: impl AsyncFnOnce(&mut RunState, &EngineRunState, &Metrics),
) {
    goodfetch_test_support::runtime().block_on(async {
        let env = TestEnv::new();
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let metrics = Metrics::none();
        let options = RunStateOptions {
            memory_budget: budget,
            durability: Durability {
                interval: BatchThreshold::Never,
                ..Durability::BATCH
            },
            work: metrics.counted_work().clone(),
            ..RunStateOptions::default()
        };
        let (writer, stored) = stored_run(&env, &owner, &options, &metrics).await;
        writer.write(seed).await.unwrap();
        let (pool, opening) = stored
            .open(Entropy::seeded(env.seed()), continuous)
            .await
            .unwrap();
        let mut state = RunState::owned(
            pool,
            TierChoices::default(),
            opening,
            stored,
            owner.state_owner(),
        );
        test(&mut state, &writer, &metrics).await;
        drop(state);
        drop(writer);
        owner.wait().await;
    });
}

fn positions(waiting: &[Waiting]) -> Vec<i64> {
    waiting.iter().map(|item| item.order).collect()
}

#[test]
fn opening_a_continuous_crawl_keeps_both_kinds_in_domain_turn_order() {
    with_pending(true, 0, async |state, _, _| {
        let opening = state
            .stored
            .waiting(None, PendingBound::PerLane(BOUND), false)
            .await
            .unwrap();
        assert_eq!(positions(&opening), (1..=130).collect::<Vec<_>>());
        assert_eq!(opening[128].lane, LANE_SOURCE);
        assert_eq!(opening[129].lane, LANE_FIRST_VISIT);
    });
}

#[test]
fn a_mixed_prefix_fills_both_lanes_in_priority_order_without_repeating_the_forefront() {
    with_pending(true, 0, async |state, writer, _| {
        writer
            .write(|db| {
                db.execute_batch(
                    "INSERT INTO syndication_sources (work_item, url, rules, reads, failures)
                     SELECT id, url, '[]', 0, 0 FROM work_items WHERE position IN (3, 131);
                 UPDATE work_items SET forefront = position WHERE position IN (127, 129);
                 UPDATE work_items SET priority = 5 WHERE position IN (125, 131);",
                )
            })
            .await
            .unwrap();
        let waiting = state.waiting(Some(KEY.to_owned()), 2).await.unwrap();
        assert_eq!(positions(&waiting), [129, 127, 125, 131]);
    });
}

#[rstest]
#[case::continuous_in_memory(true, 1_000_000, 130, 0)]
#[case::continuous_spilled(true, 0, 130, 1)]
#[case::batch_in_memory(false, 1_000_000, 128, 0)]
#[case::batch_spilled(false, 0, 128, 1)]
fn the_pending_bound_applies_to_each_competing_kind(
    #[case] continuous: bool,
    #[case] budget: u64,
    #[case] last: i64,
    #[case] reads: u64,
) {
    with_pending(continuous, budget, async |state, _, metrics| {
        let waiting = state.waiting(None, BOUND).await.unwrap();
        assert_eq!(positions(&waiting), (1..=last).collect::<Vec<_>>());
        assert_eq!(metrics.counted_work().read(Row::LeaseReads), reads);
    });
}

#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_refill_merges_claims_and_new_arrivals_before_limiting_each_kind(#[case] budget: u64) {
    with_pending(true, budget, async |state, writer, metrics| {
        let committed = state.commits();
        let work = metrics.counted_work().clone();
        let added = writer
            .write_deferred(move |db| {
                db.prepare_cached(
                    "INSERT INTO work_items
                     (id, position, url, method, label, depth, status, attempts, retried_from,
                      lease_epoch, domain_key, priority, forefront)
                     VALUES ('133', 133, ?1, 'GET', '', 0, 'pending', 0, 0, 0, ?2, -1, 133)",
                )?
                .execute([format!("https://{KEY}/133"), KEY.to_owned()])?;
                work_items::leasable(db, &["133".to_owned()], &work)
            })
            .await
            .unwrap();
        state.kept.claimed("1".to_owned());
        state.kept.claimed("2".to_owned());
        state.added(added, committed);

        let pages = state.waiting(Some(KEY.to_owned()), BOUND).await.unwrap();
        let feeds = state.waiting(Some(FEEDS.to_owned()), BOUND).await.unwrap();
        let expected = std::iter::once(133)
            .chain((3..=129).step_by(2))
            .collect::<Vec<_>>();
        assert_eq!(positions(&pages), expected);
        assert_eq!(positions(&feeds), (4..=132).step_by(2).collect::<Vec<_>>());
        assert_eq!(state.commits(), committed);
    });
}
