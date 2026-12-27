//! What a Continuous crawl can lease after a bounded domain queue drains.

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
use crate::work_items::{Changed, Leased};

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
    if next.drained {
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
    with_queue(budget, async |state, _, gate, clock| {
        if revisit_first {
            offer_due(state, gate).await;
        }
        let first = state.waiting(None, 1).await.unwrap().pop().unwrap();
        state.enqueued(gate.enqueue(first));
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
    with_queue(0, async |state, writer, gate, clock| {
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
    with_queue(0, async |state, writer, gate, clock| {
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

/// Covers: `setting:run_state.memory.budget`
#[rstest]
#[case::spilled_after_visit(1_000_000)]
#[case::spilled_before_visit(0)]
fn a_hint_after_spill_reopens_the_unwritten_visit(#[case] budget: u64) {
    with_queue(budget, async |state, writer, gate, clock| {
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
