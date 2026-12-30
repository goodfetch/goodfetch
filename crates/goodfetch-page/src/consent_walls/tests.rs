#![expect(
    clippy::disallowed_methods,
    reason = "the waits run on the Clock's test version (ADR 0059)"
)]

use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::json;

use super::{Approval, ConsentAcceptedItems, ConsentAcceptedState, VerdictWait, Wall, Walls};

/// `consent.domains` covers a document by its registrable domain (ADR
/// 0004), a subdomain included, and `*` covers every one; another domain,
/// a lookalike among them, is not covered.
#[rstest]
#[case::the_domain(json!(["news.example"]), "https://news.example/a", Some("news.example"))]
#[case::a_subdomain(json!(["news.example"]), "https://www.news.example/a", Some("news.example"))]
#[case::written_in_capitals(json!(["News.Example."]), "https://news.example/", Some("news.example"))]
#[case::an_international_name(json!(["Bücher.de"]), "https://bücher.de/a", Some("xn--bcher-kva.de"))]
#[case::in_punycode(json!(["xn--bcher-kva.de"]), "https://bücher.de/a", Some("xn--bcher-kva.de"))]
#[case::every_domain(json!(["*"]), "https://shop.example/", Some("shop.example"))]
#[case::another_domain(json!(["news.example"]), "https://shop.example/", None)]
#[case::a_lookalike(json!(["news.example"]), "https://news.example.evil.test/", None)]
fn consent_domains_cover_a_document_by_its_registrable_domain(
    #[case] domains: serde_json::Value,
    #[case] url: &str,
    #[case] covered: Option<&str>,
) {
    let approval = Approval::of(&domains, SettingsLayer::UserConfiguration)
        .expect("a list with a domain approves it");
    assert_eq!(approval.covers(url).as_deref(), covered);
}

/// An empty `consent.domains`, the default, approves nothing.
#[test]
fn an_empty_list_approves_nothing() {
    assert_eq!(Approval::of(&json!([]), SettingsLayer::Default), None);
}

/// What a call waiting on the runner's first pass sees when `steps` run on
/// the walls 2 s into its wait: the typed [`VerdictWait`] outcome, and how
/// long it waited, of a 30 s limit.
fn waited(detected: bool, steps: fn(&Walls)) -> (VerdictWait, Duration) {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.navigated("loader-1");
        if detected {
            walls.detected_for("loader-1");
        }
        let started = clock.now();
        let (seen, ()) = tokio::join!(
            async {
                let ended = walls
                    .verdict_until(None, clock.now() + Duration::from_secs(30), clock)
                    .await;
                (ended, clock.now() - started)
            },
            async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                steps(&walls);
            }
        );
        seen
    })
}

/// A call waits on the runner's first pass only once it found a prompt, and
/// then until the pass ends or the document goes, within its limit.
#[rstest]
#[case::nothing_detected(false, |_: &Walls| {}, (VerdictWait::Settled, Duration::ZERO))]
#[case::the_pass_settles(true, |walls: &Walls| walls.settled_for("loader-1"), (VerdictWait::Settled, Duration::from_secs(2)))]
#[case::the_document_goes(true, |walls: &Walls| walls.new_document(), (VerdictWait::Retired, Duration::from_secs(2)))]
#[case::a_different_loader_commits(true, |walls: &Walls| walls.navigated("loader-2"), (VerdictWait::Retired, Duration::from_secs(2)))]
#[case::the_page_closes(true, |walls: &Walls| walls.close(), (VerdictWait::Retired, Duration::from_secs(2)))]
#[case::the_pass_never_ends(true, |_: &Walls| {}, (VerdictWait::TimedOut, Duration::from_secs(30)))]
fn a_call_waits_on_the_first_pass_only_once_it_found_a_prompt(
    #[case] detected: bool,
    #[case] steps: fn(&Walls),
    #[case] seen: (VerdictWait, Duration),
) {
    assert_eq!(waited(detected, steps), seen);
}

