//! Unit tests for `Book`'s in-flight marks and `Shelf`'s lock-free waits
//! across all five journal-write sites (`close`, `marked_sent`,
//! `begin_external_driver`, `reconcile`, and `free_key`/`open`) plus
//! `settle_run`, proving STYLE.md's "Never hold a lock across `.await`" rule
//! keeps the book and the Effect journal in step under races.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_protocol::connection::CALL_CANCELLED;
use goodfetch_protocol::effect::{
    EffectAttempt, EffectCloseParams, EffectClosed, EffectOpenParams,
};
use goodfetch_protocol::run::{CrawlRequestRef, RunId};
use tokio_util::sync::CancellationToken;

use super::journal::{
    Declared, SECRET_BYTES, TABLES, declare, interrupted, mark_sent, row as journal_row,
};
use super::lifecycle::EffectEvent;
use super::{
    Attempt, Body, BodyActivity, Book, CloseClaim, CloseReconcileInput, Effects, KeyReservation,
    MarkScope, Owner, ReconcileClaim, Reconciliation, SentMark, SettleStep, Shelf,
    close_after_aborted_mark, record_settled_observed,
};
use crate::client::Client;
use crate::clock::Clock;
use crate::composition::CallContext;
use crate::metrics::Metrics;
use crate::run_identity::{Parts, RunIdentity};
use crate::run_state::RunState;
use crate::runs::{ActiveEffects, ObservedEffectState, SendWindow};
use crate::sync::AtomicU64;
use crate::tasks::{BlockingPolicy, TaskOwner};

struct CountingWrites {
    ended: AtomicU64,
}

impl CountingWrites {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ended: AtomicU64::new(0),
        })
    }
}

impl crate::staging::AttemptWrites for CountingWrites {
    fn stage(
        &self,
        _: &str,
        _: u64,
        _: crate::staging::StagedWrite,
    ) -> Result<crate::staging::StagedKey, crate::staging::Unstaged> {
        unreachable!()
    }

    fn staged(
        &self,
        _: &str,
        _: u64,
        _: &str,
    ) -> Result<crate::staging::StagedKey, crate::staging::Unstaged> {
        unreachable!()
    }

    fn begin_effect(&self, id: &str, _: u64) -> Result<CrawlRequestRef, crate::staging::Unstaged> {
        Ok(CrawlRequestRef {
            id: id.to_owned(),
            url: "https://example.test".to_owned(),
            label: "default".to_owned(),
        })
    }

    fn end_effect(&self, _: &str, _: u64) {
        self.ended.fetch_add(1, Ordering::Relaxed);
    }

    fn holds(&self, _: &str, _: u64) -> bool {
        true
    }
}

/// A body of `entry` declared outside any attempt, nothing sent for it.
fn body(entry: i64) -> Body {
    let (client, _) = Client::new();
    Body {
        entry,
        request: None,
        key: format!("key-{entry}"),
        repeatable: false,
        activity: BodyActivity::Open,
        owner: Owner {
            client,
            attempt: None,
        },
    }
}

fn body_with_owner(entry: i64, key: &str, owner: Owner) -> Body {
    Body {
        entry,
        request: None,
        key: key.to_owned(),
        repeatable: false,
        activity: BodyActivity::Open,
        owner,
    }
}

fn entries(bodies: &[Body]) -> Vec<i64> {
    bodies.iter().map(|body| body.entry).collect()
}

/// A Run's end marks its running bodies and unlocks the book for the
/// journal's write: an `effect.close` arriving then waits rather than
/// double-judging, and the end takes only the bodies it marked, not one
/// declared meanwhile.
#[test]
fn a_late_close_leaves_a_body_being_judged_alone() {
    let active = ActiveEffects::default();
    let mut book = Book::new(active.clone());
    book.push_body(body(1));
    assert_eq!(active.count(), 1);

    let SettleStep::Judge(judging) = book.begin_settling() else {
        panic!("expected settling to claim body 1");
    };
    let late_close = book.begin_closing(1);
    book.push_body(body(2));
    assert_eq!(active.count(), 2);
    let cut = book.judged(&judging);
    assert_eq!(active.count(), 1);

    assert_eq!(judging, vec![1]);
    assert!(matches!(late_close, CloseClaim::Wait));
    assert_eq!(entries(&cut), vec![1]);
    assert_eq!(entries(&book.bodies), vec![2]);
}

