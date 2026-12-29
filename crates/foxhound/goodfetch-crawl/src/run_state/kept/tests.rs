//! What the crawl keeps of its pending work items within the Run's memory
//! budget (#2169): the heap they hold, as the process's own allocator
//! counts it, and the budget they share with the Frontier's visits.

use std::alloc::System;

use goodfetch_engine::admission::Waiting;
use goodfetch_engine::heap;
use goodfetch_frontier::{BudgetHolder, SharedBudget};
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use rstest::rstest;
use rusqlite::Connection;

use super::{Kept, Leasing, Whole};
use crate::work_items::{self, Again, Leased};

// The unit tests' count of the live heap, around the system's allocator,
// which `heap::live` reads; every other test allocates as before.
#[global_allocator]
static ALLOCATOR: heap::Counting<System> = heap::Counting::new(System);

/// The test budget of `run_state.memory.budget`.
const BUDGET: u64 = 1 << 20;

/// The `n`th work item, pending on one of `domains` domains, as a seed's
/// is.
fn leased(n: u64, domains: u64) -> Leased {
    let id = format!("work-item-{n:08}");
    let url_str = format!("https://site-{n}.test/");
    let url = goodfetch_frontier::ParsedUrl::parse(&url_str).ok();
    Leased {
        crawl_request: CrawlRequest {
            id: id.clone(),
            url: url_str,
            label: "seed".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            body: None,
            headers: std::collections::BTreeMap::new(),
        },
        url,
        attempt: 1,
        tries: 1,
        lease_epoch: 0,
        waiting: Waiting {
            id,
            key: format!("site-{}.test", n % domains),
            priority: 0,
            order: i64::try_from(n).unwrap(),
            forefront: false,
            lane: 0,
        },
        source: None,
        trap_link_suspected: false,
        is_revisit: false,
        revisit_row: None,
        revisit_previous_outcome: None,
        initial_interval_ms: None,
        secret_headers: std::collections::BTreeMap::new(),
    }
}

/// What a crawl keeps as it opens on an empty run file, within `budget`
/// bytes, every pending work item in memory, alongside its shared budget.
fn kept_with_budget(budget: u64) -> (Kept, SharedBudget) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = Connection::open_in_memory().unwrap();
    for statement in work_items::TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    let shared = SharedBudget::new(budget);
    let whole = Whole::read(
        &connection,
        &shared,
        &goodfetch_counted_work::CountedWork::default(),
        false,
    )
    .unwrap();
    assert!(
        whole.is_some(),
        "an empty run file's pending work items fit"
    );
    (Kept::new(whole), shared)
}

/// What a crawl keeps as it opens on an empty run file, within `budget`
/// bytes, every pending work item in memory.
fn kept(budget: u64) -> Kept {
    kept_with_budget(budget).0
}

/// Combined bytes held by `kept`'s resident cache and uncommitted overlay.
fn kept_bytes(kept: &Kept) -> u64 {
    kept.whole
        .as_ref()
        .map_or(0, Whole::bytes)
        .saturating_add(kept.overlay_bytes())
}

/// Pending work items added until they spill hold at most the budget,
/// plus 10 %, of the heap, as the process's allocator counts it, and fill
/// at least half of it: the count memory keeps is the heap they hold,
/// whether each domain's queue holds one work item or one queue holds
/// them all.
#[rstest]
#[case::one_domain(1)]
#[case::a_domain_each(u64::MAX)]
fn pending_work_items_kept_up_to_the_budget_hold_the_heap_it_names(#[case] domains: u64) {
    let mut kept = kept(BUDGET);
    let before = heap::live().unwrap();
    let mut held = 0;

    for n in 0.. {
        kept.added(leased(n, domains), 0);
        // A read that starts past the first commit sees the write: only
        // the pending work items kept whole stay.
        kept.seen(1);
        if kept.whole().is_none() {
            break;
        }
        held = held.max(heap::live().unwrap().saturating_sub(before));
    }

    assert!(
        held * 10 <= BUDGET * 11,
        "the pending work items held {held} bytes of the heap at a budget of {BUDGET}"
    );
    assert!(
        held * 2 >= BUDGET,
        "the pending work items spilled at {held} bytes of the heap, at a budget of {BUDGET}"
    );
}

