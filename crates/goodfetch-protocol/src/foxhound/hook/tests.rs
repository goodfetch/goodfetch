use rstest::rstest;
use serde_json::json;

use super::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookHandleParams, CrawlHookStage,
    HookDuplicateDetails, HookIneffectiveDetails, HookPageRef, HookUnknownDetails,
    closest_hook_name,
};
use crate::catalog::Product;
use crate::entries::MODULES;
use crate::foxhound::crawl::{CrawlRequest, CrawlStartParams, PushedRecord};
use crate::foxhound::frontier::HttpMethod;
use crate::page::{PageId, SessionId};
use crate::run::RunId;

#[rstest]
#[case::duplicate("hook_duplicate", Product::Collie)]
#[case::ineffective("hook_ineffective", Product::Foxhound)]
#[case::failed_also_by_a_collie_script_hook("hook_failed", Product::Collie)]
#[case::undeclared("hook_undeclared", Product::Foxhound)]
#[case::unknown("hook_unknown", Product::Foxhound)]
fn each_hook_code_is_declared_once_in_the_smallest_product_that_raises_it(
    #[case] name: &str,
    #[case] expected: Product,
) {
    let declared: Vec<_> = MODULES
        .into_iter()
        .flat_map(|entries| {
            entries
                .error_codes
                .iter()
                .filter(|code| code.name == name)
                .map(|_| Product::of_module(entries.defined_in))
        })
        .collect();

    assert_eq!(
        declared,
        [expected],
        "`{name}` is declared in these Products"
    );
}

#[test]
fn hook_duplicate_names_the_hook_and_its_stage() {
    let details = HookDuplicateDetails {
        hook: "addToken".to_owned(),
        stage: "before_request".to_owned(),
    };

    assert_eq!(
        serde_json::to_value(&details).unwrap(),
        json!({ "hook": "addToken", "stage": "before_request" })
    );
}

#[test]
fn hook_ineffective_names_the_hook_and_its_stage() {
    let details = HookIneffectiveDetails {
        hook: "before_navigation#1".to_owned(),
        stage: "before_navigation".to_owned(),
    };

    assert_eq!(
        serde_json::to_value(&details).unwrap(),
        json!({ "hook": "before_navigation#1", "stage": "before_navigation" })
    );
}

#[rstest]
#[case::closest("addTokn", &["other", "addToken"], json!({ "hook": "addTokn", "closest": "addToken" }))]
#[case::none_held("addTokn", &[], json!({ "hook": "addTokn", "closest": null }))]
#[case::lexical_tie("cot", &["cut", "cat"], json!({ "hook": "cot", "closest": "cat" }))]
#[case::characters("a", &["zz", "星"], json!({ "hook": "a", "closest": "星" }))]
#[case::distant("unrelated", &["x"], json!({ "hook": "unrelated", "closest": "x" }))]
fn hook_unknown_names_the_hook_asked_for_and_the_closest(
    #[case] asked: &str,
    #[case] candidates: &[&str],
    #[case] expected: serde_json::Value,
) {
    let details = HookUnknownDetails {
        hook: asked.to_owned(),
        closest: closest_hook_name(asked, candidates.iter().copied()).map(str::to_owned),
    };

    assert_eq!(serde_json::to_value(&details).unwrap(), expected);
}

#[test]
fn a_hook_call_is_a_handler_request_only_foxhound_sends() {
    let declared: Vec<_> = MODULES
        .into_iter()
        .filter(|entries| {
            entries
                .handler_requests
                .iter()
                .any(|request| request.name == CRAWL_HOOK_HANDLE.name)
        })
        .map(|entries| Product::of_module(entries.defined_in))
        .collect();

    assert_eq!(declared, [Product::Foxhound]);
}