#[test]
fn judging_and_judged_clear_answered_for_ending_run() {
    let mut book = Book::new(ActiveEffects::default());
    let (client, _handle) = Client::new();
    let owner = Owner {
        client,
        attempt: None,
    };
    book.record_answered("ns".to_owned(), "k1".to_owned(), owner.clone());
    assert!(!book.idle());

    assert_eq!(book.begin_settling(), SettleStep::Done);
    assert!(book.idle());

    book.record_answered("ns".to_owned(), "k2".to_owned(), owner);
    assert!(!book.idle());
    let cut = book.judged(&[]);
    assert!(cut.is_empty());
    assert!(book.idle());
}

/// Site 1 (`close` vs `settle_run` and concurrent `close`): when `close` wins
/// the race to claim a body, `settle_run` skips that body (waiting for the
/// in-flight close instead of writing a second judgement), a second `close`
/// waits, and once `close` finishes, no double judgement occurs. If a settle
/// future is dropped mid-write, `close` still leaves it to the next settle.
#[test]
fn close_and_settle_race_judges_each_body_at_most_once() {
    let mut book = Book::new(ActiveEffects::default());
    book.push_body(body(1));
    book.push_body(body(2));

    // Close wins body 1 while body 2 is still running.
    assert!(matches!(book.begin_closing(1), CloseClaim::Claimed(_)));
    // Second concurrent close on body 1 waits instead of double-judging.
    assert!(matches!(book.begin_closing(1), CloseClaim::Wait));
    // Settle claims ONLY body 2, never body 1.
    assert_eq!(book.begin_settling(), SettleStep::Judge(vec![2]));
    // Once body 2 finishes settling, settle still waits for body 1's close.
    let cut = book.judged(&[2]);
    assert_eq!(entries(&cut), vec![2]);
    assert_eq!(book.begin_settling(), SettleStep::Wait);

    // Finish closing body 1: now settle is done and a later close sees Absent.
    let closed = book.finish_closing(1);
    assert_eq!(closed.map(|b| b.entry), Some(1));
    assert!(matches!(book.begin_closing(1), CloseClaim::Absent));
    assert_eq!(book.begin_settling(), SettleStep::Done);

    // Dropped settle future marks active=false: close still leaves it alone,
    // and the next settle re-claims it.
    book.push_body(body(3));
    assert_eq!(book.begin_settling(), SettleStep::Judge(vec![3]));
    book.abandon_settling(&[3]);
    assert!(matches!(book.begin_closing(3), CloseClaim::AbandonedSettle));
    assert_eq!(book.begin_settling(), SettleStep::Judge(vec![3]));
    let cut = book.judged(&[3]);
    assert_eq!(entries(&cut), vec![3]);
}

/// A declaration for a key whose body is being judged (by `close` or
/// `settle_run`) must wait on `judged` even if the body's owner has died; it
/// must never drop a body out from under an in-flight journal write.
#[test]
fn declaring_key_while_body_is_being_judged_waits_even_if_owner_died() {
    let mut book = Book::new(ActiveEffects::default());
    let (client_a, handle_a) = Client::new();
    let owner_a = Owner {
        client: client_a,
        attempt: None,
    };
    let (client_b, _handle_b) = Client::new();
    let owner_b = Owner {
        client: client_b,
        attempt: None,
    };
    book.push_body(body_with_owner(1, "pay", owner_a));
    assert!(matches!(book.begin_closing(1), CloseClaim::Claimed(_)));
    // Owner A disconnects while close's journal write is in flight.
    drop(handle_a);

    assert!(matches!(
        book.try_reserve_key("", "pay", &owner_b),
        KeyReservation::Wait
    ));
    // Once close finishes, owner B can reserve the key and read the journal.
    assert!(book.finish_closing(1).is_some());
    assert!(matches!(
        book.try_reserve_key("", "pay", &owner_b),
        KeyReservation::Reserved {
            dropped_dead: None,
            ..
        }
    ));
}

