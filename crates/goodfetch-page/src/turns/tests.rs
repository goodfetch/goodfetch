//! Unit tests for the turn-taking main-frame navigation watch (ADR 0114;
//! ticket #752).

use std::sync::Arc;

use goodfetch_counted_work::CountedWork;
use goodfetch_engine::mask::{Masks, Redaction};
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::connection::Form;
use serde_json::json;

use super::{NavigatedDuringCall, TurnWatch, page_navigated_during_call_error};

fn main_frame_navigated(frame_id: &str, url: &str) -> serde_json::Value {
    json!({
        "frame": {
            "id": frame_id,
            "url": url,
        }
    })
}

fn subframe_navigated(frame_id: &str, parent_id: &str, url: &str) -> serde_json::Value {
    json!({
        "frame": {
            "id": frame_id,
            "parentId": parent_id,
            "url": url,
        }
    })
}

/// Covers: `story:5-107`, `error:page_navigated_during_call`
#[test]
fn shared_page_detects_cross_document_main_frame_navigation_and_ignores_same_doc_and_subframes() {
    let mut watch = TurnWatch::detached("https://site.test/a", "frame-main", true);
    assert!(watch.is_active());

    // Subframe navigation is ignored.
    watch.observe_cdp_event(
        "Page.frameNavigated",
        &subframe_navigated("frame-child", "frame-main", "https://site.test/embed"),
    );
    assert!(watch.take_navigation().is_none());

    // Same-document navigation is ignored.
    watch.observe_cdp_event(
        "Page.navigatedWithinDocument",
        &json!({ "frameId": "frame-main", "url": "https://site.test/a#section" }),
    );
    assert!(watch.take_navigation().is_none());

    // Cross-document main-frame navigation is reported with both addresses.
    watch.observe_cdp_event(
        "Page.frameNavigated",
        &main_frame_navigated("frame-main", "https://site.test/b"),
    );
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
    let mut engine_only = TurnWatch::detached("https://site.test/a", "frame-main", false);
    assert!(!engine_only.is_active());
    engine_only.observe_cdp_event(
        "Page.frameNavigated",
        &main_frame_navigated("frame-main", "https://site.test/b"),
    );
    assert!(engine_only.take_navigation().is_none());

    // `act` is watched only until its first input is sent.
    let mut act_watch = TurnWatch::detached("https://site.test/a", "frame-main", true);
    act_watch.disarm_on_input();
    assert!(!act_watch.is_active());
    act_watch.observe_cdp_event(
        "Page.frameNavigated",
        &main_frame_navigated("frame-main", "https://site.test/after-click"),
    );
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

        let mut watch = TurnWatch::detached("https://site.test/start", "frame-main", true)
            .with_page_id("page-turn-1");
        watch.observe_cdp_event(
            "Page.frameNavigated",
            &main_frame_navigated("frame-main", "https://site.test/other"),
        );
        let err = watch
            .check(&run_trace, "page.wait_for_url", Form::Typescript)
            .await
            .expect_err("expected page_navigated_during_call");
        assert_eq!(err.code(), "page_navigated_during_call");

        // Agent live loop receives it as a step outcome (Ok(Some)); frozen/no-model fails.
        let mut agent_live = TurnWatch::detached("https://site.test/s1", "frame-main", true)
            .with_page_id("page-agent-1");
        agent_live.observe_cdp_event(
            "Page.frameNavigated",
            &main_frame_navigated("frame-main", "https://site.test/s2"),
        );
        let outcome = agent_live
            .check_agent_step(&run_trace, Form::Python, false)
            .await
            .expect("live agent step should receive outcome, not error");
        assert_eq!(
            outcome,
            Some(NavigatedDuringCall {
                url: "https://site.test/s1".to_owned(),
                navigated_to: "https://site.test/s2".to_owned(),
            })
        );

        let mut agent_frozen = TurnWatch::detached("https://site.test/s1", "frame-main", true)
            .with_page_id("page-agent-2");
        agent_frozen.observe_cdp_event(
            "Page.frameNavigated",
            &main_frame_navigated("frame-main", "https://site.test/s2"),
        );
        let frozen_err = agent_frozen
            .check_agent_step(&run_trace, Form::Typescript, true)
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
    let timeline =
        goodfetch_engine::run_trace::read_timeline(goodfetch_engine::run_trace::TimelineRead {
            run_folder: dir.path(),
            indexed_segments: &[],
            no_trace: None,
            run_ended: true,
            after: None,
            limit: Some(20),
            kinds: Some(&[goodfetch_protocol::run_trace::TimelineKind::Navigation]),
        })
        .expect("read navigation timeline");
    assert!(
        timeline.steps.iter().any(|step| {
            step.kind == goodfetch_protocol::run_trace::TimelineKind::Navigation
                && step.page_id.as_deref() == Some("page-turn-1")
                && step.operation.as_deref() == Some("page.wait_for_url")
                && step.name.as_deref()
                    == Some(
                        goodfetch_protocol::naming::timeline_call(
                            Form::Typescript,
                            "page.wait_for_url",
                        )
                        .as_str(),
                    )
                && step.client_form == Some(Form::Typescript)
                && step.url.as_deref() == Some("https://site.test/start")
                && step.navigated_to.as_deref() == Some("https://site.test/other")
                && step.outcome.as_deref() == Some("page_navigated_during_call")
        }),
        "expected Navigation Timeline step beside page_navigated_during_call: {:?}",
        timeline.steps
    );
    assert!(
        timeline.steps.iter().any(|step| {
            step.kind == goodfetch_protocol::run_trace::TimelineKind::Navigation
                && step.page_id.as_deref() == Some("page-agent-1")
                && step.operation.as_deref() == Some("page.agent")
                && step.client_form == Some(Form::Python)
                && step.url.as_deref() == Some("https://site.test/s1")
                && step.navigated_to.as_deref() == Some("https://site.test/s2")
        }),
        "expected agent Navigation Timeline step with page_id + client_form: {:?}",
        timeline.steps
    );
}