/// A pass that ended stays ended: a later detection does not make a call
/// wait again on the same document.
#[test]
fn a_settled_pass_is_never_pending_again() {
    let walls = Walls::default();

    walls.navigated("loader-1");
    walls.settled_for("loader-1");
    walls.detected_for("loader-1");

    assert!(!walls.pending());
}

/// A late or duplicate `navigated` event for the same loader does not clear
/// a pending first pass or wake `verdict()` before `settled_for` arrives
/// (#4553, race 2).
#[test]
fn late_navigated_for_same_loader_keeps_detected_pass_pending() {
    let (ended, elapsed, wall) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        // `pageCheck` reports detection on `loader-2` before `consent::listen`
        // processes `ConsentEvent::Navigated("loader-2")`.
        walls.navigated("loader-1");
        walls.settled_for("loader-1");
        walls.detected_for("loader-2");
        assert!(walls.pending());

        let started = clock.now();
        let ((ended, elapsed), ()) = tokio::join!(
            async {
                let ended = walls
                    .verdict_until(None, clock.now() + Duration::from_secs(30), clock)
                    .await;
                (ended, clock.now() - started)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.navigated("loader-2");
                assert!(
                    walls.pending(),
                    "same-loader navigated must not clear pending pass"
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
                walls.put(Wall {
                    loader: "loader-2".to_owned(),
                    rule: "consent-wall-covers",
                });
                walls.settled_for("loader-2");
            }
        );
        (ended, elapsed, walls.take())
    });

    assert_eq!(ended, VerdictWait::Settled);
    assert_eq!(elapsed, Duration::from_secs(3));
    assert_eq!(
        wall,
        Some(Wall {
            loader: "loader-2".to_owned(),
            rule: "consent-wall-covers",
        })
    );
}

/// Late `detected_for`, `settled_for`, and `put` calls naming a superseded
/// loader are ignored once a newer loader committed.
#[test]
fn stale_loader_updates_are_ignored_after_navigation() {
    let walls = Walls::default();
    walls.navigated("loader-1");
    walls.navigated("loader-2");

    walls.detected_for("loader-1");
    assert!(!walls.pending());

    walls.detected_for("loader-2");
    walls.settled_for("loader-1");
    assert!(walls.pending());

    walls.put(Wall {
        loader: "loader-1".to_owned(),
        rule: "consent-wall-covers",
    });
    assert_eq!(walls.take(), None);
}

/// `put_ask` accepts walls for the active loader and ignores walls naming a
/// superseded loader.
#[test]
fn put_ask_rejects_superseded_loader_and_accepts_current_loader() {
    let walls = Walls::default();
    walls.navigated("loader-1");
    walls.navigated("loader-2");

    walls.put_ask(
        Wall {
            loader: "loader-1".to_owned(),
            rule: "consent-wall-covers",
        },
        "stale.test".to_owned(),
    );
    assert_eq!(walls.take_ask(), None);
    assert_eq!(walls.take(), None);

    walls.put_ask(
        Wall {
            loader: "loader-2".to_owned(),
            rule: "consent-wall-covers",
        },
        "live.test".to_owned(),
    );
    assert_eq!(
        walls.take_ask(),
        Some((
            "live.test".to_owned(),
            Some(Wall {
                loader: "loader-2".to_owned(),
                rule: "consent-wall-covers",
            })
        ))
    );
}

/// `wait_started` returns immediately when no runner is attached.
#[test]
fn wait_started_returns_immediately_without_an_active_runner() {
    let ready = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls
            .wait_started("loader-0", Duration::from_secs(30), clock)
            .await
    });

    assert!(ready);
}

/// When a runner is attached, `wait_started` blocks across both delayed
/// `navigated` and delayed `runner_started` until `START` finishes for the
/// named loader.
#[test]
fn wait_started_blocks_until_runner_started_for_the_same_loader() {
    let (ready, elapsed) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.attach_runner();

        let started = clock.now();
        let (seen, ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-1", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - started)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.navigated("loader-1");
                tokio::time::sleep(Duration::from_secs(2)).await;
                walls.runner_started("loader-1");
            }
        );
        seen
    });

    assert!(ready);
    assert_eq!(elapsed, Duration::from_secs(3));
}