/// Sites 2 & 5 (`marked_sent` and `begin_external_driver`): marking claims open
/// bodies by entry ID (surviving `swap_remove`), deduplicates concurrent marks
/// via `wait_for_others`, pauses `close`/`settle_run` until the synced write
/// completes, skips bodies already being judged, and reverts cleanly on abort.
#[test]
fn marking_sent_coordinates_concurrent_marks_close_settle_and_swap_remove() {
    let mut book = Book::new(ActiveEffects::default());
    let (client, _handle) = Client::new();
    let owner = Owner {
        client,
        attempt: None,
    };
    book.push_body(body_with_owner(1, "k1", owner.clone()));
    book.push_body(body_with_owner(2, "k2", owner.clone()));
    book.push_body(body_with_owner(3, "k3", owner.clone()));
    book.push_body(body_with_owner(4, "k4", owner));

    // Body 4 is already closing: marking must skip it.
    assert!(matches!(book.begin_closing(4), CloseClaim::Claimed(_)));

    let plan = book.begin_marking(MarkScope::Attempt(None));
    assert_eq!(plan.entries, vec![1, 2, 3]);
    assert!(!plan.wait_for_others);

    // Concurrent external driver sees nothing new to write, but must wait for
    // the in-flight synced mark before proceeding.
    let ext_plan = book.begin_marking(MarkScope::All);
    assert_eq!(ext_plan.entries, [] as [i64; 0]);
    assert!(ext_plan.wait_for_others);

    // Close and settle wait while body 1 is marking.
    assert!(matches!(book.begin_closing(1), CloseClaim::Wait));
    assert_eq!(book.begin_settling(), SettleStep::Wait);

    // Swap-remove body 4 (and body 5 added/closed) to shift indices in `bodies`.
    assert!(book.finish_closing(4).is_some());

    // Abort body 3 (simulating a failed mark) and finish bodies 1 & 2.
    let since = UNIX_EPOCH + Duration::from_secs(42);
    book.finish_marking(
        &[1, 2],
        &[
            (1, "page.click".to_owned(), since),
            (2, "page.click".to_owned(), since),
        ],
    );
    book.abort_marking(&[3]);

    // Bodies 1 & 2 are now Sent; body 3 is MarkingUncertain and can be claimed.
    let retry = book.begin_marking(MarkScope::All);
    assert_eq!(retry.entries, vec![3]);
    assert!(!retry.wait_for_others);
    book.finish_marking(&[3], &[(3, "page.lend".to_owned(), since)]);

    // Closing body 1 now carries its synced SentMark.
    let CloseClaim::Claimed(snapshot) = book.begin_closing(1) else {
        panic!("expected close to claim sent body 1");
    };
    assert_eq!(
        snapshot.sent,
        Some(SentMark {
            command: "page.click".to_owned(),
            since,
        })
    );
}

/// Site 3 & Site 4 (`reconcile` and `free_key`/`open`): declaring reservations
/// block only the same key (not other keys) and pause `reconcile` so it cannot
/// settle a freshly-inserted row; reconciling pauses `open` and immediately
/// rejects any entry still in `bodies`; both keep `book.idle() == false`.
#[test]
fn declaring_and_reconciling_coordinate_without_holding_book_lock() {
    let mut book = Book::new(ActiveEffects::default());
    let (client_a, _handle_a) = Client::new();
    let owner_a = Owner {
        client: client_a,
        attempt: None,
    };
    let (client_b, _handle_b) = Client::new();
    let owner_b = Owner {
        client: client_b,
        attempt: None,
    };

    let KeyReservation::Reserved {
        ticket: t1,
        dropped_dead: None,
    } = book.try_reserve_key("ns", "k1", &owner_a)
    else {
        panic!("expected k1 reservation");
    };
    assert!(!book.idle());

    // Same key waits; different key reserves concurrently!
    assert!(matches!(
        book.try_reserve_key("ns", "k1", &owner_b),
        KeyReservation::Wait
    ));
    let KeyReservation::Reserved {
        ticket: t2,
        dropped_dead: None,
    } = book.try_reserve_key("ns", "k2", &owner_b)
    else {
        panic!("expected distinct key k2 to reserve concurrently");
    };

    // Reconcile waits while any declaration is in flight.
    assert_eq!(book.begin_reconciling(99), ReconcileClaim::Wait);
    // Settle also waits while any declaration is in flight.
    assert_eq!(book.begin_settling(), SettleStep::Wait);

    // Release both declarations: idle again, reconcile can proceed.
    book.finish_declaring(t1);
    book.finish_declaring(t2);
    assert!(book.idle());

    let ReconcileClaim::Claimed(rt) = book.begin_reconciling(99) else {
        panic!("expected reconcile claim");
    };
    assert!(!book.idle());
    // Open waits while reconcile is in flight.
    assert!(matches!(
        book.try_reserve_key("ns", "k1", &owner_a),
        KeyReservation::Wait
    ));
    book.finish_reconciling(rt);
    assert!(book.idle());

    // Any entry in `bodies` (running, marking, closing, or settling) is
    // rejected immediately by reconcile as NotUncertain (`Running`).
    book.push_body(body(7));
    assert_eq!(book.begin_reconciling(7), ReconcileClaim::Running);
    assert!(matches!(book.begin_closing(7), CloseClaim::Claimed(_)));
    assert_eq!(book.begin_reconciling(7), ReconcileClaim::Running);
    assert!(book.finish_closing(7).is_some());
    assert!(matches!(
        book.begin_reconciling(7),
        ReconcileClaim::Claimed(_)
    ));
}

