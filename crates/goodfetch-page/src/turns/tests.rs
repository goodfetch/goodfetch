//! Unit tests for the turn-taking main-frame navigation watch (ADR 0114,
//! ADR 0146; ticket #752, #5214).

use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::page::PageId;
use tokio::sync::watch;

use super::{FrameNavigation, NavigatedDuringCall, TurnWatch, page_navigated_during_call_error};

/// Covers: `story:5-107`, `error:page_navigated_during_call`
#[test]
fn shared_page_detects_cross_document_main_frame_navigation_and_ignores_same_doc_and_subframes() {
    let mut watch = TurnWatch::detached("https://site.test/a", true);
    assert!(watch.is_active());

    // Subframe navigation is ignored.
    watch.observe_navigation(FrameNavigation::Subframe(
        "https://site.test/embed".to_owned(),
    ));
    assert!(watch.take_navigation().is_none());

    // Same-document navigation is ignored.
    watch.observe_navigation(FrameNavigation::SameDocument(
        "https://site.test/a#section".to_owned(),
    ));
    assert!(watch.take_navigation().is_none());

    // Cross-document main-frame navigation is reported with both addresses.
    watch.observe_navigation(FrameNavigation::CrossDocument(
        "https://site.test/b".to_owned(),
    ));
    let nav = watch
        .take_navigation()
        .expect("cross-document main-frame navigation must be reported");
    assert_eq!(
        nav,
        NavigatedDuringCall {
            url: "https://site.test/a".to_owned(),
            navigated_to: "https://site.test/b".to_owned(),
        }
    );

    let err = page_navigated_during_call_error(&nav);
    assert_eq!(err.code(), "page_navigated_during_call");
    assert!(err.retryable());
}

/// Covers: `story:5-107`, `error:page_navigated_during_call`
#[test]
fn engine_only_page_never_reports_navigation_and_act_disarms_on_first_input() {
    // Page only the engine drives: inactive.
    let mut engine_only = TurnWatch::detached("https://site.test/a", false);
    assert!(!engine_only.is_active());
    engine_only.observe_navigation(FrameNavigation::CrossDocument(
        "https://site.test/b".to_owned(),
    ));
    assert!(engine_only.take_navigation().is_none());

    // `act` is watched only until its first input is sent.
    let mut act_watch = TurnWatch::detached("https://site.test/a", true);
    act_watch.disarm_on_input();
    assert!(!act_watch.is_active());
    act_watch.observe_navigation(FrameNavigation::CrossDocument(
        "https://site.test/after-click".to_owned(),
    ));
    assert!(act_watch.take_navigation().is_none());
}

/// Covers: `story:5-107`, `error:page_navigated_during_call`
#[test]
fn check_records_navigation_in_run_trace_and_agent_step_respects_frozen_flag() {
    let dir = tempfile::tempdir().expect("tempdir");
    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let run_trace = RunTrace::new(
            Arc::clone(&owner),
            dir.path(),
            Masks::new().for_run(Redaction::On),
            CountedWork::default(),
            true,
        );

        let mut watch = TurnWatch::detached("https://site.test/start", true);
        watch.observe_navigation(FrameNavigation::CrossDocument(
            "https://site.test/other".to_owned(),
        ));
        let err = watch
            .check(&run_trace, "page.extract")
            .await
            .expect_err("expected page_navigated_during_call");
        assert_eq!(err.code(), "page_navigated_during_call");

        // Agent live loop receives it as a step outcome (Ok(Some)); frozen/no-model fails.
        let mut agent_live = TurnWatch::detached("https://site.test/s1", true);
        agent_live.observe_navigation(FrameNavigation::CrossDocument(
            "https://site.test/s2".to_owned(),
        ));
        let outcome = agent_live
            .check_agent_step(&run_trace, false)
            .await
            .expect("live agent step should receive outcome, not error");
        assert_eq!(
            outcome,
            Some(NavigatedDuringCall {
                url: "https://site.test/s1".to_owned(),
                navigated_to: "https://site.test/s2".to_owned(),
            })
        );

        let mut agent_frozen = TurnWatch::detached("https://site.test/s1", true);
        agent_frozen.observe_navigation(FrameNavigation::CrossDocument(
            "https://site.test/s2".to_owned(),
        ));
        let frozen_err = agent_frozen
            .check_agent_step(&run_trace, true)
            .await
            .expect_err("frozen agent step must fail with page_navigated_during_call");
        assert_eq!(frozen_err.code(), "page_navigated_during_call");

        owner.stop().await;
    });
    let trace_file = dir
        .path()
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    #[expect(
        clippy::disallowed_methods,
        reason = "synchronous test reads written provenance file after owner.stop()"
    )]
    let content = std::fs::read_to_string(&trace_file).expect("read provenance trace");
    assert!(
        content.contains("page_navigated_during_call")
            && content.contains("https://site.test/start")
            && content.contains("https://site.test/other"),
        "Run trace must record page_navigated_during_call with both addresses: {content}"
    );
}

