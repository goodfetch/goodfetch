//! Unit tests for `Book`'s in-flight marks and `Shelf`'s lock-free waits
//! across all five journal-write sites (`close`, `marked_sent`,
//! `begin_external_driver`, `reconcile`, and `free_key`/`open`) plus
//! `settle_run`, proving STYLE.md's "Never hold a lock across `.await`" rule
//! keeps the book and the Effect journal in step under races.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_protocol::connection::CALL_CANCELLED;
use goodfetch_protocol::effect::{EffectAttempt, EffectCloseParams, EffectOpenParams};
use goodfetch_protocol::run::{CrawlRequestRef, RunId};
use tokio_util::sync::CancellationToken;

use super::{
    Body, BodyActivity, Book, CloseClaim, Effects, KeyReservation, MarkScope, Owner,
    ReconcileClaim, Reconciliation, SentMark, SettleStep, Shelf,
};
use crate::client::Client;
use crate::clock::Clock;
use crate::composition::CallContext;
use crate::metrics::Metrics;
use crate::run_identity::{Parts, RunIdentity};
use crate::run_state::RunState;
use crate::runs::{ActiveEffects, SendWindow};
use crate::tasks::{BlockingPolicy, TaskOwner};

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
    book.finish_marking(&[1, 2], "page.click", since);
    book.abort_marking(&[3]);

    // Bodies 1 & 2 are now Sent; body 3 reverted to Open and can be claimed.
    let retry = book.begin_marking(MarkScope::All);
    assert_eq!(retry.entries, vec![3]);
    assert!(!retry.wait_for_others);
    book.finish_marking(&[3], "page.lend", since);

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
    struct FakeWrites;
    impl crate::staging::AttemptWrites for FakeWrites {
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
        fn begin_effect(
            &self,
            id: &str,
            _: u64,
        ) -> Result<CrawlRequestRef, crate::staging::Unstaged> {
            Ok(CrawlRequestRef {
                id: id.to_owned(),
                url: "https://example.test".to_owned(),
                label: "default".to_owned(),
            })
        }
        fn end_effect(&self, _: &str, _: u64) {}
        fn holds(&self, _: &str, _: u64) -> bool {
            true
        }
    }

    let writes: std::sync::Arc<dyn crate::staging::AttemptWrites> = std::sync::Arc::new(FakeWrites);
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