/// Moving the first of twelve requests can leave the old queue split.
/// Keep the same IDs in the rows table to isolate the queues' growth.
#[test]
fn rekeying_the_first_request_keeps_both_domain_queues_charged() {
    let mut kept = kept(BUDGET);
    for n in 1..=12 {
        kept.added(leased(n, 1), 0);
    }
    kept.seen(1);
    let before = heap::live().unwrap();
    let charged = kept_bytes(&kept);

    // The change is already committed, so only the queues change size.
    kept.added(leased(1, 2), 0);

    let growth = heap::live().unwrap().saturating_sub(before);
    let increase = kept_bytes(&kept).saturating_sub(charged);
    let whole = kept.whole().unwrap();
    assert_eq!(whole.waiting(Some("site-1.test"), 1)[0].order, 1);
    assert_eq!(whole.waiting(Some("site-0.test"), 1)[0].order, 2);
    assert!(
        growth > 0 && growth * 10 <= increase * 11,
        "charged {increase} more but grew by {growth}"
    );
}

/// Adds `leased` pending.
fn add(kept: &mut Kept, leased: Leased) {
    kept.added(leased, 0);
}

/// Settles the attempt of `leased` for a retry.
fn retry(kept: &mut Kept, leased: Leased) {
    kept.settled(leased, Again::Retried, 0);
}

/// A work item made pending while the Frontier's visits hold all of the
/// budget but a byte spills the pending work items, whether an attempt
/// added it or its own attempt was retried: together they would pass the
/// budget, though the work item alone fits.
#[rstest]
#[case::added(add)]
#[case::retried(retry)]
fn a_work_item_made_pending_past_the_budget_beside_the_frontiers_visits_spills(
    #[case] pend: fn(&mut Kept, Leased),
) {
    let (mut kept, budget) = kept_with_budget(BUDGET);
    let mut frontier = budget.holder(BudgetHolder::FrontierVisits);
    frontier.set(BUDGET - 1);

    pend(&mut kept, leased(0, 1));
    // Past the first commit, only the pending work items kept whole say
    // where it waits.
    kept.seen(1);

    assert!(
        kept.whole().is_none(),
        "the pending work items stayed in memory past the budget beside the Frontier's visits"
    );
    assert_eq!(
        budget.held(BudgetHolder::PendingWorkItems),
        0,
        "spilling Whole must zero its SharedBudget holder via RAII drop"
    );
}

/// Work items added in batches across advancing commits without an
/// intervening read drop the earlier commits' kept changes on their own:
/// once the whole pending set spills past the budget, the heap held stays
/// within the budget while the latest open commit's items stay pending.
#[test]
fn pending_work_items_added_across_advancing_commits_hold_bounded_heap_after_spilling() {
    const COMMITS: u64 = 64;
    const BATCH: u64 = 128;

    let mut kept = kept(BUDGET);
    let before = heap::live().unwrap();

    for commit in 1..=COMMITS {
        let base = (commit - 1) * BATCH;
        for offset in 0..BATCH {
            kept.added(leased(base + offset, 1), commit);
        }
    }

    let held = heap::live().unwrap().saturating_sub(before);
    let pending = kept.pending(None).count();

    assert!(
        kept.whole().is_none(),
        "the pending work items did not spill past the budget"
    );
    assert!(
        held <= BUDGET,
        "kept held {held} bytes of the heap across {COMMITS} commits at a budget of {BUDGET}"
    );
    assert_eq!(
        pending,
        usize::try_from(BATCH).unwrap(),
        "only the latest commit's work items should stay pending in known"
    );
}

/// An oversized batch in one commit shrinks its kept table once the next
/// commit is observed, so its heap does not stay pinned after spilling.
#[test]
fn an_oversized_commit_batch_releases_its_heap_once_commits_advance() {
    const OVERSIZED: u64 = 2_048;

    let mut kept = kept(BUDGET);
    let before = heap::live().unwrap();

    for n in 0..OVERSIZED {
        kept.added(leased(n, 1), 1);
    }
    let peak = heap::live().unwrap().saturating_sub(before);

    kept.seen(2);
    let after = heap::live().unwrap().saturating_sub(before);

    assert!(
        peak > BUDGET,
        "expected oversized commit batch ({peak} B) to exceed budget {BUDGET}"
    );
    assert!(
        after * 8 < peak,
        "kept still held {after} bytes after advancing past an oversized batch of {peak} bytes"
    );
}

