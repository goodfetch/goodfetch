//! What a Continuous crawl can lease after a bounded domain queue drains.

use std::time::{Duration, SystemTime};

use goodfetch_engine::admission::{Ended, Gate as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::{Durability, RunStateOptions};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_frontier::revisit::{self, RevisitRow};
use goodfetch_frontier::{DomainKeys, DomainQueues};
use goodfetch_protocol::foxhound::continuous::{RevisitDomainShare, RevisitOrder};
use goodfetch_protocol::foxhound::outcomes::OutcomeKind;
use goodfetch_protocol::run::durability::BatchThreshold;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use rusqlite::Connection;

use super::{EngineRunState, KEY, NOW, RunState, TierChoices, stored_run};
use crate::work_items::{self, Changed, Failure, Leased, Unsuccessful};

fn due(id: &str) -> RevisitRow {
    RevisitRow {
        work_item: id.to_owned(),
        identity: format!("https://{KEY}/{id}"),
        domain_key: KEY.to_owned(),
        next_visit_at: Some(NOW),
        visits: 1,
        ..RevisitRow::default()
    }
}

fn seed(connection: &Connection) -> rusqlite::Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO work_items
         (id, position, url, method, label, depth, status, attempts, retried_from,
          lease_epoch, domain_key, priority)
         VALUES ('first', 1, ?1, 'GET', 'page', 0, 'pending', 0, 0, 0, ?3, 10),
                ('page', 2, ?2, 'GET', 'page', 0, 'succeeded', 1, 0, 1, ?3, 0)",
        )?
        .execute([
            format!("https://{KEY}/first"),
            format!("https://{KEY}/page"),
            KEY.to_owned(),
        ])?;
    revisit::upsert(connection, &due("page"))
}

fn page_status(connection: &Connection, status: &str) -> rusqlite::Result<usize> {
    connection
        .prepare_cached("UPDATE work_items SET status=?1 WHERE id='page'")?
        .execute([status])
}

async fn claim(state: &mut RunState, writer: &EngineRunState, page: &Leased) {
    let claims = state.claim(std::slice::from_ref(page));
    let lost = writer.write_deferred(claims).await.unwrap();
    assert_eq!(lost, Vec::<String>::new());
}

#[expect(
    clippy::disallowed_methods,
    reason = "use the test's deterministic Clock and Entropy (ADR 0059)"
)]
fn with_queue(
    budget: u64,
    seed: fn(&Connection) -> rusqlite::Result<()>,
    test: impl AsyncFnOnce(&mut RunState, &EngineRunState, &mut DomainQueues, &Clock),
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
            .open(Entropy::seeded(env.seed()), true)
            .await
            .unwrap();
        let mut state = RunState::owned(
            pool,
            TierChoices::default(),
            opening,
            stored,
            owner.state_owner(),
        );
        let mut gate = DomainQueues::new(DomainKeys::default(), 1, Entropy::seeded(env.seed()))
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
}

async fn offer_due(state: &mut RunState, gate: &mut DomainQueues) {
    state
        .enqueue_due_revisits(NOW, |waiting| gate.enqueue(waiting))
        .await
        .unwrap();
}

async fn lease(state: &mut RunState, gate: &mut DomainQueues, clock: &Clock) -> Option<Leased> {
    let next = gate.admit(clock.now())?;
    let leased = state
        .leasable(vec![(next.id, next.key.clone())])
        .await
        .unwrap()
        .pop();
    if next.refill.needed() {
        state
            .refill_revisits(&next.key, NOW, |item| gate.enqueue(item))
            .await
            .unwrap();
    }
    leased
}