#[test]
fn a_crawl_declares_its_hooks_in_order_with_their_stage_and_scope() {
    let params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "https://example.com/", "label": "list" }],
        "hooks": [
            { "name": "stamp", "stage": "before_record_commit", "datasets": ["products"] },
            { "name": "sign", "stage": "before_request", "labels": ["detail"] },
        ],
    }))
    .unwrap();

    assert_eq!(
        params.hooks,
        [
            CrawlHookDeclaration {
                name: "stamp".to_owned(),
                stage: CrawlHookStage::BeforeRecordCommit,
                labels: None,
                datasets: Some(vec!["products".to_owned()]),
            },
            CrawlHookDeclaration {
                name: "sign".to_owned(),
                stage: CrawlHookStage::BeforeRequest,
                labels: Some(vec!["detail".to_owned()]),
                datasets: None,
            },
        ]
    );
}

#[rstest]
#[case::before_request(CrawlHookStage::BeforeRequest, "before_request")]
#[case::after_response(CrawlHookStage::AfterResponse, "after_response")]
#[case::before_navigation(CrawlHookStage::BeforeNavigation, "before_navigation")]
#[case::after_navigation(CrawlHookStage::AfterNavigation, "after_navigation")]
#[case::page_ready(CrawlHookStage::PageReady, "page_ready")]
#[case::before_record_commit(CrawlHookStage::BeforeRecordCommit, "before_record_commit")]
fn each_stage_of_a_hook_in_code_keeps_the_catalogs_name(
    #[case] stage: CrawlHookStage,
    #[case] name: &str,
) {
    assert_eq!(serde_json::to_value(&stage).unwrap(), json!(name));
    assert_eq!(stage.as_str(), name);
}

#[test]
fn a_record_stage_call_names_the_hook_its_request_and_the_record() {
    let params = CrawlHookHandleParams {
        run_id: RunId::parse("run-1").unwrap(),
        hook: "stamp".to_owned(),
        stage: CrawlHookStage::BeforeRecordCommit,
        crawl_request: CrawlRequest {
            id: "r1".to_owned(),
            url: "https://example.com/".to_owned(),
            label: "detail".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            body: None,
            headers: std::collections::BTreeMap::new(),
        },
        attempt: 1,
        lease_epoch: 3,
        record: Some(PushedRecord {
            dataset: "products".to_owned(),
            data: crate::foxhound::dataset::RecordData::of(&json!({ "name": "Kettle" })).unwrap(),
        }),
        secret_headers: std::collections::BTreeMap::new(),
        tier: None,
        previous_error: None,
        response: None,
        page: None,
    };

    assert_eq!(
        serde_json::to_value(&params).unwrap(),
        json!({
            "run_id": "run-1",
            "hook": "stamp",
            "stage": "before_record_commit",
            "crawl_request": {
                "id": "r1",
                "url": "https://example.com/",
                "label": "detail",
                "depth": 0,
                "method": "GET",
            },
            "attempt": 1,
            "lease_epoch": 3,
            "record": { "dataset": "products", "data": { "name": "Kettle" } },
        })
    );
}

#[test]
fn a_page_stage_call_pairs_page_id_and_session_id_in_hook_page_ref() {
    let params = CrawlHookHandleParams {
        run_id: RunId::parse("run-1").unwrap(),
        hook: "ready".to_owned(),
        stage: CrawlHookStage::PageReady,
        crawl_request: CrawlRequest {
            id: "r1".to_owned(),
            url: "https://example.com/".to_owned(),
            label: "detail".to_owned(),
            payload: None,
            depth: 0,
            method: HttpMethod::get(),
            body: None,
            headers: std::collections::BTreeMap::new(),
        },
        attempt: 1,
        lease_epoch: 3,
        record: None,
        secret_headers: std::collections::BTreeMap::new(),
        tier: None,
        previous_error: None,
        response: None,
        page: Some(HookPageRef {
            page_id: PageId("p-1".to_owned()),
            session_id: SessionId("s-1".to_owned()),
        }),
    };

    let wire = serde_json::to_value(&params).unwrap();
    assert_eq!(
        wire["page"],
        json!({ "page_id": "p-1", "session_id": "s-1" })
    );
    assert!(wire.get("page_id").is_none());
    let round_tripped: CrawlHookHandleParams = serde_json::from_value(wire).unwrap();
    assert_eq!(round_tripped, params);
}

