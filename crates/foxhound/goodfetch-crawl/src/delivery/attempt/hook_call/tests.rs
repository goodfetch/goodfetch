use goodfetch_protocol::foxhound::crawl::{CrawlRequest, PushedRecord};
use goodfetch_protocol::foxhound::dataset::RecordData;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::hook::{CrawlHookHandleParams, CrawlHookStage, HookPageRef};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{Answer, Calling, CallingPage, classify_rewrite_hop, raised};
use crate::delivery::failure::Why;

/// What a call sends, borrowed from the attempt, is written as
/// `crawl_hook.handle`'s params are, so the program reads it as them: with
/// its Record at the Record stage, and with none at a request's stage.
#[test]
fn a_hook_call_sends_crawl_hook_handles_params() {
    let at_record_stage = CrawlHookHandleParams {
        run_id: RunId::parse("run-1").unwrap(),
        hook: "stamp".to_owned(),
        stage: CrawlHookStage::BeforeRecordCommit,
        crawl_request: CrawlRequest {
            id: "r1".to_owned(),
            url: "https://example.com/".to_owned(),
            label: "detail".to_owned(),
            payload: Some(json!({ "page": 2 })),
            depth: 0,
            method: HttpMethod::get(),
            body: None,
            headers: std::collections::BTreeMap::new(),
        },
        attempt: 2,
        lease_epoch: 7,
        record: Some(PushedRecord {
            dataset: "products".to_owned(),
            data: RecordData::of(&json!({ "name": "Kettle" })).unwrap(),
        }),
        secret_headers: std::collections::BTreeMap::new(),
        tier: None,
        previous_error: None,
        response: None,
        page: None,
    };
    let at_request_stage = CrawlHookHandleParams {
        stage: CrawlHookStage::BeforeRequest,
        record: None,
        ..at_record_stage.clone()
    };
    let at_page_stage = CrawlHookHandleParams {
        stage: CrawlHookStage::PageReady,
        record: None,
        page: Some(HookPageRef {
            page_id: PageId("p-1".to_owned()),
            session_id: SessionId("s-1".to_owned()),
        }),
        ..at_record_stage.clone()
    };
    let calling = |params: &CrawlHookHandleParams| {
        serde_json::to_value(Calling {
            run_id: &params.run_id,
            hook: &params.hook,
            stage: &params.stage,
            crawl_request: &params.crawl_request,
            attempt: params.attempt,
            lease_epoch: params.lease_epoch,
            record: params.record.as_ref(),
            secret_headers: &params.secret_headers,
            tier: params.tier.as_ref(),
            previous_error: params.previous_error.as_ref(),
            response: params.response.as_ref(),
            page: params
                .page
                .as_ref()
                .map(|page| CallingPage::new(&page.page_id, &page.session_id)),
        })
        .unwrap()
    };

    assert_eq!(
        (
            calling(&at_record_stage),
            calling(&at_request_stage),
            calling(&at_page_stage),
        ),
        (
            serde_json::to_value(&at_record_stage).unwrap(),
            serde_json::to_value(&at_request_stage).unwrap(),
            serde_json::to_value(&at_page_stage).unwrap(),
        )
    );
}

fn details(value: Value) -> Map<String, Value> {
    let Value::Object(details) = value else {
        panic!("details are an object");
    };
    details
}

/// A Hook's failure becomes the attempt's `hook_failed`, naming the stage,
/// the Hook, the Label and the exception's type and message: the program's own
/// exception keeps what it says of itself and of the code it wraps, and is
/// retried as the handler's failures are; any wrapped code is retried by its
/// own catalog retryable flag (falling back to the wire flag for an unknown
/// code).
#[rstest]
#[case::own_exception(
    ("hook_failed", true),
    json!({ "exception_type": "TypeError", "exception_message": "no price", "exception_stack": "at stamp" }),
    json!({ "exception_type": "TypeError", "exception_message": "no price", "exception_stack": "at stamp", "wrapped_code": null }),
    true,
    "The `before_record_commit` Hook `stamp` failed with TypeError: no price",
    Why::Hook
)]
#[case::own_exception_as_a_handler_answers_it(
    ("handler_failed", true),
    json!({ "exception_type": "TypeError", "exception_message": "no price", "wrapped_code": "kv_conflict" }),
    json!({ "exception_type": "TypeError", "exception_message": "no price", "exception_stack": "", "wrapped_code": null }),
    true,
    "The `before_record_commit` Hook `stamp` failed with TypeError: no price",
    Why::Hook
)]
#[case::wrapped_retryable_code_uses_its_catalog_flag(
    ("hook_failed", false),
    json!({ "exception_type": "GoodfetchError", "exception_message": "gone", "wrapped_code": "proxy_unavailable" }),
    json!({ "exception_type": "GoodfetchError", "exception_message": "gone", "exception_stack": "", "wrapped_code": "proxy_unavailable" }),
    true,
    "The `before_record_commit` Hook `stamp` failed with GoodfetchError: gone",
    Why::Other
)]
#[case::wrapped_non_retryable_code_uses_its_catalog_flag(
    ("hook_failed", true),
    json!({ "exception_type": "SettingInvalidError", "exception_message": "bad", "wrapped_code": "setting_invalid" }),
    json!({ "exception_type": "SettingInvalidError", "exception_message": "bad", "exception_stack": "", "wrapped_code": "setting_invalid" }),
    false,
    "The `before_record_commit` Hook `stamp` failed with SettingInvalidError: bad",
    Why::Other
)]
#[case::wrapped_unknown_code_falls_back_to_wire_flag(
    ("hook_failed", false),
    json!({ "exception_type": "FutureError", "exception_message": "future", "wrapped_code": "future_code" }),
    json!({ "exception_type": "FutureError", "exception_message": "future", "exception_stack": "", "wrapped_code": "future_code" }),
    false,
    "The `before_record_commit` Hook `stamp` failed with FutureError: future",
    Why::Other
)]
#[case::another_code_wrapped(
    ("kv_conflict", false),
    json!({}),
    json!({ "exception_type": "kv_conflict", "exception_message": "the write lost", "exception_stack": "", "wrapped_code": "kv_conflict" }),
    false,
    "The `before_record_commit` Hook `stamp` failed with kv_conflict: the write lost",
    Why::Other
)]
fn a_hooks_failure_is_the_attempts_hook_failed(
    #[case] (code, retryable): (&str, bool),
    #[case] given: Value,
    #[case] expected: Value,
    #[case] expected_retryable: bool,
    #[case] expected_message: &str,
    #[case] why: Why,
) {
    let failure = raised(
        &CrawlHookStage::BeforeRecordCommit,
        ("stamp", "detail"),
        (code.to_owned(), retryable),
        "the write lost",
        &details(given),
    );

    let mut expected = details(expected);
    expected.insert("stage".to_owned(), json!("before_record_commit"));
    expected.insert("hook".to_owned(), json!("stamp"));
    expected.insert("label".to_owned(), json!("detail"));
    assert_eq!(
        (
            failure.why() == &why,
            failure.code.as_str(),
            failure.retryable,
            failure.message.as_str(),
            failure.details,
        ),
        (
            true,
            "hook_failed",
            expected_retryable,
            expected_message,
            expected
        )
    );
}

