use goodfetch_protocol::error_group::{
    ERROR_GROUP_RUN_CAP, ErrorGroupAvailabilityReason, ErrorGroupExample,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::run_trace::TimelineArtifact;
use rstest::rstest;

use super::{
    ErrorGroupAccumulator, ErrorGroupKey, FailureOccurrence, OccurrenceExample,
    normalize_url_pattern, page_runs, verified_example,
};

fn sample_artifact(seg: u64, seq: u64, kind: &str) -> TimelineArtifact {
    TimelineArtifact {
        handle_id: format!("seg-{seg:06}:{seq}:{kind}"),
        kind: kind.to_owned(),
        content_type: if kind == "frame" {
            "image/jpeg".to_owned()
        } else {
            "application/json".to_owned()
        },
        size: 128,
        digest: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
    }
}

fn mk_run_id(s: &str) -> RunId {
    serde_json::from_value(serde_json::Value::String(s.to_owned())).expect("valid test RunId")
}

fn sample_example(run: &str, step_id: u64, ts: &str, url: &str) -> ErrorGroupExample {
    ErrorGroupExample {
        run_id: mk_run_id(run),
        step_id,
        timestamp: ts.to_owned(),
        url: Some(url.to_owned()),
        message: Some(format!("failed at step {step_id}")),
        exception: None,
        frame: Some(sample_artifact(1, step_id, "frame")),
        dom_snapshot: Some(sample_artifact(1, step_id, "dom_snapshot")),
    }
}

#[rstest]
#[case::numeric(
    "https://shop.example/items/12345",
    Some("https://shop.example/items/{id}")
)]
#[case::hex_mixed(
    "https://shop.example/items/a1b2c3d4",
    Some("https://shop.example/items/{id}")
)]
#[case::hex_8_alpha(
    "https://shop.example/items/deadbeef",
    Some("https://shop.example/items/{id}")
)]
#[case::hex_0x_prefixed(
    "https://shop.example/items/0x1a2b",
    Some("https://shop.example/items/{id}")
)]
#[case::uuid_lower(
    "https://shop.example/items/550e8400-e29b-41d4-a716-446655440000",
    Some("https://shop.example/items/{id}")
)]
#[case::uuid_upper(
    "https://shop.example/items/550E8400-E29B-41D4-A716-446655440000",
    Some("https://shop.example/items/{id}")
)]
#[case::strips_userinfo_query_fragment(
    "https://user:secret@Shop.Example:443/orders/99/lines/abcdef12?token=xyz#pay",
    Some("https://shop.example/orders/{id}/lines/{id}")
)]
#[case::keeps_non_default_port(
    "http://127.0.0.1:8080/users/42?debug=1",
    Some("http://127.0.0.1:8080/users/{id}")
)]
#[case::strips_default_http_port(
    "http://example.test:80/users/42",
    Some("http://example.test/users/{id}")
)]
#[case::preserves_english_words(
    "https://example.test/cafe/feed/decade/facade/checkout",
    Some("https://example.test/cafe/feed/decade/facade/checkout")
)]
#[case::about_blank("about:blank", Some("about:blank"))]
#[case::data_url_redacts_payload("data:text/html,<h1>secret</h1>", Some("data:"))]
#[case::invalid_url("not a url", None)]
fn url_pattern_normalizes_numeric_hex_and_uuid_segments(
    #[case] input: &str,
    #[case] expected: Option<&str>,
) {
    assert_eq!(normalize_url_pattern(input).as_deref(), expected);
}