/// Changes answered at an earlier commit than the latest observed one never
/// linger in `known`, while an in-flight claim still clears on settle and
/// `Whole` still reflects the retry or removal.
#[rstest]
#[case::retried(Again::Retried, true)]
#[case::ended(Again::Not, false)]
fn stale_commit_settle_clears_in_flight_and_updates_whole(
    #[case] again: Again,
    #[case] kept_in_whole: bool,
) {
    let mut kept = kept(BUDGET);
    let item = leased(0, 1);
    let id = item.crawl_request.id.clone();

    kept.added(item.clone(), 1);
    kept.claimed(id.clone());
    assert!(kept.holds(&id));

    // Advance commits past the attempt's own commit while it is in flight.
    kept.seen(5);
    assert!(kept.holds(&id), "in-flight claim must survive seen()");

    // Outcome answered at an older commit must clear InFlight without
    // leaving a stale Pending/Gone overlay entry behind.
    kept.settled(item, again, 3);

    assert!(
        !kept.holds(&id),
        "settled must clear InFlight even on stale commit"
    );
    assert_eq!(kept.held(), 0);
    assert_eq!(kept.pending(None).count(), 0);
    assert!(matches!(kept.leasing(&id), Leasing::Unknown));
    let in_whole = kept
        .whole()
        .is_some_and(|whole| whole.pending(10).iter().any(|pending| pending == &id));
    assert_eq!(in_whole, kept_in_whole);
}

/// A stale `gone` still removes the item from `Whole` without re-inserting a
/// `Gone` overlay entry.
#[test]
fn stale_commit_gone_updates_whole_without_polluting_known() {
    let mut kept = kept(BUDGET);
    let item = leased(0, 1);
    let id = item.crawl_request.id.clone();
    kept.added(item, 1);
    kept.seen(5);

    kept.gone(id.clone(), 2);

    assert!(!kept.holds(&id));
    assert!(
        kept.whole()
            .is_some_and(|whole| whole.pending(10).is_empty()),
        "stale gone must still remove the item from Whole"
    );
}

/// A stale `added` still inserts into `Whole` without re-inserting into `known`.
#[test]
fn stale_commit_added_updates_whole_without_polluting_known() {
    let mut kept = kept(BUDGET);
    let item = leased(1, 1);
    let id = item.crawl_request.id.clone();
    kept.seen(5);

    kept.added(item, 3);

    assert_eq!(kept.pending(None).count(), 0);
    assert!(
        kept.whole()
            .is_some_and(|whole| whole.pending(10) == vec![id]),
        "stale added must still insert into Whole"
    );
}

/// A `gone` stamped with an earlier commit (e.g. from `Teacher::teach` inside
/// the same transaction that committed the barrier admission) must clear a
/// `Pending` entry stamped with the post-commit count instead of leaving it
/// leasable.
#[test]
fn stale_commit_gone_clears_newer_pending_without_polluting_known() {
    let mut kept = kept(BUDGET);
    let item = leased(0, 1);
    let id = item.crawl_request.id.clone();
    kept.added(item, 6);

    kept.gone(id.clone(), 5);

    assert!(!kept.holds(&id));
    assert_eq!(kept.pending(None).count(), 0);
    assert!(matches!(kept.leasing(&id), Leasing::Unknown));
    assert!(
        kept.whole()
            .is_some_and(|whole| whole.pending(10).is_empty()),
        "stale gone must also remove the item from Whole"
    );
}

/// A stale `gone` must preserve an `InFlight` claim so the running attempt's
/// settlement remains authoritative.
#[test]
fn stale_commit_gone_preserves_in_flight_claim() {
    let mut kept = kept(BUDGET);
    let item = leased(0, 1);
    let id = item.crawl_request.id.clone();
    kept.added(item, 6);
    kept.claimed(id.clone());

    kept.gone(id.clone(), 5);

    assert!(kept.holds(&id));
    assert_eq!(kept.held(), 1);
    assert!(matches!(kept.leasing(&id), Leasing::Unleasable));
}

/// A stale `settled` must not delete a newer `Pending` entry in `known`
/// (e.g. when a readmission or give-back overtook an older settlement).
#[test]
fn stale_commit_settled_preserves_newer_pending_entry() {
    let mut kept = kept(BUDGET);
    let item = leased(0, 1);
    let id = item.crawl_request.id.clone();
    kept.added(item.clone(), 6);

    kept.settled(item, Again::Not, 5);

    assert_eq!(kept.pending(None).count(), 1);
    assert!(matches!(kept.leasing(&id), Leasing::Kept(_)));
}