/// Covers: `setting:crawl.revisit.order`
#[rstest]
#[case::rejected(false, 1_000_000)]
#[case::displaced(true, 1_000_000)]
#[case::rejected_on_disk(false, 0)]
#[case::displaced_on_disk(true, 0)]
fn a_revisit_outside_a_full_domain_queue_returns_after_drain(
    #[case] revisit_first: bool,
    #[case] budget: u64,
) {
    with_queue(budget, seed, async |state, _, gate, clock| {
        if revisit_first {
            offer_due(state, gate).await;
        }
        let first = state.waiting(None, 1).await.unwrap().pop().unwrap();
        state.enqueue_pending([first], |item| gate.enqueue(item));
        if !revisit_first {
            offer_due(state, gate).await;
        }

        let first = lease(state, gate, clock).await.unwrap();
        assert_eq!(first.crawl_request.id, "first");
        gate.ended(KEY, clock.now(), Ended::Done);
        offer_due(state, gate).await;
        let page = lease(state, gate, clock)
            .await
            .expect("due after the queue drained");
        assert_eq!(page.crawl_request.id, "page");
        assert!(page.is_revisit);
        assert_eq!(page.lease_epoch, 2);
    });
}

#[test]
fn a_higher_priority_revisit_displaces_a_page_for_one_turn() {
    with_queue(0, seed, async |state, writer, gate, clock| {
        offer_due(state, gate).await;
        let earlier = writer
            .write(|db| {
                db.prepare_cached(
                    "UPDATE work_items SET status='succeeded', attempts=1, lease_epoch=1
                 WHERE id='first'",
                )?
                .execute([])?;
                revisit::upsert(db, &due("first"))?;
                revisit::get(db, "first")
            })
            .await
            .unwrap()
            .unwrap();
        state.bring_revisit_forward(earlier, 0);

        offer_due(state, gate).await;
        let first = lease(state, gate, clock).await.unwrap();
        assert_eq!(first.crawl_request.id, "first");
        assert!(first.is_revisit);
        let mut row = first.revisit_row.clone().unwrap();
        row.next_visit_at = None;
        state.record_revisit(
            first,
            row,
            (OutcomeKind::Succeeded, String::new()),
            state.stored.commits(),
        );
        gate.ended(KEY, clock.now(), Ended::Done);

        offer_due(state, gate).await;
        let page = lease(state, gate, clock).await.expect("displaced page");
        assert_eq!(page.crawl_request.id, "page");
        assert!(page.is_revisit);
    });
}

#[test]
fn a_missing_lease_leaves_the_revisit_available_to_the_next_fill() {
    with_queue(0, seed, async |state, writer, gate, clock| {
        offer_due(state, gate).await;
        writer.write(|db| page_status(db, "leased")).await.unwrap();
        assert!(lease(state, gate, clock).await.is_none());
        gate.ended(KEY, clock.now(), Ended::Done);
        writer
            .write(|db| page_status(db, "succeeded"))
            .await
            .unwrap();

        offer_due(state, gate).await;
        let page = lease(state, gate, clock)
            .await
            .expect("the page is leasable again");
        assert_eq!(page.crawl_request.id, "page");
        assert!(page.is_revisit);
    });
}

async fn finish_page(
    state: &mut RunState,
    writer: &EngineRunState,
    gate: &mut DomainQueues,
    clock: &Clock,
) -> u64 {
    offer_due(state, gate).await;
    let page = lease(state, gate, clock).await.unwrap();
    let committed = state.stored.commits();
    claim(state, writer, &page).await;
    gate.ended(KEY, clock.now(), Ended::Done);
    let mut row = page.revisit_row.clone().unwrap();
    row.visits += 1;
    row.next_visit_at = Some(NOW + 1);
    let written = row.clone();
    writer
        .write_deferred(move |db| {
            page_status(db, "unchanged")?;
            revisit::upsert(db, &written)
        })
        .await
        .unwrap();
    let previous = (OutcomeKind::Unchanged, String::new());
    state.changed(Changed {
        ended: vec![previous.clone()],
        ..Changed::default()
    });
    state.record_revisit(page, row, previous, committed);
    committed
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::nothing_due(false)]
#[case::no_deferred_items(true)]
fn an_idle_schedule_releases_the_committed_lease_after_spill(#[case] refill: bool) {
    with_queue(0, seed, async |state, writer, gate, clock| {
        let committed = finish_page(state, writer, gate, clock).await;
        offer_due(state, gate).await;
        assert_eq!(state.revisit_row("page").unwrap().visits, 2);

        writer.seal().await.unwrap();
        assert!(state.stored.commits() > committed);
        if refill {
            state
                .refill_revisits(KEY, NOW, |item| gate.enqueue(item))
                .await
                .unwrap();
        } else {
            offer_due(state, gate).await;
        }
        assert!(state.revisit_row("page").is_none());
        assert_eq!(state.next_revisit_due_at(), Some(NOW + 1));
    });
}