#[test]
fn numeric_hex_and_uuid_urls_merge_into_one_group_with_first_last_and_newest_handles() {
    let mut acc = ErrorGroupAccumulator::new();
    let urls = [
        (
            "run-1",
            "2026-12-30T10:00:01Z",
            3,
            "https://shop.example/items/42?secret=a",
        ),
        (
            "run-2",
            "2026-12-30T10:00:02Z",
            5,
            "https://shop.example/items/deadbeef01#frag",
        ),
        (
            "run-3",
            "2026-12-30T10:00:03Z",
            7,
            "https://shop.example/items/550e8400-e29b-41d4-a716-446655440000",
        ),
    ];
    for (run, ts, step_id, url) in urls {
        acc.push(FailureOccurrence {
            key: ErrorGroupKey {
                error_code: "element_not_found".to_owned(),
                operation: "locator.click".to_owned(),
                target: Some("css:#buy".to_owned()),
                url_pattern: normalize_url_pattern(url),
            },
            run_id: mk_run_id(run),
            timestamp: ts.to_owned(),
            order: step_id,
            example: OccurrenceExample::Available(sample_example(run, step_id, ts, url)),
        });
    }

    let groups = acc.finish();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.error_code, "element_not_found");
    assert_eq!(group.operation, "locator.click");
    assert_eq!(group.target.as_deref(), Some("css:#buy"));
    assert_eq!(
        group.url_pattern.as_deref(),
        Some("https://shop.example/items/{id}")
    );
    assert_eq!(group.count, 3);
    assert_eq!(group.first_run, mk_run_id("run-1"));
    assert_eq!(group.last_run, mk_run_id("run-3"));
    assert_eq!(group.first_seen, "2026-12-30T10:00:01Z");
    assert_eq!(group.last_seen, "2026-12-30T10:00:03Z");
    assert_eq!(
        group.availability_reason,
        ErrorGroupAvailabilityReason::Available
    );
    let example = group.example.as_ref().expect("newest example");
    assert_eq!(example.run_id, mk_run_id("run-3"));
    assert_eq!(example.step_id, 7);
    assert_eq!(
        example.frame.as_ref().map(|a| a.handle_id.as_str()),
        Some("seg-000001:7:frame")
    );
    assert_eq!(
        example.dom_snapshot.as_ref().map(|a| a.handle_id.as_str()),
        Some("seg-000001:7:dom_snapshot")
    );
}

#[test]
fn distinct_code_operation_target_or_url_pattern_stay_separate_and_sort_by_count_desc() {
    let mut acc = ErrorGroupAccumulator::new();
    let cases = [
        (
            "timeout",
            "locator.click",
            Some("css:#a"),
            "https://a.test/x/1",
            "r1",
            "2026-12-30T10:00:01Z",
        ),
        (
            "timeout",
            "locator.click",
            Some("css:#a"),
            "https://a.test/x/2",
            "r2",
            "2026-12-30T10:00:02Z",
        ),
        (
            "timeout",
            "locator.fill",
            Some("css:#a"),
            "https://a.test/x/1",
            "r3",
            "2026-12-30T10:00:03Z",
        ),
        (
            "timeout",
            "locator.click",
            Some("css:#b"),
            "https://a.test/x/1",
            "r4",
            "2026-12-30T10:00:04Z",
        ),
        (
            "element_not_found",
            "locator.click",
            Some("css:#a"),
            "https://a.test/x/1",
            "r5",
            "2026-12-30T10:00:05Z",
        ),
        (
            "timeout",
            "locator.click",
            Some("css:#a"),
            "https://b.test/x/1",
            "r6",
            "2026-12-30T10:00:06Z",
        ),
    ];
    for (idx, (code, op, target, url, run, ts)) in cases.into_iter().enumerate() {
        let step_id = u64::try_from(idx + 1).expect("fits u64");
        acc.push(FailureOccurrence {
            key: ErrorGroupKey {
                error_code: code.to_owned(),
                operation: op.to_owned(),
                target: target.map(str::to_owned),
                url_pattern: normalize_url_pattern(url),
            },
            run_id: mk_run_id(run),
            timestamp: ts.to_owned(),
            order: step_id,
            example: OccurrenceExample::Available(sample_example(run, step_id, ts, url)),
        });
    }

    let groups = acc.finish();
    assert_eq!(groups.len(), 5);
    assert_eq!(groups[0].count, 2);
    assert_eq!(groups[0].error_code, "timeout");
    assert_eq!(groups[0].operation, "locator.click");
    assert_eq!(groups[0].target.as_deref(), Some("css:#a"));
    assert_eq!(
        groups[0].url_pattern.as_deref(),
        Some("https://a.test/x/{id}")
    );
}