/// Live `watch` streams ignore the document generation already present when
/// `TurnWatch::start` runs, report each later commit once without re-emitting
/// it, capture newer commits past the consumed generation, and allow
/// `page_events_lost` to surface once an earlier navigation has been drained.
/// Covers: `story:5-107`, `error:page_events_lost`
#[test]
fn watch_streams_ignore_baseline_navigation_and_report_later_commit() {
    let (nav_tx, nav_rx) = watch::channel(Some((3_u64, "https://site.test/initial".to_owned())));
    let (lost_tx, lost_rx) = watch::channel(false);

    let mut watch = TurnWatch::start(
        "https://site.test/initial",
        PageId("page-base".to_owned()),
        true,
        Some((nav_rx, lost_rx)),
    );
    assert!(watch.is_active());
    assert!(!watch.is_events_lost());
    assert!(
        watch.take_navigation().is_none(),
        "pre-existing baseline generation must not trigger a navigation"
    );

    nav_tx.send_replace(Some((4_u64, "https://site.test/next".to_owned())));
    assert_eq!(
        watch.take_navigation(),
        Some(NavigatedDuringCall {
            url: "https://site.test/initial".to_owned(),
            navigated_to: "https://site.test/next".to_owned(),
        })
    );
    assert!(
        watch.take_navigation().is_none(),
        "consumed generation must not be re-emitted on subsequent take_navigation()"
    );

    // A newer commit past generation 4 is captured once and then consumed.
    nav_tx.send_replace(Some((5_u64, "https://site.test/third".to_owned())));
    assert_eq!(
        watch.take_navigation(),
        Some(NavigatedDuringCall {
            url: "https://site.test/initial".to_owned(),
            navigated_to: "https://site.test/third".to_owned(),
        })
    );
    assert!(
        watch.take_navigation().is_none(),
        "second consumed generation must not be re-emitted"
    );

    // Once the navigation has been drained, `events_lost` is no longer masked
    // by a re-emitted navigation on `check()` or `check_agent_step()`, and
    // cancel safety holds when a `check()` future is dropped after draining.
    let dir = tempfile::tempdir().expect("tempdir");
    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let run_trace = RunTrace::new(
            Arc::clone(&owner),
            dir.path(),
            Masks::new().for_run(Redaction::On),
            CountedWork::default(),
            true,
        );

        assert!(
            watch.check(&run_trace, "page.extract").await.is_ok(),
            "check() must not re-emit an already-consumed navigation"
        );

        lost_tx.send_replace(true);
        let lost_err = watch
            .check(&run_trace, "page.extract")
            .await
            .expect_err("events_lost must surface once prior navigation was consumed");
        assert_eq!(lost_err.code(), "page_events_lost");

        // Cancel safety: polling `check()` once drains the navigation; if the
        // future is then dropped before completion, the navigation is not
        // re-emitted on a later `take_navigation()` or `check()`.
        let (cancel_nav_tx, cancel_nav_rx) = watch::channel(None);
        let (_cancel_lost_tx, cancel_lost_rx) = watch::channel(false);
        let mut cancel_watch = TurnWatch::start(
            "https://site.test/start",
            PageId("page-cancel".to_owned()),
            true,
            Some((cancel_nav_rx, cancel_lost_rx)),
        );
        cancel_nav_tx.send_replace(Some((1_u64, "https://site.test/replaced".to_owned())));
        {
            let mut fut = std::pin::pin!(cancel_watch.check(&run_trace, "page.observe"));
            let _ = std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx))).await;
        }
        assert!(
            cancel_watch.take_navigation().is_none(),
            "dropping check() after polling must leave the drained navigation consumed"
        );
        assert!(
            cancel_watch.check(&run_trace, "page.observe").await.is_ok(),
            "subsequent check() must not re-emit a navigation drained by a cancelled check()"
        );

        owner.stop().await;
    });
}