/// Site 2 vs Site 5 with distinct attempts: an attempt-scoped `marked_sent`
/// marks only its own attempt's body, while `begin_external_driver` (`All`)
/// marks remaining bodies and waits for the attempt's in-flight mark.
#[test]
fn external_driver_waits_for_attempt_scoped_in_flight_mark() {
    let writes: Arc<dyn crate::staging::AttemptWrites> = CountingWrites::new();
    let (client, _handle) = Client::new();
    let a1 = EffectAttempt {
        crawl_request_id: "req-1".to_owned(),
        lease_epoch: 1,
    };
    let a2 = EffectAttempt {
        crawl_request_id: "req-2".to_owned(),
        lease_epoch: 1,
    };
    let owner1 = Owner {
        client: client.clone(),
        attempt: Some(super::Attempt {
            writes: std::sync::Arc::clone(&writes),
            id: a1.clone(),
        }),
    };
    let owner2 = Owner {
        client,
        attempt: Some(super::Attempt {
            writes,
            id: a2.clone(),
        }),
    };

    let mut book = Book::new(ActiveEffects::default());
    book.push_body(body_with_owner(10, "k", owner1));
    book.push_body(body_with_owner(20, "k", owner2));

    let p1 = book.begin_marking(MarkScope::Attempt(Some(&a1)));
    assert_eq!(p1.entries, vec![10]);
    assert!(!p1.wait_for_others);

    // External driver claims body 20 AND sees body 10 is already marking.
    let ext = book.begin_marking(MarkScope::All);
    assert_eq!(ext.entries, vec![20]);
    assert!(ext.wait_for_others);

    // Attempt 2's own mark waits for external driver's mark on body 20.
    let p2 = book.begin_marking(MarkScope::Attempt(Some(&a2)));
    assert_eq!(p2.entries, [] as [i64; 0]);
    assert!(p2.wait_for_others);
}

/// Compile-time proof that every async Effect entry point's future is `Send`,
/// ensuring neither `Effects.shelves` nor `Shelf.book` (sync `Mutex`) is ever
/// held across `.await` at any of the five journal-write sites or `settle_run`.
#[test]
fn effect_async_operations_are_send() {
    fn assert_send<F: Future + Send>(_: F) {}

    #[expect(
        clippy::too_many_arguments,
        reason = "compile-time Send proof across all async Effect entry points"
    )]
    fn check<'a>(
        effects: &'a Effects,
        shelf: &'a Arc<Shelf>,
        run: &'a RunIdentity,
        state: &'a RunState,
        open: EffectOpenParams,
        close: EffectCloseParams,
        owner: &'a Owner,
        context: &'a CallContext,
    ) {
        assert_send(effects.open(open, context));
        assert_send(effects.close(close, context));
        assert_send(effects.marked_sent((run, state), None, "page.click"));
        assert_send(effects.settle_run((run, state), None));
        assert_send(effects.reconcile((run, state), "1", Reconciliation::Happened, context));
        assert_send(SendWindow::begin_external_driver(
            effects,
            run,
            state,
            "page.lend",
        ));
        assert_send(shelf.free_key(run, "", "k", owner, context.cancelled()));
        assert_send(shelf.mark_unsent((run, state), MarkScope::All, "page.lend"));
    }

    let _ = check as fn(_, _, _, _, _, _, _, _);
}

