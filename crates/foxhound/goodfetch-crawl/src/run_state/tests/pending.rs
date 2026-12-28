//! Pending sources and first visits must both reach a Continuous domain turn.

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::admission::Waiting;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{Durability, RunStateOptions};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::queue_position::PendingBound;
use goodfetch_frontier::{LANE_FIRST_VISIT, LANE_SOURCE, payload};
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::{EngineRunState, KEY, RunState, TierChoices, stored_run, test_admission};
use crate::work_items;

pub(super) const FEEDS: &str = "feeds.test";
const BOUND: usize = 64;

/// The 65th item at the first site is its only sitemap. At the second
/// site it is the only page among feeds. Both sites allow an empty Label.
pub(super) fn seed(db: &Connection) -> rusqlite::Result<()> {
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
    setup: impl FnOnce(&Connection) -> rusqlite::Result<()> + Send + 'static,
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
        writer.write(setup).await.unwrap();
        let (pool, opening) = stored
            .open(Entropy::seeded(env.seed()), continuous)
            .await
            .unwrap();
        let admission = test_admission(&env, &writer, BOUND, continuous).await;
        let mut state = RunState::owned(
            admission,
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

pub(super) fn page(db: &Connection, path: &str) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO work_items
         (id, position, url, method, label, depth, status, attempts, retried_from,
          lease_epoch, domain_key, priority)
         VALUES ('first', 8, ?1, 'GET', 'page', 0, 'pending', 0, 0, 0, ?2, 20)",
    )?
    .execute(params![format!("https://{KEY}/{path}"), KEY])?;
    Ok(())
}

fn positions(waiting: &[Waiting]) -> Vec<i64> {
    waiting.iter().map(|item| item.order).collect()
}

#[test]
fn opening_a_continuous_crawl_keeps_both_kinds_in_domain_turn_order() {
    with_pending(true, 0, seed, async |state, _, _| {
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
    with_pending(true, 0, seed, async |state, writer, _| {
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
        let waiting = state.waiting(Some(KEY), 2).await.unwrap();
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
    with_pending(continuous, budget, seed, async |state, _, metrics| {
        let waiting = state.waiting(None, BOUND).await.unwrap();
        assert_eq!(positions(&waiting), (1..=last).collect::<Vec<_>>());
        assert_eq!(metrics.counted_work().read(Row::LeaseReads), reads);
    });
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::short_request("page", json!({}), json!({}), None, 0)]
#[case::parsed_url(&"x".repeat(20_000), json!({}), json!({}), None, 1)]
#[case::ordinary_value("page", json!({"x-note": "a".repeat(33_000)}), json!({}), None, 1)]
#[case::placeholder_prefix("page", json!({}), json!({"x-auth": {
    "form": "value", "prefix": "a".repeat(33_000), "placeholder": "token"
}}), None, 1)]
#[case::basic_username("page", json!({}), json!({"x-auth": {
    "form": "basic", "username": "u".repeat(33_000), "placeholder": "password"
}}), None, 1)]
#[case::nested_maps("page", json!({}), json!({}), Some(json!(vec![json!({"a": 0}); 128])), 1)]
fn a_reopened_request_spills_when_its_lease_exceeds_the_budget(
    #[case] path: &str,
    #[case] headers: Value,
    #[case] secret_headers: Value,
    #[case] payload: Option<Value>,
    #[case] reads: u64,
) {
    let path = path.to_owned();
    with_pending(
        false,
        32 * 1024,
        move |db| {
            page(db, &path)?;
            db.prepare_cached("UPDATE work_items SET headers=?1, secret_headers=?2")?
                .execute([headers.to_string(), secret_headers.to_string()])?;
            let payload = payload.map(|value| payload::Payload::of(value, &CountedWork::default()));
            payload::store(db, "first", payload.as_ref())
        },
        async |state, _, metrics| {
            let leases = state
                .leasable(vec![("first".to_owned(), KEY.to_owned())])
                .await
                .unwrap();
            assert_eq!(leases[0].waiting.id, "first");
            assert_eq!(metrics.counted_work().read(Row::LeaseReads), reads);
        },
    );
}

/// Covers: `setting:run_state.memory.budget`
#[test]
fn opening_stops_reading_pending_bodies_as_soon_as_they_spill() {
    with_pending(
        false,
        256 * 1024,
        |db| {
            seed(db)?;
            db.execute_batch("UPDATE work_items SET method='POST', body=zeroblob(8192)")
        },
        async |state, _, metrics| {
            // The bodies alone exhaust the budget in 32 of the 132 rows.
            let parsed = metrics.counted_work().read(Row::PageUrlParses);
            assert!((1..=32).contains(&parsed), "parsed {parsed} pending URLs");
            let leases = state
                .leasable(vec![
                    ("131".to_owned(), KEY.to_owned()),
                    ("1".to_owned(), KEY.to_owned()),
                ])
                .await
                .unwrap();
            assert_eq!(leases[0].waiting.order, 131);
            assert_eq!(leases[1].waiting.order, 1);
            assert_eq!(
                leases[0].crawl_request.body.as_ref().unwrap().bytes().len(),
                8192
            );
            assert_eq!(metrics.counted_work().read(Row::LeaseReads), 1);
        },
    );
}

#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_refill_merges_claims_and_new_arrivals_before_limiting_each_kind(#[case] budget: u64) {
    with_pending(true, budget, seed, async |state, writer, metrics| {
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

        let pages = state.waiting(Some(KEY), BOUND).await.unwrap();
        let feeds = state.waiting(Some(FEEDS), BOUND).await.unwrap();
        let expected = std::iter::once(133)
            .chain((3..=129).step_by(2))
            .collect::<Vec<_>>();
        assert_eq!(positions(&pages), expected);
        assert_eq!(positions(&feeds), (4..=132).step_by(2).collect::<Vec<_>>());
        assert_eq!(state.commits(), committed);
    });
}