/// When a newer loader supersedes the waited-for loader, `wait_started` wakes
/// immediately, and a late `runner_started` for the superseded loader does not
/// mark the newer loader as started.
#[test]
fn wait_started_wakes_when_superseded_and_ignores_stale_runner_started() {
    let (superseded, elapsed_sup, newer_timed_out, elapsed_timeout) =
        goodfetch_test_support::runtime().block_on(async {
            let clock = Clock::paused(SystemTime::UNIX_EPOCH);
            let walls = Walls::default();
            walls.attach_runner();
            walls.navigated("loader-1");

            let t0 = clock.now();
            let ((superseded, elapsed_sup), ()) = tokio::join!(
                async {
                    let ready = walls
                        .wait_started("loader-1", Duration::from_secs(30), clock)
                        .await;
                    (ready, clock.now() - t0)
                },
                async {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    walls.navigated("loader-2");
                    walls.runner_started("loader-1");
                }
            );

            let t1 = clock.now();
            let newer_ready = walls
                .wait_started("loader-2", Duration::from_secs(2), clock)
                .await;
            (superseded, elapsed_sup, !newer_ready, clock.now() - t1)
        });

    assert!(superseded);
    assert_eq!(elapsed_sup, Duration::from_secs(1));
    assert!(newer_timed_out);
    assert_eq!(elapsed_timeout, Duration::from_secs(2));
}

/// Spare-page release (`new_document`) clears document state while keeping the
/// live runner attached so the next request still waits for its fresh loader
/// until `close()` detaches the runner.
#[test]
fn wait_started_keeps_runner_attached_after_spare_release_until_close() {
    let (closed_wake, elapsed_close) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.attach_runner();
        walls.navigated("loader-1");
        walls.new_document();

        let started = clock.now();
        let (seen, ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-2", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - started)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.close();
            }
        );
        seen
    });

    assert!(closed_wake);
    assert_eq!(elapsed_close, Duration::from_secs(1));
}

/// Dropping a guard that calls `Walls::close` while unwinding past an
/// interrupted `Walls` mutex must not abort the process (ADR 0148) and must
/// still notify waiters parked on `changed`.
#[test]
fn close_on_drop_does_not_abort_past_interrupted_lock_and_wakes_waiter() {
    struct CloseGuard(Walls);
    impl Drop for CloseGuard {
        fn drop(&mut self) {
            self.0.close();
        }
    }

    goodfetch_test_support::runtime().block_on(async {
        let walls = Walls::default();
        let notified = walls.0.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let guard_walls = walls.clone();
        let poison_walls = walls.clone();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = CloseGuard(guard_walls);
            let mut page = poison_walls.0.page.lock();
            page.runner_active = true;
            panic!("interrupted while CloseGuard is in scope");
        }));
        assert!(caught.is_err());

        let woken = tokio::time::timeout(Duration::from_millis(50), notified).await;
        assert!(
            woken.is_ok(),
            "Walls::close on unwind must still notify waiters even when lock_on_drop returns None"
        );
    });
}

/// Dropping a guard that calls `Walls::runner_started` while unwinding past an
/// interrupted `Walls` mutex must not abort the process (ADR 0148) and must
/// still notify waiters parked on `changed`.
#[test]
fn runner_started_on_drop_does_not_abort_past_interrupted_lock_and_wakes_waiter() {
    struct StartedDropGuard(Walls, &'static str);
    impl Drop for StartedDropGuard {
        fn drop(&mut self) {
            self.0.runner_started(self.1);
        }
    }

    goodfetch_test_support::runtime().block_on(async {
        let walls = Walls::default();
        let notified = walls.0.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let guard_walls = walls.clone();
        let poison_walls = walls.clone();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = StartedDropGuard(guard_walls, "loader-1");
            let mut page = poison_walls.0.page.lock();
            page.loader = Some("loader-1".to_owned());
            panic!("interrupted while StartedDropGuard is in scope");
        }));
        assert!(caught.is_err());

        let woken = tokio::time::timeout(Duration::from_millis(50), notified).await;
        assert!(
            woken.is_ok(),
            "Walls::runner_started on unwind must still notify waiters even when lock_on_drop returns None"
        );
    });
}