#[rstest]
#[case::expired(ErrorGroupAvailabilityReason::Expired)]
#[case::unauthorized(ErrorGroupAvailabilityReason::Unauthorized)]
#[case::no_trace(ErrorGroupAvailabilityReason::NoTrace)]
#[case::retention_evicted(ErrorGroupAvailabilityReason::RetentionEvicted)]
#[case::unverifiable(ErrorGroupAvailabilityReason::Unverifiable)]
fn unavailable_newest_with_no_fallback_keeps_count_and_cause_with_zero_hidden_data(
    #[case] reason: ErrorGroupAvailabilityReason,
) {
    let mut acc = ErrorGroupAccumulator::new();
    let key = ErrorGroupKey {
        error_code: "timeout".to_owned(),
        operation: "locator.click".to_owned(),
        target: Some("css:#submit".to_owned()),
        url_pattern: Some("https://shop.example/checkout/{id}".to_owned()),
    };
    acc.push(FailureOccurrence {
        key: key.clone(),
        run_id: mk_run_id("run-1"),
        timestamp: "2026-12-30T10:00:01Z".to_owned(),
        order: 1,
        example: OccurrenceExample::Unavailable(reason.clone()),
    });
    acc.push(FailureOccurrence {
        key,
        run_id: mk_run_id("run-2"),
        timestamp: "2026-12-30T10:00:02Z".to_owned(),
        order: 2,
        example: OccurrenceExample::Unavailable(reason.clone()),
    });

    let groups = acc.finish();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.count, 2);
    assert_eq!(group.first_run, mk_run_id("run-1"));
    assert_eq!(group.last_run, mk_run_id("run-2"));
    assert_eq!(group.availability_reason, reason);
    assert!(group.example.is_none(), "must emit zero hidden data");
}

#[rstest]
#[case::retention_evicted(ErrorGroupAvailabilityReason::RetentionEvicted)]
#[case::expired(ErrorGroupAvailabilityReason::Expired)]
#[case::no_trace(ErrorGroupAvailabilityReason::NoTrace)]
#[case::unauthorized(ErrorGroupAvailabilityReason::Unauthorized)]
#[case::unverifiable(ErrorGroupAvailabilityReason::Unverifiable)]
fn unavailable_newest_preserves_newest_available_authorized_older_example(
    #[case] newest_reason: ErrorGroupAvailabilityReason,
) {
    let mut acc = ErrorGroupAccumulator::new();
    let key = ErrorGroupKey {
        error_code: "element_not_found".to_owned(),
        operation: "locator.click".to_owned(),
        target: Some("css:#next".to_owned()),
        url_pattern: Some("https://shop.example/page/{id}".to_owned()),
    };
    // Oldest authorized available example
    acc.push(FailureOccurrence {
        key: key.clone(),
        run_id: mk_run_id("run-1"),
        timestamp: "2026-12-30T10:00:01Z".to_owned(),
        order: 2,
        example: OccurrenceExample::Available(sample_example(
            "run-1",
            2,
            "2026-12-30T10:00:01Z",
            "https://shop.example/page/1",
        )),
    });
    // Newer authorized available example (must be chosen over run-1)
    acc.push(FailureOccurrence {
        key: key.clone(),
        run_id: mk_run_id("run-2"),
        timestamp: "2026-12-30T10:00:02Z".to_owned(),
        order: 4,
        example: OccurrenceExample::Available(sample_example(
            "run-2",
            4,
            "2026-12-30T10:00:02Z",
            "https://shop.example/page/2",
        )),
    });
    // Newest occurrence is unavailable
    acc.push(FailureOccurrence {
        key,
        run_id: mk_run_id("run-3"),
        timestamp: "2026-12-30T10:00:03Z".to_owned(),
        order: 6,
        example: OccurrenceExample::Unavailable(newest_reason.clone()),
    });

    let groups = acc.finish();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert_eq!(group.count, 3);
    assert_eq!(group.first_run, mk_run_id("run-1"));
    assert_eq!(group.last_run, mk_run_id("run-3"));
    assert_eq!(group.availability_reason, newest_reason);
    let example = group
        .example
        .as_ref()
        .expect("must preserve newest available authorized older example");
    assert_eq!(example.run_id, mk_run_id("run-2"));
    assert_eq!(example.step_id, 4);
}

#[test]
fn not_captured_keeps_timeline_navigable_example_when_no_artifacts_exist() {
    let mut acc = ErrorGroupAccumulator::new();
    acc.push(FailureOccurrence {
        key: ErrorGroupKey {
            error_code: "timeout".to_owned(),
            operation: "page.goto".to_owned(),
            target: None,
            url_pattern: Some("https://shop.example/items/{id}".to_owned()),
        },
        run_id: mk_run_id("run-1"),
        timestamp: "2026-12-30T10:00:01Z".to_owned(),
        order: 9,
        example: verified_example(
            mk_run_id("run-1"),
            9,
            "2026-12-30T10:00:01Z".to_owned(),
            Some("https://shop.example/items/99".to_owned()),
            Some("timed out".to_owned()),
            None,
            None,
            None,
        ),
    });

    let groups = acc.finish();
    assert_eq!(groups.len(), 1);
    assert_eq!(
        groups[0].availability_reason,
        ErrorGroupAvailabilityReason::NotCaptured
    );
    let example = groups[0].example.as_ref().expect("navigable step");
    assert_eq!(example.run_id, mk_run_id("run-1"));
    assert_eq!(example.step_id, 9);
    assert!(example.frame.is_none());
    assert!(example.dom_snapshot.is_none());
}