/// `TurnWatch` surfaces `page_events_lost` from `check` and `check_agent_step`
/// when the page event reader fell behind and no navigation was captured, lets
/// an already-captured cross-document navigation take precedence over
/// `page_events_lost`, ignores `Detached`/`Disconnected` channel drops, and
/// stops tracking after `disarm_on_input` (ADR 0146; `#5214`).
/// Covers: `story:5-107`, `error:page_events_lost`
#[test]
fn events_lost_precedence_and_detached_disconnected_handling() {
    let dir = tempfile::tempdir().expect("tempdir");
    goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let run_trace = RunTrace::new(
            Arc::clone(&owner),
            dir.path(),
            Masks::new().for_run(Redaction::On),
            CountedWork::default(),
            true,
        );

        let page_id = PageId("page-lost".to_owned());

        // 1. `lost == true` with no captured navigation -> `page_events_lost`
        //    on `check` and both `check_agent_step` modes.
        {
            let (_nav_tx, nav_rx) = watch::channel(None);
            let (lost_tx, lost_rx) = watch::channel(false);
            let mut watch = TurnWatch::start(
                "https://site.test/a",
                page_id.clone(),
                true,
                Some((nav_rx, lost_rx)),
            );
            lost_tx.send_replace(true);
            assert!(watch.is_events_lost());
            assert!(watch.take_navigation().is_none());

            let check_err = watch
                .check(&run_trace, "page.extract")
                .await
                .expect_err("lost stream must fail check with page_events_lost");
            assert_eq!(check_err.code(), "page_events_lost");
            assert_eq!(
                check_err.details().and_then(|d| d.get("page_id")),
                Some(&serde_json::json!("page-lost"))
            );

            let live_step_err = watch
                .check_agent_step(&run_trace, false)
                .await
                .expect_err("lost stream must fail live check_agent_step with page_events_lost");
            assert_eq!(live_step_err.code(), "page_events_lost");

            let frozen_step_err = watch
                .check_agent_step(&run_trace, true)
                .await
                .expect_err("lost stream must fail frozen check_agent_step with page_events_lost");
            assert_eq!(frozen_step_err.code(), "page_events_lost");
        }

        // 2. Cross-document navigation captured before (or alongside) `lost == true`
        //    takes precedence over `page_events_lost`.
        {
            let (nav_tx, nav_rx) = watch::channel(None);
            let (lost_tx, lost_rx) = watch::channel(false);
            let mut nav_wins_check = TurnWatch::start(
                "https://site.test/a",
                page_id.clone(),
                true,
                Some((nav_rx.clone(), lost_rx.clone())),
            );
            let mut nav_wins_agent = TurnWatch::start(
                "https://site.test/a",
                page_id.clone(),
                true,
                Some((nav_rx, lost_rx)),
            );
            nav_tx.send_replace(Some((1_u64, "https://site.test/b".to_owned())));
            lost_tx.send_replace(true);
            assert!(nav_wins_check.is_events_lost());
            let check_nav_err = nav_wins_check
                .check(&run_trace, "page.observe")
                .await
                .expect_err("captured navigation takes precedence over page_events_lost");
            assert_eq!(check_nav_err.code(), "page_navigated_during_call");

            let agent_outcome = nav_wins_agent
                .check_agent_step(&run_trace, false)
                .await
                .expect("captured navigation takes precedence in live agent step");
            assert_eq!(
                agent_outcome,
                Some(NavigatedDuringCall {
                    url: "https://site.test/a".to_owned(),
                    navigated_to: "https://site.test/b".to_owned(),
                })
            );
        }

        // 3. Detached/Disconnected channel drop without `lost == true` leaves
        //    lifecycle handling to `closed`/`page_crashed`.
        {
            let (nav_tx, nav_rx) = watch::channel(None);
            let (lost_tx, lost_rx) = watch::channel(false);
            let mut detached_end = TurnWatch::start(
                "https://site.test/a",
                page_id.clone(),
                true,
                Some((nav_rx, lost_rx)),
            );
            drop((nav_tx, lost_tx));
            assert!(!detached_end.is_events_lost());
            assert!(detached_end.check(&run_trace, "page.extract").await.is_ok());
            assert_eq!(
                detached_end
                    .check_agent_step(&run_trace, false)
                    .await
                    .expect("disconnected without FellBehind must not fail with page_events_lost"),
                None
            );
        }

        // 4. `disarm_on_input` ignores subsequent `lost == true`, while
        //    retaining `lost == true` observed prior to disarm.
        {
            let (_nav_tx, nav_rx) = watch::channel(None);
            let (lost_tx, lost_rx) = watch::channel(false);
            let mut disarmed_before_loss = TurnWatch::start(
                "https://site.test/a",
                page_id.clone(),
                true,
                Some((nav_rx.clone(), lost_rx.clone())),
            );
            disarmed_before_loss.disarm_on_input();
            lost_tx.send_replace(true);
            assert!(!disarmed_before_loss.is_events_lost());
            assert!(
                disarmed_before_loss
                    .check(&run_trace, "page.act")
                    .await
                    .is_ok()
            );

            let mut lost_before_disarm = TurnWatch::start(
                "https://site.test/a",
                page_id,
                true,
                Some((nav_rx, lost_rx)),
            );
            lost_before_disarm.disarm_on_input();
            assert!(lost_before_disarm.is_events_lost());
            let prior_loss_err = lost_before_disarm
                .check(&run_trace, "page.act")
                .await
                .expect_err("loss before disarm_on_input must still surface page_events_lost");
            assert_eq!(prior_loss_err.code(), "page_events_lost");
        }

        owner.stop().await;
    });
}