/// Releasing a page into the spare pool (`new_document`) moves the active
/// loader into `past_loaders` so an in-flight `wait_started` for that loader
/// unblocks immediately instead of stalling for the full deadline.
#[test]
fn new_document_unblocks_in_flight_wait_started_immediately() {
    let (ready, elapsed) = goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.attach_runner();
        walls.navigated("loader-1");

        let started = clock.now();
        let (seen, ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-1", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - started)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.new_document();
            }
        );
        seen
    });

    assert!(ready);
    assert_eq!(elapsed, Duration::from_secs(1));
}

/// After `new_document` releases the current document, late `detected_for`,
/// `put`, and `put_ask` calls naming that prior loader are all rejected while
/// fresh documents still work.
#[test]
fn stale_loader_updates_are_rejected_after_new_document() {
    let walls = Walls::default();
    walls.navigated("loader-1");
    walls.new_document();

    walls.detected_for("loader-1");
    assert!(!walls.pending());

    walls.put(Wall {
        loader: "loader-1".to_owned(),
        rule: "consent-wall-covers",
    });
    assert_eq!(walls.take(), None);

    walls.put_ask(
        Wall {
            loader: "loader-1".to_owned(),
            rule: "consent-wall-covers",
        },
        "example.test".to_owned(),
    );
    assert_eq!(walls.take_ask(), None);
    assert_eq!(walls.take(), None);
}

/// After `close` ends a page permanently, late `detected_for`, `put`, and
/// `put_ask` calls naming its prior loader are all rejected.
#[test]
fn stale_loader_updates_are_rejected_after_close() {
    let walls = Walls::default();
    walls.navigated("loader-1");
    walls.close();

    walls.detected_for("loader-1");
    assert!(!walls.pending());

    walls.put(Wall {
        loader: "loader-1".to_owned(),
        rule: "consent-wall-covers",
    });
    assert_eq!(walls.take(), None);

    walls.put_ask(
        Wall {
            loader: "loader-1".to_owned(),
            rule: "consent-wall-covers",
        },
        "example.test".to_owned(),
    );
    assert_eq!(walls.take_ask(), None);
    assert_eq!(walls.take(), None);
}

/// Marking a previously verified domain unconfirmed on a later wall timeout
/// clears stale `verified_domains` so a restart cannot treat wall #2 as
/// confirmed (#4785).
#[test]
fn mark_scope_unconfirmed_clears_stale_verified_domain_and_stays_unconfirmed() {
    let mut state = ConsentAcceptedState::default();
    let mut items = ConsentAcceptedItems::default();
    items.cookies.insert((
        "consent_wall_1".to_owned(),
        "example.test".to_owned(),
        "/".to_owned(),
    ));
    state.record("Example.Test", items);
    assert!(state.is_verified("example.test"));
    assert!(!state.has_unconfirmed_scope());

    state.mark_scope_unconfirmed("example.test");
    assert!(
        !state.is_verified("example.test"),
        "mark_scope_unconfirmed must clear stale verified_domains"
    );
    assert!(state.has_unconfirmed_scope());
    assert!(state.unconfirmed_domains().contains("example.test"));
    assert!(!state.verified_domains().contains("example.test"));

    // A later wall succeeding on the same domain must not erase the earlier
    // unconfirmed wall's status.
    state.record("example.test", ConsentAcceptedItems::default());
    assert!(!state.is_verified("example.test"));
    assert!(state.has_unconfirmed_scope());
    state.mark_verified("example.test");
    assert!(!state.is_verified("example.test"));
}

