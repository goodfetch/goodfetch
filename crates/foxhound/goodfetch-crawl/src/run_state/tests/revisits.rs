//! Admission of due sources and pages after reopening a Continuous crawl.

use goodfetch_counted_work::Row;
use goodfetch_engine::admission::{Ended, Gate as _, Held, Placement, Waiting};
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
    seed: fn(&Connection) -> rusqlite::Result<()>,
) -> (RunState, EngineRunState) {
    let options = RunStateOptions {
        memory_budget: budget,
        work: metrics.counted_work().clone(),
        ..RunStateOptions::default()
    };
    let (writer, stored) = stored_run(env, owner, &options, metrics).await;
    writer.write(seed).await.unwrap();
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

fn first_visit() -> Waiting {
    Waiting {
        id: "first".to_owned(),
        key: KEY.to_owned(),
        priority: 20,
        order: 8,
        forefront: false,
        lane: LANE_FIRST_VISIT,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "admit all requests at the same paused instant with seeded Entropy (ADR 0059)"
)]
fn admitted(env: &TestEnv, due: Vec<Waiting>) -> Vec<String> {
    let now = Clock::paused(env.start_time()).now();
    let mut gate = DomainQueues::new(DomainKeys::default(), 64, Entropy::seeded(env.seed()))
        .with_revisit_turn(RevisitOrder::DEFAULT, RevisitDomainShare::DEFAULT.get());
    let first = gate.enqueue(first_visit());
    assert_eq!(first, Placement::Queued);
    for waiting in due {
        assert_eq!(gate.enqueue(waiting), Placement::Queued);
    }
    std::iter::from_fn(|| gate.admit(now).map(|admitted| admitted.id)).collect()
}

/// Covers: `setting:crawl.revisit.order`, `setting:crawl.revisit.domain_share`
#[rstest]
#[case::resident(1_000_000, false, 0)]
#[case::spilled(0, false, 1)]
#[case::over_budget(512, false, 1)]
#[case::pressure_spill(1_000_000, true, 1)]
fn resumed_turn_preserves_source_priority_forefront_and_position(
    #[case] budget: u64,
    #[case] spill_on_pressure: bool,
    #[case] window_reads: u64,
) {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let order = goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, budget, &metrics, schedule).await;

        if spill_on_pressure {
            state.revisits.spill();
        }
        let mut due = Vec::new();
        state
            .enqueue_due_revisits(NOW, |item| {
                due.push(item);
                Placement::Queued
            })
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
        let (mut state, writer) = reopened(&env, &owner, 1_000_000, &metrics, schedule).await;
        let work = metrics.counted_work().clone();
        let lease = writer
            .read(move |connection| {
                work_items::leasable_revisits(connection, std::iter::once("front"), &work)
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

        let mut due = Vec::new();
        state
            .enqueue_due_revisits(NOW - 1, |item| {
                due.push(item);
                Placement::Queued
            })
            .await
            .unwrap();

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
        let (mut state, writer) = reopened(&env, &owner, 0, &metrics, schedule).await;
        let mut source = writer
            .read(|connection| revisit::get(connection, "sitemap"))
            .await
            .unwrap()
            .unwrap();
        source.row.next_visit_at = Some(NOW - 1);
        state.bring_revisit_forward(source, state.stored.commits());

        let mut due = Vec::new();
        state
            .enqueue_due_revisits(NOW - 1, |item| {
                due.push(item);
                Placement::Queued
            })
            .await
            .unwrap();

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

fn burst(connection: &Connection) -> rusqlite::Result<()> {
    schedule(connection)?;
    scheduled_pages(
        connection,
        (10..=144)
            .map(|n| (n, KEY, NOW - 1))
            .chain([(145, "small.test", NOW), (146, "later.test", NOW + 100)]),
    )
}

fn scheduled_pages<'a>(
    connection: &Connection,
    pages: impl Iterator<Item = (i64, &'a str, u64)>,
) -> rusqlite::Result<()> {
    let mut add = connection.prepare_cached(
        "INSERT INTO work_items
         (id, position, url, method, label, depth, status, attempts, retried_from,
          lease_epoch, domain_key, priority)
         VALUES (?1, ?2, ?3, 'GET', 'page', 0, 'succeeded', 1, 0, 1, ?4, 0)",
    )?;
    for (position, key, due) in pages {
        let work_item = format!("page-{position}");
        let identity = format!("https://{key}/{work_item}");
        add.execute(params![work_item, position, identity, key])?;
        revisit::upsert(
            connection,
            &RevisitRow {
                work_item,
                identity,
                domain_key: key.to_owned(),
                next_visit_at: Some(due),
                visits: 1,
                ..RevisitRow::default()
            },
        )?;
    }
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "use the test's paused clock and seeded Entropy (ADR 0059)"
)]
fn with_gate(
    budget: u64,
    seed: fn(&Connection) -> rusqlite::Result<()>,
    test: impl AsyncFnOnce(&mut RunState, &EngineRunState, &mut DomainQueues, &Clock),
) -> u64 {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, budget, &metrics, seed).await;
        let mut gate = DomainQueues::new(DomainKeys::default(), 64, Entropy::seeded(env.seed()))
            .with_revisit_turn(RevisitOrder::DEFAULT, RevisitDomainShare::DEFAULT.get());
        test(
            &mut state,
            &writer,
            &mut gate,
            &Clock::paused(env.start_time()),
        )
        .await;
        drop(state);
        drop(writer);
        owner.wait().await;
    });
    metrics.counted_work().read(Row::RevisitsDueWindowReads)
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::room_for_all_domains(128 * 1024, 0)]
#[case::one_queue_per_domain(48 * 1024, 1)]
fn each_reopened_revisit_domain_needs_room_for_its_queue(#[case] budget: u64, #[case] reads: u64) {
    let fills = with_gate(
        budget,
        |db| {
            let sites: Vec<_> = (1..=64).map(|id| format!("site-{id}.test")).collect();
            scheduled_pages(
                db,
                (1..).zip(&sites).map(|(id, key)| (id, key.as_str(), NOW)),
            )
        },
        async |state, _, gate, clock| {
            state
                .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
                .await
                .unwrap();
            assert_eq!(std::iter::from_fn(|| gate.admit(clock.now())).count(), 64);
        },
    );
    assert_eq!(fills, reads);
}

