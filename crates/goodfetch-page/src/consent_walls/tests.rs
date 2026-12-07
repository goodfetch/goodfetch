#![expect(
    clippy::disallowed_methods,
    reason = "the waits run on the Clock's test version (ADR 0059)"
)]

use std::time::{Duration, SystemTime};

use goodfetch_engine::clock::Clock;
use goodfetch_protocol::settings::SettingsLayer;
use rstest::rstest;
use serde_json::json;

use super::{Approval, Wall, Walls};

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
/// the walls 2 s into its wait: whether the pass ended in time, and how
/// long it waited, of a 30 s limit.
fn waited(detected: bool, steps: fn(&Walls)) -> (bool, Duration) {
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
                let ended = walls.verdict(Duration::from_secs(30), clock).await;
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
#[case::nothing_detected(false, |_: &Walls| {}, (true, Duration::ZERO))]
#[case::the_pass_settles(true, |walls: &Walls| walls.settled_for("loader-1"), (true, Duration::from_secs(2)))]
#[case::the_document_goes(true, |walls: &Walls| walls.new_document(), (true, Duration::from_secs(2)))]
#[case::a_different_loader_commits(true, |walls: &Walls| walls.navigated("loader-2"), (true, Duration::from_secs(2)))]
#[case::the_pass_never_ends(true, |_: &Walls| {}, (false, Duration::from_secs(30)))]
fn a_call_waits_on_the_first_pass_only_once_it_found_a_prompt(
    #[case] detected: bool,
    #[case] steps: fn(&Walls),
    #[case] seen: (bool, Duration),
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
                let ended = walls.verdict(Duration::from_secs(30), clock).await;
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

    assert!(ended);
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

/// `wait_started` returns immediately when no runner is attached, blocks until
/// `runner_started` finishes for the named loader when attached (even if
/// `navigated` has not arrived yet), wakes when superseded or closed, ignores
/// a stale loader's `runner_started`, keeps runner attachment across spare-page
/// `new_document` release, and respects its deadline (#4553, race 1).
#[test]
fn wait_started_orders_reads_after_runner_start_without_stalling() {
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH);
        let walls = Walls::default();

        // No runner attached: immediate return.
        assert!(
            walls
                .wait_started("loader-0", Duration::from_secs(30), clock)
                .await
        );

        walls.attach_runner();

        // Waits across both delayed `navigated` and delayed `runner_started`.
        let t0 = clock.now();
        let ((ready, elapsed), ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-1", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - t0)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.navigated("loader-1");
                tokio::time::sleep(Duration::from_secs(2)).await;
                walls.runner_started("loader-1");
            }
        );
        assert!(ready);
        assert_eq!(elapsed, Duration::from_secs(3));

        // Superseded by `loader-2`: waiter for `loader-1b` wakes, and stale
        // `runner_started("loader-1b")` must not mark `loader-2` as started.
        walls.navigated("loader-1b");
        let t1 = clock.now();
        let ((superseded, elapsed_sup), ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-1b", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - t1)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.navigated("loader-2");
                walls.runner_started("loader-1b");
            }
        );
        assert!(superseded);
        assert_eq!(elapsed_sup, Duration::from_secs(1));

        // `loader-2` is still not started until its own `runner_started` fires.
        let t2 = clock.now();
        let (timed_out, elapsed_timeout) = (
            walls
                .wait_started("loader-2", Duration::from_secs(2), clock)
                .await,
            clock.now() - t2,
        );
        assert!(!timed_out);
        assert_eq!(elapsed_timeout, Duration::from_secs(2));

        // Spare-page release (`new_document`) clears document state while
        // keeping the live runner attached so the next request still waits.
        walls.new_document();
        let t3 = clock.now();
        let ((closed_wake, elapsed_close), ()) = tokio::join!(
            async {
                let ready = walls
                    .wait_started("loader-3", Duration::from_secs(30), clock)
                    .await;
                (ready, clock.now() - t3)
            },
            async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                walls.close();
            }
        );
        assert!(closed_wake);
        assert_eq!(elapsed_close, Duration::from_secs(1));
    });
}