/// Under a controlled clock, an 8-second verdict returns `Settled` with the
/// Wall under a 15-second deadline (even across a duplicate `detected_for` at
/// 2 s), while a 4-second deadline returns `TimedOut` at 4 s without clearing
/// the pending check so the late 8-second verdict surfaces the Wall once on
/// the next eligible call for the same loader (#4924, ADR 0048).
#[test]
fn eight_second_verdict_settles_under_longer_deadline_and_times_out_under_shorter_preserving_late_wall()
 {
    goodfetch_test_support::runtime().block_on(async {
        // 1. Longer deadline (15 s): verdict at 8 s returns Settled with Wall once.
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.navigated("loader-long");
        walls.detected_for("loader-long");
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .verdict_until(None, start + Duration::from_secs(15), clock)
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                // Duplicate detection must preserve the outstanding check.
                walls.detected_for("loader-long");
                assert!(walls.pending());
                tokio::time::sleep(Duration::from_secs(6)).await;
                walls.put(Wall {
                    loader: "loader-long".to_owned(),
                    rule: "consent-wall-covers",
                });
                walls.settled_for("loader-long");
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_secs(8));
        assert_eq!(
            walls.take(),
            Some(Wall {
                loader: "loader-long".to_owned(),
                rule: "consent-wall-covers",
            })
        );
        assert_eq!(walls.take(), None, "wall must surface only once");

        // 2. Shorter deadline (4 s): times out at 4 s, keeps pending alive, and
        //    late verdict at 8 s surfaces the Wall once on the next eligible call.
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.navigated("loader-short");
        walls.detected_for("loader-short");
        let start = clock.now();
        let first = walls
            .verdict_until(None, start + Duration::from_secs(4), clock)
            .await;
        assert_eq!(first, VerdictWait::TimedOut);
        assert_eq!(clock.now() - start, Duration::from_secs(4));
        assert!(
            walls.pending(),
            "timeout must leave pending check alive for late verdict"
        );
        assert_eq!(walls.take(), None, "timeout must not invent a Wall");

        // Late verdict arrives at 8 s for the same document.
        tokio::time::sleep(Duration::from_secs(4)).await;
        walls.put(Wall {
            loader: "loader-short".to_owned(),
            rule: "consent-wall-pays",
        });
        walls.settled_for("loader-short");

        let next_start = clock.now();
        let next = walls
            .verdict_until(None, next_start + Duration::from_secs(10), clock)
            .await;
        assert_eq!(next, VerdictWait::Settled);
        assert_eq!(clock.now() - next_start, Duration::ZERO);
        assert_eq!(
            walls.take(),
            Some(Wall {
                loader: "loader-short".to_owned(),
                rule: "consent-wall-pays",
            })
        );
        assert_eq!(walls.take(), None, "late wall must surface only once");
    });
}

/// Cancelling a waiter (dropping its future) leaves the document's pending
/// check intact for the same loader, while replacement (`navigated` or
/// `detected_for` of a newer loader) retires the waiter and prevents any late
/// verdict from transferring to the replacement document (#4924).
#[test]
fn verdict_cancellation_and_replacement_keep_late_signals_tied_to_their_document() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.navigated("loader-1");
        walls.detected_for("loader-1");

        // Cancel (drop) a waiter mid-flight.
        {
            let fut = walls.verdict_until(None, clock.now() + Duration::from_secs(30), clock);
            tokio::pin!(fut);
            tokio::select! {
                biased;
                _ = &mut fut => panic!("should still be pending before cancel"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(walls.pending());

        // Replacement document immediately detects its own prompt -> waiter on
        // `loader-1` sees `Retired` rather than waiting on `loader-2`.
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .verdict_until(None, start + Duration::from_secs(30), clock)
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_secs(2)).await;
                walls.detected_for("loader-2");
            }
        );
        assert_eq!(outcome, VerdictWait::Retired);
        assert_eq!(elapsed, Duration::from_secs(2));

        // Late Wall and settlement from `loader-1` must NEVER transfer to `loader-2`.
        walls.put(Wall {
            loader: "loader-1".to_owned(),
            rule: "consent-wall-covers",
        });
        walls.settled_for("loader-1");
        assert!(walls.pending(), "loader-2 must remain pending");
        assert_eq!(walls.take(), None, "loader-1 wall must not transfer");
    });
}