/// Covers: `setting:run_state.memory.budget`
#[test]
fn reopening_a_schedule_spills_when_a_validator_exceeds_the_budget() {
    let reads = with_gate(
        8192,
        |db| {
            schedule(db)?;
            db.prepare_cached("UPDATE revisits SET etag=?1 WHERE work_item='sitemap'")?
                .execute(["v".repeat(9000)])?;
            Ok(())
        },
        async |state, _, gate, clock| {
            state
                .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
                .await
                .unwrap();
            assert_eq!(gate.admit(clock.now()).unwrap().id, "sitemap");
        },
    );
    assert_eq!(reads, 1);
}

fn long_pending_url(db: &Connection) -> rusqlite::Result<()> {
    // Both URL strings fit in 32 KiB until the 20 KiB validator joins them.
    super::pending::page(db, &"x".repeat(10_000))
}

fn long_validator(db: &Connection) -> rusqlite::Result<()> {
    schedule(db)?;
    db.prepare_cached("UPDATE revisits SET etag=?1 WHERE work_item='front'")?
        .execute(["v".repeat(20_000)])?;
    Ok(())
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::both_fit(64 * 1024, 0)]
#[case::only_one_fits(32 * 1024, 1)]
fn the_reopened_schedule_shares_the_budget_with_pending_work(
    #[case] budget: u64,
    #[case] expected_reads: u64,
) {
    let reads = with_gate(
        budget,
        |db| {
            long_pending_url(db)?;
            long_validator(db)
        },
        async |state, _, gate, clock| {
            assert_eq!(state.waiting(None, 1).await.unwrap(), [first_visit()]);
            state
                .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
                .await
                .unwrap();
            assert_eq!(gate.admit(clock.now()).unwrap().id, "sitemap");
        },
    );
    assert_eq!(reads, expected_reads);
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::schedule_still_resident(false, 1)]
#[case::large_visit_forgotten(true, 0)]
fn a_pending_arrival_uses_the_room_left_by_revisits(
    #[case] forget: bool,
    #[case] expected_reads: u64,
) {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (mut state, writer) = reopened(&env, &owner, 32 * 1024, &metrics, long_validator).await;
        if forget {
            state.forget_revisits(&["front".to_owned()]);
        }
        let committed = state.stored.commits();
        let work = metrics.counted_work().clone();
        let added = writer
            .write(move |db| {
                long_pending_url(db)?;
                work_items::leasable(db, &["first".to_owned()], &work)
            })
            .await
            .unwrap();
        assert_eq!(state.added(added, committed), [first_visit()]);
        assert_eq!(state.waiting(None, 1).await.unwrap(), [first_visit()]);
        drop(state);
        drop(writer);
        owner.wait().await;
    });
    assert_eq!(metrics.counted_work().read(Row::LeaseReads), expected_reads);
}