/// Site 4 async wait test: `Shelf::free_key` waits on `judged` (never holding
/// the book lock) when a key's body is being judged — even if that body's owner
/// has disconnected — wakes immediately on `judged.notify_waiters()`, lets
/// distinct keys reserve concurrently, wakes a second waiter on
/// `DeclaringGuard::drop`, and respects call cancellation.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "tests run on the test Clock (ADR 0059)"
)]
fn free_key_waits_on_judged_without_holding_book_lock_and_respects_cancel() {
    goodfetch_test_support::runtime().block_on(async {
        let task_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let (identity, _stop) = RunIdentity::new(Parts {
            id: RunId::parse("effect-free-key").unwrap(),
            folder: "runs/effect-free-key".into(),
            clock: Clock::paused(UNIX_EPOCH),
            settings: None,
            recipe_run: false,
            recipe: None,
            strict_replay: false,
            metrics: Metrics::new(&opentelemetry::global::meter("effect-tests")),
            span: tracing::Span::none(),
            owner: Arc::clone(&task_owner),
        });
        let shelf = Arc::new(Shelf::new(
            ActiveEffects::default(),
            task_owner.state_owner(),
        ));

        let (client_a, handle_a) = Client::new();
        let owner_a = Owner {
            client: client_a,
            attempt: None,
        };
        let (client_b, _handle_b) = Client::new();
        let owner_b = Owner {
            client: client_b,
            attempt: None,
        };
        let (client_c, _handle_c) = Client::new();
        let owner_c = Owner {
            client: client_c,
            attempt: None,
        };

        // Put body 1 into `Closing` and drop owner A to simulate an in-flight
        // `effect.close` whose owner disconnected mid-write.
        {
            let mut book = shelf.book.lock();
            book.push_body(body_with_owner(1, "pay", owner_a));
            assert!(matches!(book.begin_closing(1), CloseClaim::Claimed(_)));
        }
        drop(handle_a);

        let wait_b = shelf.free_key(&identity, "", "pay", &owner_b, std::future::pending());
        tokio::pin!(wait_b);
        tokio::select! {
            biased;
            res = &mut wait_b => panic!("expected free_key to wait while closing (ok={})", res.is_ok()),
            () = tokio::task::yield_now() => {}
        }
        // Book lock must be free while `free_key` awaits `judged`.
        assert!(shelf.book.try_lock().is_some());

        // Finishing the close notifies `judged` and immediately wakes `wait_b`.
        assert!(shelf.book.lock().finish_closing(1).is_some());
        shelf.judged.notify_waiters();
        let guard_b = tokio::select! {
            biased;
            res = &mut wait_b => res.expect("owner B should reserve key after close finishes"),
            () = tokio::task::yield_now() => panic!("free_key did not wake on judged.notify_waiters"),
        };
        assert!(!shelf.book.lock().idle());

        // A distinct key reserves immediately while `pay` is declaring.
        let guard_ship = tokio::select! {
            biased;
            res = shelf.free_key(&identity, "", "ship", &owner_c, std::future::pending()) => {
                res.expect("distinct key must reserve concurrently")
            }
            () = tokio::task::yield_now() => panic!("distinct key unexpectedly waited"),
        };
        drop(guard_ship);

        // Same key waits on `guard_b` and wakes immediately when `guard_b` drops.
        let wait_c = shelf.free_key(&identity, "", "pay", &owner_c, std::future::pending());
        tokio::pin!(wait_c);
        tokio::select! {
            biased;
            res = &mut wait_c => panic!("expected owner C to wait on active declaration (ok={})", res.is_ok()),
            () = tokio::task::yield_now() => {}
        }
        assert!(shelf.book.try_lock().is_some());
        drop(guard_b);
        let guard_c = tokio::select! {
            biased;
            res = &mut wait_c => res.expect("owner C should reserve after guard_b dropped"),
            () = tokio::task::yield_now() => panic!("free_key did not wake when DeclaringGuard dropped"),
        };

        // Cancellation while waiting on `judged` returns `CALL_CANCELLED`.
        let cancel = CancellationToken::new();
        let wait_cancel = shelf.free_key(&identity, "", "pay", &owner_b, cancel.cancelled());
        tokio::pin!(wait_cancel);
        tokio::select! {
            biased;
            res = &mut wait_cancel => panic!("expected cancelled waiter to stay pending (ok={})", res.is_ok()),
            () = tokio::task::yield_now() => {}
        }
        cancel.cancel();
        let err = tokio::select! {
            biased;
            res = &mut wait_cancel => res.err().expect("cancelled free_key must return Err"),
            () = tokio::task::yield_now() => panic!("free_key did not wake on cancellation"),
        };
        assert_eq!(err.code(), CALL_CANCELLED.name);

        drop(guard_c);
        assert!(shelf.book.lock().idle());
    });
}

fn memory_journal() -> rusqlite::Connection {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    connection
}