/// Binding `verdict_for_until` to the caller's loader returns `Retired`
/// immediately when `loader-1` was already superseded by a pending `loader-2`,
/// never blocking on `loader-2` and leaving `loader-2`'s `ask` wall (`domain`
/// + `wall`) intact (#4924).
#[test]
fn verdict_for_until_returns_retired_immediately_for_superseded_loader_and_preserves_replacement_ask()
 {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.navigated("loader-1");
        walls.detected_for("loader-1");

        // Replacement document supersedes `loader-1` and records its own pending
        // check and `ask` wall before `loader-1`'s caller enters `verdict_for_until`.
        walls.navigated("loader-2");
        walls.detected_for("loader-2");
        walls.put_ask(
            Wall {
                loader: "loader-2".to_owned(),
                rule: "consent-wall-covers",
            },
            "replacement.test".to_owned(),
        );

        let start = clock.now();
        let outcome = walls
            .verdict_until(Some("loader-1"), start + Duration::from_secs(30), clock)
            .await;
        assert_eq!(
            outcome,
            VerdictWait::Retired,
            "superseded loader-1 must retire immediately instead of blocking on loader-2"
        );
        assert_eq!(clock.now() - start, Duration::ZERO);

        // `loader-2`'s pending check and `ask` wall remain completely intact.
        assert!(walls.pending());
        assert_eq!(
            walls.take_ask(),
            Some((
                "replacement.test".to_owned(),
                Some(Wall {
                    loader: "loader-2".to_owned(),
                    rule: "consent-wall-covers",
                }),
            ))
        );
    });
}