/// A program keeps the stage a newer engine asks a Hook at, as received
/// (ADR 0079), and writes it back unchanged.
#[test]
fn a_hook_call_at_a_stage_this_reader_does_not_know_keeps_it() {
    let sent = json!({
        "run_id": "run-1",
        "hook": "stamp",
        "stage": "a_newer_stage",
        "crawl_request": {
            "id": "r1",
            "url": "https://example.com/",
            "label": "detail",
            "depth": 0,
            "method": "GET",
        },
        "attempt": 1,
        "lease_epoch": 3,
    });

    let params: CrawlHookHandleParams = serde_json::from_value(sent.clone()).expect("it reads");

    assert_eq!(
        (
            params.stage.as_str(),
            serde_json::to_value(&params).unwrap()
        ),
        ("a_newer_stage", sent)
    );
}

/// A declaration is a request, which ADR 0079's keeping of a newer engine's
/// values does not cover: an engine refuses a stage it does not know
/// instead of declaring a Hook that never runs.
#[test]
fn a_hook_declared_at_a_stage_this_reader_does_not_know_is_refused() {
    let declared = serde_json::from_value::<CrawlHookDeclaration>(
        json!({ "name": "sign", "stage": "a_newer_stage" }),
    );

    assert!(declared.is_err());
}

#[test]
fn a_hook_declared_at_a_stage_this_reader_knows_reads() {
    let declared: CrawlHookDeclaration =
        serde_json::from_value(json!({ "name": "sign", "stage": "before_request" }))
            .expect("a known stage reads");

    assert_eq!(declared.stage, CrawlHookStage::BeforeRequest);
}

#[test]
fn crawl_secret_headers_allow_authorization_placeholder_and_refuse_other_forbidden_headers() {
    use super::is_allowed_crawl_secret_header;
    use crate::page::request::SecretHeader;

    let bearer = SecretHeader::Value {
        placeholder: "api_token".to_owned(),
        prefix: Some("Bearer ".to_owned()),
    };
    let bare = SecretHeader::Value {
        placeholder: "api_token".to_owned(),
        prefix: None,
    };
    let empty_prefix = SecretHeader::Value {
        placeholder: "api_token".to_owned(),
        prefix: Some(String::new()),
    };
    let bad_prefix = SecretHeader::Value {
        placeholder: "api_token".to_owned(),
        prefix: Some("Bearer literal ".to_owned()),
    };
    let no_space = SecretHeader::Value {
        placeholder: "api_token".to_owned(),
        prefix: Some("Bearer".to_owned()),
    };
    let basic = SecretHeader::Basic {
        username: "user".to_owned(),
        placeholder: "api_token".to_owned(),
    };

    assert!(is_allowed_crawl_secret_header("Authorization", &bearer));
    assert!(is_allowed_crawl_secret_header("authorization", &bare));
    assert!(is_allowed_crawl_secret_header(
        "Authorization",
        &empty_prefix
    ));
    assert!(is_allowed_crawl_secret_header("X-Api-Key", &bearer));
    assert!(!is_allowed_crawl_secret_header(
        "Authorization",
        &bad_prefix
    ));
    assert!(!is_allowed_crawl_secret_header("Authorization", &no_space));
    assert!(!is_allowed_crawl_secret_header("Authorization", &basic));
    assert!(!is_allowed_crawl_secret_header("Cookie", &bare));
    assert!(!is_allowed_crawl_secret_header("Host", &bare));
    assert!(!is_allowed_crawl_secret_header(
        "Proxy-Authorization",
        &bearer
    ));
    assert!(!is_allowed_crawl_secret_header(
        "X-HTTP-Method-Override",
        &bare
    ));
}