/// Covers: `setting:crawl.revisit.order`
#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_later_due_source_and_forefront_page_compete_before_the_domain_turn(#[case] budget: u64) {
    with_gate(budget, burst, async |state, _, gate, clock| {
        assert_eq!(gate.enqueue(first_visit()), Placement::Queued);
        state
            .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
        let mut taken = Vec::new();
        while taken.len() < 6 {
            let item = gate.admit(clock.now()).unwrap();
            gate.ended(&item.key, clock.now(), Ended::Done);
            if item.key == KEY {
                taken.push(item.id);
            }
        }
        assert_eq!(
            taken,
            ["sitemap", "feed", "first", "latest", "front", "priority"]
        );
        assert!(gate.waiting_under(KEY) <= 64);
    });
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_held_domain_cannot_hide_a_smaller_ready_domain_or_its_next_wake(#[case] budget: u64) {
    with_gate(budget, burst, async |state, _, gate, clock| {
        state
            .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
        gate.hold(
            KEY,
            clock.now() + std::time::Duration::from_secs(60),
            Held::BackOff,
        );
        let small = gate
            .admit(clock.now())
            .expect("the small domain has a turn");
        assert_eq!(small.id, "page-145");
        assert_eq!(state.next_revisit_due_at(), Some(NOW + 100));
        assert!(gate.admit(clock.now()).is_none());
        state
            .enqueue_due_revisits(NOW + 100, |item| gate.enqueue(item))
            .await
            .unwrap();
        assert_eq!(gate.admit(clock.now()).unwrap().id, "page-146");
    });
}

/// Covers: `setting:crawl.revisit.order`, `setting:run_state.memory.budget`
#[rstest]
#[case::resident(1_000_000, 0)]
#[case::spilled(0, 5)]
fn a_burst_drains_in_order_without_rereading_earlier_windows(
    #[case] budget: u64,
    #[case] max_fills: u64,
) {
    let fills = with_gate(budget, burst, async |state, _, gate, clock| {
        state
            .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
        let mut order = Vec::new();
        while let Some(item) = gate.admit(clock.now()) {
            let leases = state
                .leasable(vec![(item.id.clone(), item.key.clone())])
                .await
                .unwrap();
            assert_eq!(leases.len(), 1);
            assert!(leases[0].is_revisit);
            assert_eq!(leases[0].crawl_request.id, item.id);
            gate.ended(&item.key, clock.now(), Ended::Done);
            if item.refill.needed() {
                state
                    .refill_revisits(&item.key, NOW, |item| gate.enqueue(item))
                    .await
                    .unwrap();
            }
            if item.key == KEY {
                order.push(item.id);
            }
        }
        let expected = ["sitemap", "feed", "latest", "front", "priority", "z", "a"]
            .map(str::to_owned)
            .into_iter()
            .chain((10..=144).map(|id| format!("page-{id}")))
            .collect::<Vec<_>>();
        assert_eq!(order, expected);
        assert_eq!(state.next_revisit_due_at(), Some(NOW + 100));
    });
    // 143 due items in three initial windows. Two refills supply the tail
    // of the large domain even when its earlier claims are still in flight.
    assert!(fills <= max_fills, "the burst took {fills} reader fills");
}