/// `before_request` URL rewrites fail closed whenever the Frontier rewrite
/// check returns an error: run-state closure or fencing ends the lease, and
/// storage/SQLite errors refuse under domain policy rather than allowing an
/// unverified URL through.
#[test]
fn check_rewritten_url_fails_closed_on_run_state_errors() {
    use goodfetch_engine::run_state::RunStateError;
    use goodfetch_protocol::foxhound::outcomes::SkipReason;

    let run_id = RunId::parse("run-1").unwrap();
    let url = goodfetch_frontier::Url::parse("https://other.test/secret").unwrap();

    assert!(matches!(
        classify_rewrite_hop(Err(RunStateError::Closed), url.clone(), &run_id, "rewrite"),
        Err(Answer::LeaseEnded)
    ));
    assert!(matches!(
        classify_rewrite_hop(
            Err(RunStateError::Fenced { held: 1, found: 2 }),
            url.clone(),
            &run_id,
            "rewrite"
        ),
        Err(Answer::LeaseEnded)
    ));
    assert!(matches!(
        classify_rewrite_hop(
            Err(RunStateError::Storage {
                path: std::path::PathBuf::from("run.db"),
                message: "disk full".to_owned(),
            }),
            url.clone(),
            &run_id,
            "rewrite"
        ),
        Err(Answer::Refused(SkipReason::DomainPolicy))
    ));
    assert_eq!(
        classify_rewrite_hop(Ok(goodfetch_frontier::Hop::Follow), url, &run_id, "rewrite")
            .ok()
            .as_ref()
            .map(goodfetch_frontier::ParsedUrl::as_str),
        Some("https://other.test/secret")
    );
}

#[test]
fn count_hook_wire_message_distinguishes_matched_and_unmatched_stages() {
    let work = goodfetch_counted_work::CountedWork::default();
    super::count_hook_wire_message(&work, true);
    assert_eq!(work.read(goodfetch_counted_work::Row::HookCalls), 1);
    assert_eq!(
        work.read(goodfetch_counted_work::Row::HookMessagesNoHook),
        0
    );
    super::count_hook_wire_message(&work, false);
    assert_eq!(work.read(goodfetch_counted_work::Row::HookCalls), 1);
    assert_eq!(
        work.read(goodfetch_counted_work::Row::HookMessagesNoHook),
        1
    );
}

/// Label-level `timeout.hook` builds a Run-layer `Deadline` with
/// `RunOrigin::Settings` (matching live `hooks::Hooks::new`), while Labels
/// without an override fall back to the Run's resolved `timeout.hook`.
#[test]
fn single_hook_deadline_marks_label_override_with_run_settings_origin() {
    use std::collections::BTreeMap;

    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_fetch_tier::LabelSettings;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::crawl::LabelDeclaration;
    use goodfetch_protocol::settings::{RunOrigin, SettingsLayer, TIMEOUT_HOOK};

    let mut item_settings = Map::new();
    item_settings.insert("timeout".to_owned(), json!({ "hook": 250 }));
    let labels = BTreeMap::from([
        (
            "item".to_owned(),
            LabelDeclaration {
                payload: None,
                settings: item_settings,
            },
        ),
        ("plain".to_owned(), LabelDeclaration::default()),
    ]);
    let label_settings = LabelSettings::of(&labels).unwrap();
    let layers = Layers {
        run: Values::read(
            SettingsLayer::Run,
            json!({ "timeout": { "hook": 1500 } }).as_object().unwrap(),
            Product::Foxhound,
        )
        .unwrap(),
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();

    assert_eq!(
        super::single_hook_deadline("item", &label_settings, &resolved),
        Some(Deadline::set(&TIMEOUT_HOOK, 250, RunOrigin::Settings))
    );
    assert_eq!(
        super::single_hook_deadline("plain", &label_settings, &resolved),
        Deadline::of(&resolved, &TIMEOUT_HOOK)
    );
}