/// Covers: `setting:run_state.memory.budget`
#[test]
fn a_new_visit_after_spill_keeps_only_the_open_batch() {
    with_queue(0, seed, async |state, writer, gate, clock| {
        finish_page(state, writer, gate, clock).await;
        writer.seal().await.unwrap();
        let first = state
            .leasable(vec![("first".to_owned(), KEY.to_owned())])
            .await
            .unwrap()
            .pop()
            .unwrap();
        state.record_revisit(
            first,
            due("first"),
            (OutcomeKind::Succeeded, String::new()),
            state.stored.commits(),
        );
        assert!(state.revisit_row("page").is_none());
        assert_eq!(state.revisit_row("first"), Some(&due("first")));
    });
}

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::spilled_after_visit(1_000_000)]
#[case::spilled_before_visit(0)]
fn a_hint_after_spill_reopens_the_unwritten_visit(#[case] budget: u64) {
    with_queue(budget, seed, async |state, writer, gate, clock| {
        let committed = finish_page(state, writer, gate, clock).await;
        state.revisits.spill();
        let mut hint = state.scheduled_revisit("page").unwrap().clone();
        hint.row.next_visit_at = Some(NOW);
        let written = hint.row.clone();
        writer
            .write_deferred(move |db| revisit::upsert(db, &written))
            .await
            .unwrap();
        state.bring_revisit_forward(hint, committed);

        offer_due(state, gate).await;
        let page = lease(state, gate, clock).await.unwrap();
        assert_eq!(page.lease_epoch, 3);
        claim(state, writer, &page).await;
        assert_eq!(page.revisit_row.unwrap().visits, 2);
        assert_eq!(state.tally.ended(&OutcomeKind::Unchanged).next(), None);
        assert_eq!(state.stored.commits(), committed);
    });
}

fn previous_page(db: &Connection) -> rusqlite::Result<()> {
    seed(db)?;
    page_status(db, "leased")?;
    assert!(work_items::end(
        db,
        "page",
        1,
        Unsuccessful::Unchanged,
        SystemTime::UNIX_EPOCH,
        &mut Changed::default(),
    )?);
    Ok(())
}

fn retry(db: &Connection) -> rusqlite::Result<()> {
    previous_page(db)?;
    let claim = work_items::Claiming {
        key: work_items::AttemptKey::new("page".to_owned(), 2),
        revisit: true,
    };
    assert_eq!(work_items::claim(db, &[claim])?, Vec::<String>::new());
    assert!(work_items::end(
        db,
        "page",
        2,
        Unsuccessful::Retried(Failure::new("response_unavailable", "retry")),
        SystemTime::UNIX_EPOCH,
        &mut Changed::default(),
    )?);
    Ok(())
}

async fn queue_retry(state: &mut RunState, gate: &mut DomainQueues) {
    let item = state
        .waiting(None, 2)
        .await
        .unwrap()
        .into_iter()
        .find(|item| item.id == "page")
        .unwrap();
    state.enqueue_pending([item], |waiting| gate.enqueue(waiting));
}

#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_resumed_retry_keeps_the_visit_without_queuing_it_twice(#[case] budget: u64) {
    with_queue(budget, retry, async |state, _, gate, clock| {
        offer_due(state, gate).await;
        assert!(!state.has_queued_revisits());
        queue_retry(state, gate).await;
        let item = lease(state, gate, clock).await.unwrap();
        assert_eq!(item.lease_epoch, 3);
        assert_eq!(item.tries, 2);
        assert!(!item.is_revisit);
        assert_eq!(item.revisit_row, Some(due("page")));
        assert_eq!(state.tally.left(), 2);
    });
}

fn feed(db: &Connection) -> rusqlite::Result<()> {
    seed(db)?;
    db.prepare_cached(
        "INSERT INTO syndication_sources (work_item, url, rules, reads, failures)
         SELECT id, url, '[]', 1, 0 FROM work_items WHERE id='page'",
    )?
    .execute([])?;
    Ok(())
}