/// Regression test: an idle `Shelf` whose `Arc` is still held by a concurrent
/// caller must not be evicted by another Run's `Effects::shelf` call.
#[test]
fn shelf_is_not_evicted_while_another_caller_holds_an_arc() {
    let effects = Effects::default();
    let run_1 = RunId::parse("run-1").unwrap();
    let run_2 = RunId::parse("run-2").unwrap();
    let shelf_1 = effects.shelf(&run_1, None);

    // Another Run triggers `shelves.retain` while `shelf_1` is still idle
    // (before T1 locks `shelf_1.book`).
    let _shelf_2 = effects.shelf(&run_2, None);

    let looked_up = effects
        .shelf_of(&run_1)
        .expect("live Arc<Shelf> must not be evicted");
    assert!(Arc::ptr_eq(&shelf_1, &looked_up));
}

/// Regression test: once every caller drops its `Arc<Shelf>`, an idle `Shelf`
/// is reclaimed by the next `Effects::shelf` call.
#[test]
fn idle_shelf_is_reclaimed_after_all_callers_drop_their_arcs() {
    let effects = Effects::default();
    let run_1 = RunId::parse("run-1").unwrap();
    let run_2 = RunId::parse("run-2").unwrap();
    drop(effects.shelf(&run_1, None));

    let _shelf_2 = effects.shelf(&run_2, None);

    assert!(effects.shelf_of(&run_1).is_none());
}

fn book_with_abandoned_settle(
    key: &str,
    client: Client,
) -> (ActiveEffects, Book, Owner, Arc<CountingWrites>) {
    let writes = CountingWrites::new();
    let writes_dyn: Arc<dyn crate::staging::AttemptWrites> = Arc::clone(&writes) as _;
    let owner = Owner {
        client,
        attempt: Some(Attempt {
            writes: writes_dyn,
            id: EffectAttempt {
                crawl_request_id: "req-1".to_owned(),
                lease_epoch: 1,
            },
        }),
    };
    let active = ActiveEffects::default();
    let mut book = Book::new(active.clone());
    book.push_body(Body {
        entry: 1,
        request: Some(CrawlRequestRef {
            id: "req-1".to_owned(),
            url: "https://example.test".to_owned(),
            label: "default".to_owned(),
        }),
        key: key.to_owned(),
        repeatable: false,
        activity: BodyActivity::Open,
        owner: owner.clone(),
    });
    assert_eq!(book.begin_settling(), SettleStep::Judge(vec![1]));
    book.abandon_settling(&[1]);
    (active, book, owner, writes)
}

/// Regression test: when a `settle_run` future is dropped mid-write
/// (`BodyActivity::Settling { active: false }`), a subsequent `open` by another
/// owner drops the abandoned body (decrementing `ActiveEffects` and ending its
/// attempt effect) and reserves `declaring` instead of hanging forever.
#[test]
fn abandoned_settle_releases_body_for_another_owner_on_next_open() {
    let (client_a, _handle_a) = Client::new();
    let (active, mut book, _owner_a, writes) = book_with_abandoned_settle("pay", client_a);
    let (client_b, _handle_b) = Client::new();
    let owner_b = Owner {
        client: client_b,
        attempt: None,
    };

    let reservation = book.try_reserve_key("req-1", "pay", &owner_b);

    let KeyReservation::Reserved {
        dropped_dead: Some(gone),
        ..
    } = reservation
    else {
        panic!("expected abandoned settle body to be released and key reserved");
    };
    assert!(!book.has_live_body());
    assert_eq!(active.count(), 0);
    gone.end_effect();
    assert_eq!(writes.ended.load(Ordering::Relaxed), 1);
}

/// Regression test: when a `settle_run` future is dropped mid-write
/// (`BodyActivity::Settling { active: false }`), a same-owner retry on the key
/// also releases the abandoned body and reserves cleanly instead of returning
/// `Reused` or hanging.
#[test]
fn abandoned_settle_releases_body_for_same_owner_on_retry() {
    let (client_a, _handle_a) = Client::new();
    let (active, mut book, owner_a, writes) = book_with_abandoned_settle("pay", client_a);

    let reservation = book.try_reserve_key("req-1", "pay", &owner_a);

    let KeyReservation::Reserved {
        dropped_dead: Some(gone),
        ..
    } = reservation
    else {
        panic!("expected same-owner retry to release abandoned settle body and reserve key");
    };
    assert!(!book.has_live_body());
    assert_eq!(active.count(), 0);
    gone.end_effect();
    assert_eq!(writes.ended.load(Ordering::Relaxed), 1);
}