/// Refetch consent waiting (`await_refetch_consent_verdict_until`) tracks
/// child-frame and OOPIF passes (`Attached -> Starting -> Running -> Settled`),
/// preserves live `Attached` OOPIFs across `Walls::navigated(L2)`, wakes
/// immediately on `put` / `put_ask`, settles on `ChildBeginGuard` drop or
/// frame/session detach, caps child waits to `child_end`, and leaves ordinary
/// `verdict_until` completely untouched (ADR 0048 & ADR 0052; #1071).
#[test]
fn refetch_consent_verdict_tracks_child_lifecycle_early_wall_wake_and_detach_guards() {
    use crate::cdp::TargetSession;

    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();
        walls.attach_runner();

        let s_main = TargetSession("session-main".to_owned());
        let s_oopif = TargetSession("session-oopif".to_owned());
        let s_dead = TargetSession("session-dead".to_owned());
        let f_oopif = "frame-oopif".to_owned();
        let f_same = "frame-same".to_owned();

        // 1. L1 has an unsettled same-origin child; L2's OOPIF attaches right
        //    before `Walls::navigated("L2")`: `navigated("L2")` clears L1's
        //    `Starting` child while retaining live `Attached` OOPIF entries.
        walls.navigated("L1");
        walls.child_starting("L1", s_main.clone(), f_same.clone(), "C1".to_owned());
        walls.child_attached(s_oopif.clone(), f_oopif.clone());
        walls.navigated("L2");

        // Ordinary `verdict_until` ignores child-frame tracking (0 wait).
        let start = clock.now();
        assert_eq!(
            walls
                .verdict_until(Some("L2"), start + Duration::from_secs(30), clock)
                .await,
            VerdictWait::Settled
        );
        assert_eq!(clock.now() - start, Duration::ZERO);

        // Refetch waiter waits across Attached -> Starting -> Running -> Settled.
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                walls.child_starting("L2", s_oopif.clone(), f_oopif.clone(), "C2".to_owned());
                tokio::time::sleep(Duration::from_millis(200)).await;
                walls.child_running(&s_oopif, &f_oopif, "C2");
                tokio::time::sleep(Duration::from_millis(300)).await;
                walls.child_settled(&s_oopif, &f_oopif, "C2");
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(700));

        // 2. Synchronous `Settled` arriving before `child_running` is preserved
        //    (never reverted back to `Running`).
        walls.child_starting(
            "L2",
            s_same_session(&s_main),
            f_same.clone(),
            "C3".to_owned(),
        );
        walls.child_settled(&s_main, &f_same, "C3");
        walls.child_running(&s_main, &f_same, "C3");
        let start = clock.now();
        assert_eq!(
            walls
                .await_refetch_consent_verdict_until(
                    "L2",
                    start + Duration::from_secs(30),
                    start + Duration::from_secs(4),
                    clock,
                )
                .await,
            VerdictWait::Settled
        );
        assert_eq!(clock.now() - start, Duration::ZERO);

        // 3. Early wake on `put` and `put_ask` while child is still `Running`,
        //    and `take_for_loader` clears both `wall` and `ask_domain`.
        walls.child_starting("L2", s_oopif.clone(), f_oopif.clone(), "C4".to_owned());
        walls.child_running(&s_oopif, &f_oopif, "C4");
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                walls.put_ask(
                    Wall {
                        loader: "L2".to_owned(),
                        rule: "consent-wall-covers",
                    },
                    "site.test".to_owned(),
                );
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(250));
        assert!(walls.take_for_loader("L2").is_some());
        assert_eq!(
            walls.take_ask(),
            None,
            "take_for_loader must clear ask_domain"
        );
        walls.child_settled(&s_oopif, &f_oopif, "C4");

        // Also verify `put` wakes immediately while child is Running.
        walls.child_starting("L2", s_oopif.clone(), f_oopif.clone(), "C4b".to_owned());
        walls.child_running(&s_oopif, &f_oopif, "C4b");
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                walls.put(Wall {
                    loader: "L2".to_owned(),
                    rule: "consent-wall-covers",
                });
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(150));
        assert!(walls.take_for_loader("L2").is_some());
        walls.child_settled(&s_oopif, &f_oopif, "C4b");

        // 4. `child_settled_on_drop` (e.g. `"absent"`/error/cancel), swap vs
        //    DOM-remove frame detach, and session exit all unblock promptly.
        walls.child_starting("L2", s_main.clone(), f_same.clone(), "C5".to_owned());
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                walls.child_settled_on_drop(&s_main, &f_same, "C5");
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(100));

        // Cross-process swap (`removed_from_dom = false`) removes only the old
        // session entry and preserves the newly attached OOPIF entry; DOM
        // removal (`removed_from_dom = true`) removes all sessions for `frame`.
        let f_swap = "frame-swap".to_owned();
        walls.child_starting("L2", s_main.clone(), f_swap.clone(), "C6".to_owned());
        walls.child_attached(s_oopif.clone(), f_swap.clone());
        walls.child_frame_detached(&s_main, &f_swap, false);
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(180)).await;
                walls.child_frame_detached(&s_main, &f_swap, true);
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(180));

        // Session exit (`child_session_ended`) removes orphan `Attached` OOPIF.
        walls.child_attached(s_dead.clone(), "frame-dead".to_owned());
        let start = clock.now();
        let ((outcome, elapsed), ()) = tokio::join!(
            async {
                let outcome = walls
                    .await_refetch_consent_verdict_until(
                        "L2",
                        start + Duration::from_secs(30),
                        start + Duration::from_secs(4),
                        clock,
                    )
                    .await;
                (outcome, clock.now() - start)
            },
            async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                walls.child_session_ended(&s_dead);
            }
        );
        assert_eq!(outcome, VerdictWait::Settled);
        assert_eq!(elapsed, Duration::from_millis(120));

        // 5. Hung child is bounded by `child_end` (4 s), not `main_end` (30 s).
        walls.child_attached(s_oopif.clone(), "frame-hung".to_owned());
        let start = clock.now();
        let outcome = walls
            .await_refetch_consent_verdict_until(
                "L2",
                start + Duration::from_secs(30),
                start + Duration::from_secs(4),
                clock,
            )
            .await;
        assert_eq!(outcome, VerdictWait::TimedOut);
        assert_eq!(clock.now() - start, Duration::from_secs(4));
    });
}

fn s_same_session(session: &crate::cdp::TargetSession) -> crate::cdp::TargetSession {
    session.clone()
}