fn due_feeds(db: &Connection) -> rusqlite::Result<()> {
    super::pending::seed(db)?;
    let site = super::pending::FEEDS;
    db.prepare_cached(
        "UPDATE work_items SET status='succeeded', attempts=1, lease_epoch=1
         WHERE domain_key=?1 AND position<=126",
    )?
    .execute([site])?;
    for position in (2..=126).step_by(2) {
        revisit::upsert(
            db,
            &RevisitRow {
                work_item: position.to_string(),
                identity: format!("https://{site}/{position}"),
                domain_key: site.to_owned(),
                next_visit_at: Some(NOW),
                visits: 1,
                ..RevisitRow::default()
            },
        )?;
    }
    Ok(())
}

/// Covers: `setting:crawl.revisit.order`
#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn finish_restores_the_first_pending_feed_before_admitting_a_page(#[case] budget: u64) {
    with_gate(budget, due_feeds, async |state, _, gate, clock| {
        let site = super::pending::FEEDS;
        let pending = state.waiting(Some(site), gate.bound()).await.unwrap();
        state.enqueue_pending(pending, |item| gate.enqueue(item));
        state
            .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
        assert_eq!(gate.waiting_under(site), gate.bound());

        for key in state.drop_unleased_revisits(|key, id| gate.withdraw(key, id)) {
            let pending = state.waiting(Some(&key), gate.bound()).await.unwrap();
            state.enqueue_pending(pending, |item| gate.enqueue(item));
        }
        assert_eq!(gate.admit(clock.now()).unwrap().id, "128");
    });
}

#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_hint_in_the_open_batch_gets_the_same_first_turn_after_spill(#[case] budget: u64) {
    with_gate(budget, burst, async |state, writer, gate, clock| {
        let mut earlier = writer
            .read(|db| revisit::get(db, "page-146"))
            .await
            .unwrap()
            .unwrap();
        earlier.row.next_visit_at = Some(NOW - 2);
        state.bring_revisit_forward(earlier, state.stored.commits());
        state
            .enqueue_due_revisits(NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
        assert_eq!(gate.admit(clock.now()).unwrap().id, "page-146");
    });
}

#[rstest]
#[case::resident(1_000_000, true)]
#[case::spilled(0, false)]
fn revisit_overlay_rejects_stale_commits_and_clears_on_advance_and_seal(
    #[case] budget: u64,
    #[case] expect_resident: bool,
) {
    with_gate(budget, burst, async |state, writer, _gate, _clock| {
        let mut first = writer
            .read(|db| revisit::get(db, "page-146"))
            .await
            .unwrap()
            .unwrap();
        first.row.next_visit_at = Some(NOW - 3);
        let base = state.stored.commits();
        // Advance watermark to base + 5, then record a stale update at base + 2.
        state.revisits.seen(base + 5);
        state.bring_revisit_forward(first.clone(), base + 2);
        // Stale update must still update the resident cache when resident,
        // without polluting the uncommitted overlay.
        assert_eq!(
            state
                .revisit_row("page-146")
                .and_then(|row| row.next_visit_at),
            expect_resident.then_some(NOW - 3)
        );
        assert_eq!(state.revisits.overlay_bytes(), 0);

        // Current-watermark update enters the overlay and survives seen(base + 5),
        // then clears on advancing commit and seal.
        first.row.next_visit_at = Some(NOW - 1);
        state.bring_revisit_forward(first.clone(), base + 5);
        state.revisits.seen(base + 5);
        assert_eq!(
            state
                .revisit_row("page-146")
                .and_then(|row| row.next_visit_at),
            Some(NOW - 1)
        );
        state.revisits.seen(base + 6);
        assert_eq!(
            state
                .revisit_row("page-146")
                .and_then(|row| row.next_visit_at),
            expect_resident.then_some(NOW - 1)
        );

        first.row.next_visit_at = Some(NOW - 2);
        state.bring_revisit_forward(first, base + 6);
        state.revisits.sealed();
        assert_eq!(
            state
                .revisit_row("page-146")
                .and_then(|row| row.next_visit_at),
            expect_resident.then_some(NOW - 2)
        );
    });
}