/// Regression test: if `mark_sent` commits `state = 'sent'` in SQLite and its
/// caller future is dropped (`MarkingGuard::drop` -> `MarkingUncertain`), a
/// subsequent `close(Threw)` reconciles against SQLite and transitions the row
/// to `uncertain` with the committed `(first_command, since)` instead of
/// deleting the committed `sent` row.
#[test]
fn aborted_marking_keeps_committed_sent_row_on_close_fail() {
    let connection = memory_journal();
    let Declared::Perform { entry, .. } =
        declare(&connection, None, "charge", false, &[7_u8; SECRET_BYTES]).unwrap()
    else {
        panic!("expected Perform");
    };

    let mut book = Book::new(ActiveEffects::default());
    book.push_body(Body {
        entry,
        request: None,
        key: "charge".to_owned(),
        repeatable: false,
        activity: BodyActivity::Open,
        owner: Owner {
            client: Client::new().0,
            attempt: None,
        },
    });

    let plan = book.begin_marking(MarkScope::All);
    assert_eq!(plan.entries, vec![entry]);
    let t1 = UNIX_EPOCH + Duration::from_secs(100);
    let _ = mark_sent(&connection, &plan.entries, "page.click", t1).unwrap();
    // Simulate future dropped after SQLite committed: MarkingGuard::drop runs.
    book.abort_marking(&plan.entries);

    let CloseClaim::Claimed(snapshot) = book.begin_closing(entry) else {
        panic!("expected close to claim MarkingUncertain body");
    };
    assert!(snapshot.marking_uncertain);

    let (judged, observed) = close_after_aborted_mark(
        &connection,
        &CloseReconcileInput {
            number: entry,
            entry: entry.to_string(),
            body: snapshot,
            event: EffectEvent::Fail,
            masked_output: None,
            performed_at: UNIX_EPOCH + Duration::from_secs(105),
            oversized: None,
            limit: 65_536,
        },
    )
    .unwrap();
    let Ok(EffectClosed::Uncertain { effect, cause }) = judged else {
        panic!("committed sent row must become Uncertain on Fail, never Dropped");
    };
    assert_eq!(cause, None);
    assert_eq!(effect.first_command.as_deref(), Some("page.click"));
    assert_eq!(effect.since, t1);
    assert_eq!(effect.reason, "failed_after_send");
    assert_eq!(
        observed.map(|o| (o.state, o.sent)),
        Some((ObservedEffectState::Uncertain, true))
    );
    // Row must still exist in SQLite as `uncertain`.
    assert!(
        journal_row(&connection, entry)
            .unwrap()
            .and_then(|row| row.closed().unwrap())
            .is_some()
    );
}

/// Regression test: if `mark_sent` is aborted before committing (`state = 'open'`
/// in SQLite), a subsequent `close(Fail)` reconciles against SQLite and drops
/// the uncommitted row cleanly as `Dropped { sent: false }`.
#[test]
fn aborted_marking_drops_uncommitted_open_row_on_close_fail() {
    let connection = memory_journal();
    let Declared::Perform { entry, .. } = declare(
        &connection,
        None,
        "charge-open",
        false,
        &[8_u8; SECRET_BYTES],
    )
    .unwrap() else {
        panic!("expected Perform");
    };

    let mut book = Book::new(ActiveEffects::default());
    book.push_body(Body {
        entry,
        request: None,
        key: "charge-open".to_owned(),
        repeatable: false,
        activity: BodyActivity::Open,
        owner: Owner {
            client: Client::new().0,
            attempt: None,
        },
    });

    let plan = book.begin_marking(MarkScope::All);
    // Do NOT call `mark_sent`: simulates failure/drop before commit.
    book.abort_marking(&plan.entries);

    let CloseClaim::Claimed(snapshot) = book.begin_closing(entry) else {
        panic!("expected close to claim MarkingUncertain body");
    };
    assert!(snapshot.marking_uncertain);

    let (judged, observed) = close_after_aborted_mark(
        &connection,
        &CloseReconcileInput {
            number: entry,
            entry: entry.to_string(),
            body: snapshot,
            event: EffectEvent::Fail,
            masked_output: None,
            performed_at: UNIX_EPOCH + Duration::from_secs(105),
            oversized: None,
            limit: 65_536,
        },
    )
    .unwrap();
    assert_eq!(judged.unwrap(), EffectClosed::Dropped { sent: false });
    assert_eq!(
        observed.map(|o| (o.state, o.sent)),
        Some((ObservedEffectState::NotPerformed, false))
    );
    assert!(journal_row(&connection, entry).unwrap().is_none());
}