#[rstest]
#[case::resident(1_000_000)]
#[case::spilled(0)]
fn a_feed_due_again_counts_as_work_until_it_ends(#[case] budget: u64) {
    with_queue(budget, feed, async |state, _, gate, clock| {
        offer_due(state, gate).await;
        let item = lease(state, gate, clock).await.unwrap();
        assert!(item.is_source());
        assert_eq!(state.tally.left(), 2);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    Page,
    Retry,
    Feed,
}

/// Covers: `setting:revisit.on_error`
#[rstest]
#[case::page(Refused::Page, 1_000_000)]
#[case::page_spilled(Refused::Page, 0)]
#[case::retry(Refused::Retry, 1_000_000)]
#[case::retry_spilled(Refused::Retry, 0)]
#[case::feed(Refused::Feed, 1_000_000)]
#[case::feed_spilled(Refused::Feed, 0)]
fn a_refused_visit_fails_once_and_keeps_its_next_poll(#[case] kind: Refused, #[case] budget: u64) {
    let setup = match kind {
        Refused::Page => previous_page,
        Refused::Retry => retry,
        Refused::Feed => feed,
    };
    with_queue(budget, setup, async |state, writer, gate, clock| {
        if kind == Refused::Retry {
            queue_retry(state, gate).await;
        } else {
            offer_due(state, gate).await;
        }
        let item = gate.admit(clock.now()).unwrap();
        assert_eq!(item.id, "page");
        let committed = state.stored.commits();
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(NOW);
        let failure = Failure::new("response_unavailable", "site hold");
        let ended = state
            .end_unsent(
                [(
                    item.id,
                    failure,
                    now + Duration::from_millis(if kind == Refused::Feed { 80 } else { 40 }),
                )],
                now,
                |_| Some(50),
            )
            .await
            .unwrap();
        assert_eq!(ended, 1);
        gate.ended(KEY, clock.now(), Ended::Done);
        assert_eq!(state.stored.commits(), committed);
        assert!(!state.has_queued_revisits());
        let next = if kind == Refused::Feed {
            NOW + 80
        } else {
            NOW + 50
        };
        let row = state.revisit_row("page").unwrap();
        assert_eq!(row.next_visit_at, Some(next));
        assert_eq!(row.visits, 1);
        assert_eq!(state.tally.left(), 1);
        assert_eq!(state.tally.ended(&OutcomeKind::Unchanged).next(), None);
        let failed = (kind != Refused::Feed).then_some(("response_unavailable", 1));
        assert_eq!(state.tally.ended(&OutcomeKind::Failed).next(), failed);
        state
            .enqueue_due_revisits(next - 1, |waiting| gate.enqueue(waiting))
            .await
            .unwrap();
        assert!(gate.admit(clock.now()).is_none());

        state.seal().await.unwrap();
        let epoch = if kind == Refused::Retry { 3 } else { 2 };
        let disk = writer.write(move |db| {
            let record = db.prepare_cached(
                "SELECT attempts, lease_epoch, (SELECT count(*) FROM outcomes WHERE work_item='page')
                 FROM work_items WHERE id='page' AND status='failed' AND error_code='response_unavailable'",
            )?.query_row([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?, r.get::<_, u32>(2)?)))?;
            assert_eq!(record, (epoch, epoch, u32::from(kind != Refused::Feed)));
            if kind == Refused::Feed {
                let report = db.prepare_cached(
                    "SELECT reads, failures FROM syndication_sources WHERE work_item='page'",
                )?.query_row([], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u32>(1)?)))?;
                assert_eq!(report, (1, 1));
            }
            crate::run_state::Tally::read(db)
        }).await.unwrap();
        assert_eq!(*state.tally, disk);
        state
            .enqueue_due_revisits(next, |waiting| gate.enqueue(waiting))
            .await
            .unwrap();
        let poll = lease(state, gate, clock).await.unwrap();
        assert_eq!(poll.crawl_request.id, "page");
        assert_eq!(poll.lease_epoch, u64::from(epoch) + 1);
        assert_eq!(state.tally.left(), 2);
    });
}