#[test]
fn paging_over_more_than_1000_runs_caps_at_1000_and_covers_every_run_once() {
    let cap = usize::try_from(ERROR_GROUP_RUN_CAP).expect("fits usize");
    assert_eq!(cap, 1_000);
    let runs: Vec<String> = (1..=2_350).map(|i| format!("run-{i:04}")).collect();

    let (page1, cursor1, ended1) = page_runs(&runs, None, cap, String::as_str);
    assert_eq!(page1.len(), 1_000);
    assert_eq!(page1.first().map(String::as_str), Some("run-0001"));
    assert_eq!(page1.last().map(String::as_str), Some("run-1000"));
    assert_eq!(cursor1.as_deref(), Some("run-1000"));
    assert!(!ended1);

    let (page2, cursor2, ended2) = page_runs(&runs, cursor1.as_deref(), cap, String::as_str);
    assert_eq!(page2.len(), 1_000);
    assert_eq!(page2.first().map(String::as_str), Some("run-1001"));
    assert_eq!(page2.last().map(String::as_str), Some("run-2000"));
    assert_eq!(cursor2.as_deref(), Some("run-2000"));
    assert!(!ended2);

    let (page3, cursor3, ended3) = page_runs(&runs, cursor2.as_deref(), cap, String::as_str);
    assert_eq!(page3.len(), 350);
    assert_eq!(page3.first().map(String::as_str), Some("run-2001"));
    assert_eq!(page3.last().map(String::as_str), Some("run-2350"));
    assert!(cursor3.is_none());
    assert!(ended3);

    // Exact multiple of cap ends cleanly on the boundary page.
    let exact: Vec<String> = (1..=1_000).map(|i| format!("run-{i:04}")).collect();
    let (exact_page, exact_cursor, exact_ended) = page_runs(&exact, None, cap, String::as_str);
    assert_eq!(exact_page.len(), 1_000);
    assert!(exact_cursor.is_none());
    assert!(exact_ended);

    // Unknown/vanished cursor terminates cleanly without rescanning from start.
    let (missing_page, missing_cursor, missing_ended) =
        page_runs(&exact, Some("run-9999"), cap, String::as_str);
    assert!(missing_page.is_empty());
    assert!(missing_cursor.is_none());
    assert!(missing_ended);
}

#[test]
fn foxhound_crawl_request_failures_join_same_groups_through_occurrence_value() {
    let mut acc = ErrorGroupAccumulator::new();
    acc.push(FailureOccurrence {
        key: ErrorGroupKey {
            error_code: "handler_failed".to_owned(),
            operation: "crawl.request".to_owned(),
            target: Some("product_detail".to_owned()),
            url_pattern: normalize_url_pattern("https://shop.example/p/101"),
        },
        run_id: mk_run_id("crawl-1"),
        timestamp: "2026-12-30T10:00:01Z".to_owned(),
        order: 1,
        example: OccurrenceExample::Available(sample_example(
            "crawl-1",
            1,
            "2026-12-30T10:00:01Z",
            "https://shop.example/p/101",
        )),
    });
    acc.push(FailureOccurrence {
        key: ErrorGroupKey {
            error_code: "handler_failed".to_owned(),
            operation: "crawl.request".to_owned(),
            target: Some("product_detail".to_owned()),
            url_pattern: normalize_url_pattern("https://shop.example/p/deadbeef"),
        },
        run_id: mk_run_id("crawl-1"),
        timestamp: "2026-12-30T10:00:02Z".to_owned(),
        order: 2,
        example: OccurrenceExample::Available(sample_example(
            "crawl-1",
            2,
            "2026-12-30T10:00:02Z",
            "https://shop.example/p/deadbeef",
        )),
    });

    let groups = acc.finish();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].count, 2);
    assert_eq!(groups[0].target.as_deref(), Some("product_detail"));
    assert_eq!(
        groups[0].url_pattern.as_deref(),
        Some("https://shop.example/p/{id}")
    );
}