fn journal_with_aborted_sent_mark(
    key: &str,
    command: &str,
    since: std::time::SystemTime,
) -> (rusqlite::Connection, i64, Book) {
    let connection = memory_journal();
    let Declared::Perform { entry, .. } =
        declare(&connection, None, key, false, &[9_u8; SECRET_BYTES]).unwrap()
    else {
        panic!("expected Perform");
    };
    let mut book = Book::new(ActiveEffects::default());
    book.recorded = Some(Vec::new());
    book.push_body(body(entry));
    let plan = book.begin_marking(MarkScope::All);
    let _ = mark_sent(&connection, &plan.entries, command, since).unwrap();
    book.abort_marking(&plan.entries);
    (connection, entry, book)
}

/// Regression test: after a cancel-after-commit `mark_sent`, a subsequent
/// `mark_unsent` adopts the earlier persisted `(first_command, since)` from
/// SQLite rather than overwriting memory with the new command.
#[test]
fn aborted_marking_retry_adopts_persisted_sent_mark() {
    let t1 = UNIX_EPOCH + Duration::from_secs(200);
    let (connection, entry, mut book) = journal_with_aborted_sent_mark("k-retry", "page.click", t1);

    let retry = book.begin_marking(MarkScope::All);
    let t2 = UNIX_EPOCH + Duration::from_secs(250);
    let persisted = mark_sent(&connection, &retry.entries, "page.lend", t2).unwrap();
    book.finish_marking(&retry.entries, &persisted);

    assert_eq!(retry.entries, vec![entry]);
    assert_eq!(persisted, vec![(entry, "page.click".to_owned(), t1)]);
    let CloseClaim::Claimed(snapshot) = book.begin_closing(entry) else {
        panic!("expected close to claim entry");
    };
    assert!(!snapshot.marking_uncertain);
    assert_eq!(
        snapshot.sent,
        Some(SentMark {
            command: "page.click".to_owned(),
            since: t1,
        })
    );
}

/// Regression test: settling a body left in `MarkingUncertain` whose `sent`
/// mark committed in SQLite records `ObservedEffectState::Uncertain` with
/// `sent: true`.
#[test]
fn settle_reports_uncertain_sent_after_aborted_marking_committed() {
    let t1 = UNIX_EPOCH + Duration::from_secs(200);
    let (connection, entry, mut book) =
        journal_with_aborted_sent_mark("k-settle", "page.click", t1);

    let step = book.begin_settling();
    let settled = interrupted(&connection, &[entry]).unwrap();
    let cut = book.judged(&[entry]);
    record_settled_observed(&mut book, &cut[0], settled[0].1);

    assert_eq!(step, SettleStep::Judge(vec![entry]));
    assert_eq!(settled, vec![(entry, true)]);
    assert_eq!(cut.len(), 1);
    let recorded = book.recorded.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].state, ObservedEffectState::Uncertain);
    assert!(recorded[0].sent);
}

/// Regression test: if a first `settle_run` commits `interrupted` (turning
/// SQLite `'sent'` into `'uncertain'`) and is dropped mid-`.await`, the retry
/// `settle_run` still reports `ObservedEffectState::Uncertain` with
/// `sent: true` rather than downgrading the already-`uncertain` row to
/// `NotPerformed`.
#[test]
fn abandoned_settle_retry_reports_uncertain_row_as_sent() {
    let t1 = UNIX_EPOCH + Duration::from_secs(200);
    let (connection, entry, mut book) =
        journal_with_aborted_sent_mark("k-abandoned-settle", "page.click", t1);
    assert_eq!(book.begin_settling(), SettleStep::Judge(vec![entry]));
    let _ = interrupted(&connection, &[entry]).unwrap();
    book.abandon_settling(&[entry]);

    let step = book.begin_settling();
    let settled = interrupted(&connection, &[entry]).unwrap();
    let cut = book.judged(&[entry]);
    record_settled_observed(&mut book, &cut[0], settled[0].1);

    assert_eq!(step, SettleStep::Judge(vec![entry]));
    assert_eq!(settled, vec![(entry, true)]);
    assert_eq!(cut.len(), 1);
    let recorded = book.recorded.unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].state, ObservedEffectState::Uncertain);
    assert!(recorded[0].sent);
}
