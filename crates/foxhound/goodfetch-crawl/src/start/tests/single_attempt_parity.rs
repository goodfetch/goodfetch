//! Single-attempt execution parity tests for `crawl.run_handler` and
//! `crawl.run_hook` (Spec #5186, ticket #5194): shared Crawl preflight,
//! canonical `HandOver` construction, `delivery::attempt` page/tier parity,
//! and browser page-stage `secret_headers` delivery.

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{CallContext, CallError};
use goodfetch_fetch_tier::FetchTiers;
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BeforeNavigate, BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, HandlerPages,
    ObservedResponse, Opening, OwnFetch, PageOpening, PageValue, PooledSession, ResponseObserver,
    ServedFormatsAhead,
};
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::scripted_browser::{ScriptedBrowserPages, ScriptedPageResponse};
use super::{Reply, default_dependencies};
use crate::sync::Mutex;

fn refusal_code(answer: &Value) -> Value {
    answer["error"]["data"]["code"].clone()
}

struct InspectingBrowserPages {
    inner: ScriptedBrowserPages,
    tiers: FetchTiers,
    observer_present: Mutex<Vec<bool>>,
    secret_headers: Mutex<Vec<BTreeMap<String, SecretHeader>>>,
}

impl InspectingBrowserPages {
    fn new(tiers: FetchTiers) -> Self {
        Self {
            inner: ScriptedBrowserPages::new(|url| {
                ScriptedPageResponse::html(
                    url,
                    200,
                    "<!doctype html><html><body><h1>Shop</h1></body></html>",
                )
            }),
            tiers,
            observer_present: Mutex::new(Vec::new()),
            secret_headers: Mutex::new(Vec::new()),
        }
    }

    fn record_opening(&self, run_id: &RunId, pooled: &PooledSession, own: &OwnFetch<'_>) {
        if let Some(attempt) = own.attempt {
            let opening = PageOpening::Own(attempt);
            let observer = HandlerPages::observer(&self.tiers, run_id, &pooled.id, opening);
            self.observer_present.lock().push(observer.is_some());
            let secrets =
                HandlerPages::own_secret_headers(&self.tiers, run_id, &pooled.id, opening);
            self.secret_headers.lock().push(secrets);
        }
    }
}

impl BrowserPages for InspectingBrowserPages {
    fn open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.record_opening(run_id, pooled, &own);
        self.inner.open(run_id, pooled, own, context)
    }

    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.record_opening(run_id, pooled, &own);
        self.inner
            .open_with_before_navigation(run_id, pooled, own, before_navigate, context)
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        self.inner.close(page_id)
    }

    fn retire<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a SessionId,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        self.inner.retire(run_id, pooled, context)
    }

    fn fetch<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        value: PageValue,
        request: &'a EngineFetch,
        context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        self.inner.fetch(run_id, pooled, value, request, context)
    }

    fn document_request<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        self.inner.document_request(run)
    }

    fn certificate_exception<'a>(
        &'a self,
        page_id: &'a PageId,
        host: &'a str,
    ) -> Opening<'a, Option<ExceptionUsed>> {
        self.inner.certificate_exception(page_id, host)
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: Value,
        cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        self.inner
            .read(page_id, function, argument, cosmetic, operation)
    }

    fn formats<'a>(
        &'a self,
        page_id: &'a PageId,
        request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        self.inner.formats(page_id, request)
    }

    fn served_formats<'a>(
        &'a self,
        run: &'a BrowserRun,
        request: FormatsRequest,
        label: Option<goodfetch_fetch_tier::BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        self.inner.served_formats(run, request, label)
    }

    fn prepare_served_formats(&self, run: &BrowserRun) {
        self.inner.prepare_served_formats(run);
    }

    fn classify(&self, response: &PageResponse, markup: &str) -> Option<Block> {
        self.inner.classify(response, markup)
    }
}

fn call_rpc_with(
    engine: &goodfetch_engine::Engine,
    method: &str,
    params: Value,
    mut handler: impl FnMut(&Value) -> Reply,
) -> (Value, Vec<Value>, Vec<Value>) {
    let env = TestEnv::new();
    goodfetch_test_support::runtime().block_on(async {
        let dependencies = default_dependencies(&env, RunStateOptions::default());
        let (network, dialer) = transport::in_memory();
        let client_fut = async {
            let mut client = super::Client::dialed(&dialer).await;
            let hello = client
                .call(
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "cli",
                        "needs": "foxhound",
                        "product_version": "1.4.0",
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert_eq!(hello["result"]["product"], "foxhound", "{hello}");
            let reply = client.call(method, params, &mut handler).await;
            let dispatched = client.handled.clone();
            let replies = client.replies.clone();
            client.close().await;
            (reply, dispatched, replies)
        };
        let (server, outcome) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies),
            client_fut,
        );
        server.unwrap();
        outcome
    })
}

fn call_rpc(method: &str, params: Value) -> Value {
    let engine = super::engine();
    call_rpc_with(&engine, method, params, |_| Reply::Records(Vec::new())).0
}

fn ok_html_response() -> Value {
    json!({
        "status": 200,
        "headers": { "content-type": "text/html" },
        "body": "<html><body><h1>Shop</h1></body></html>",
    })
}

/// Both `crawl.run_handler` and `crawl.run_hook` enforce `check_analysis_budget`
/// through the shared Crawl preflight module (Spec #5186, #5194).
#[test]
fn single_attempt_operations_enforce_analysis_budget_preflight() {
    let handler_reply = call_rpc(
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "settings": { "crawl": { "analysis": { "budget_scope": "all_bodies" } } },
            "response": ok_html_response(),
        }),
    );
    assert_eq!(
        refusal_code(&handler_reply),
        json!("setting_invalid"),
        "crawl.run_handler must enforce check_analysis_budget: {handler_reply}"
    );

    let hook_reply = call_rpc(
        "crawl.run_hook",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "hooks": [{ "name": "tag", "stage": "before_request" }],
            "hook": "tag",
            "settings": { "crawl": { "analysis": { "budget_scope": "all_bodies" } } },
        }),
    );
    assert_eq!(
        refusal_code(&hook_reply),
        json!("setting_invalid"),
        "crawl.run_hook must enforce check_analysis_budget: {hook_reply}"
    );
}

/// `crawl.run_handler` compiles and validates `fetch.kept_responses.urls` patterns
/// and enforces `fetch.strict_http` conflicts in preflight, while honoring
/// ADR 0110's test-mode rule that non-strict forced `http` or `browser_fetch`
/// Labels carrying `fetch.kept_responses.urls` are not rejected at preflight.
#[test]
fn run_handler_preflight_validates_kept_responses_patterns_and_honors_adr_0110() {
    // Invalid regex in Run-level `fetch.kept_responses.urls` fails preflight
    // even when `fetch.strict_http` is false.
    let bad_run_pattern = call_rpc(
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "settings": {
                "fetch": {
                    "kept_responses": {
                        "urls": [{ "kind": "regex", "pattern": "[unclosed" }]
                    }
                }
            },
            "response": ok_html_response(),
        }),
    );
    assert_eq!(
        refusal_code(&bad_run_pattern),
        json!("pattern_unsupported"),
        "invalid Run-level fetch.kept_responses.urls must fail preflight: {bad_run_pattern}"
    );

    // Invalid regex in Label-level `fetch.kept_responses.urls` also fails preflight.
    let bad_label_pattern = call_rpc(
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": {
                "item": {
                    "settings": {
                        "fetch": {
                            "kept_responses": {
                                "urls": [{ "kind": "regex", "pattern": "[unclosed" }]
                            }
                        }
                    }
                }
            },
            "response": ok_html_response(),
        }),
    );
    assert_eq!(
        refusal_code(&bad_label_pattern),
        json!("pattern_unsupported"),
        "invalid Label-level fetch.kept_responses.urls must fail preflight: {bad_label_pattern}"
    );

    // `fetch.strict_http: true` + `fetch.kept_responses.urls` fails preflight.
    let strict_conflict = call_rpc(
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "settings": {
                "fetch": {
                    "strict_http": true,
                    "kept_responses": { "urls": ["**/api/**"] }
                }
            },
            "response": ok_html_response(),
        }),
    );
    assert_eq!(
        refusal_code(&strict_conflict),
        json!("setting_not_applicable"),
        "fetch.strict_http + fetch.kept_responses.urls must fail preflight: {strict_conflict}"
    );

    // Non-strict forced `http` Label with valid `fetch.kept_responses.urls`
    // passes preflight per ADR 0110 (let in-attempt reads report `browser_required`).
    let forced_http_ok = call_rpc(
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": {
                "item": {
                    "settings": {
                        "fetch": {
                            "tier": "http",
                            "kept_responses": { "urls": ["**/api/**"] }
                        }
                    }
                }
            },
            "response": ok_html_response(),
        }),
    );
    assert!(
        forced_http_ok.get("error").is_none(),
        "non-strict forced http Label with fetch.kept_responses.urls must pass preflight (ADR 0110): {forced_http_ok}"
    );
}

/// `crawl.run_hook` enforces `hooks::validate` in shared preflight: duplicate
/// Hook names fail with `hook_duplicate`, and navigation Hooks whose target
/// Labels all force a non-navigating tier fail with `hook_ineffective`.
#[test]
fn run_hook_preflight_validates_declared_hooks() {
    let duplicate = call_rpc(
        "crawl.run_hook",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "hooks": [
                { "name": "dup", "stage": "before_request" },
                { "name": "dup", "stage": "after_response" }
            ],
            "hook": "dup",
        }),
    );
    assert_eq!(
        refusal_code(&duplicate),
        json!("hook_duplicate"),
        "duplicate Hook names must fail crawl.run_hook preflight: {duplicate}"
    );

    let ineffective_nav = call_rpc(
        "crawl.run_hook",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": {
                "item": { "settings": { "fetch": { "tier": "http" } } }
            },
            "hooks": [
                { "name": "preNav", "stage": "before_navigation", "labels": ["item"] }
            ],
            "hook": "preNav",
        }),
    );
    assert_eq!(
        refusal_code(&ineffective_nav),
        json!("hook_ineffective"),
        "navigation Hook on forced http Label must fail crawl.run_hook preflight: {ineffective_nav}"
    );
}

fn html_response(html: &str) -> Value {
    json!({
        "status": 200,
        "headers": { "content-type": "text/html" },
        "body": html,
    })
}

fn kept_responses_call(params: &Value) -> (&'static str, Value) {
    (
        "crawl_request.kept_responses",
        json!({
            "run_id": params["run_id"],
            "crawl_request_id": params["crawl_request"]["id"],
            "lease_epoch": params["lease_epoch"],
        }),
    )
}

/// With `fetch.kept_responses.urls` unset, `crawl_request.kept_responses`
/// inside `crawl.run_handler` returns `responses_not_kept` (Spec #5186, #5194).
#[test]
fn run_handler_kept_responses_returns_responses_not_kept_when_unset() {
    let engine = super::engine();

    let (unset_res, _, unset_replies) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "response": ok_html_response(),
        }),
        |params| {
            Reply::Calls(
                vec![kept_responses_call(params)],
                Box::new(Reply::Records(Vec::new())),
            )
        },
    );
    assert_eq!(
        unset_res["result"]["ended"]["kind"], "returned",
        "{unset_res}"
    );
    assert_eq!(
        refusal_code(&unset_replies[0]),
        json!("responses_not_kept"),
        "unset fetch.kept_responses.urls must return responses_not_kept: {unset_replies:?}"
    );
}

/// Under `auto` `http` with `fetch.kept_responses.urls`, calling
/// `crawl_request.kept_responses` inside `crawl.run_handler` escalates
/// (`ended: { kind: "escalated", call: "kept_responses" }`) (Spec #5186, #5194).
#[test]
fn run_handler_kept_responses_escalates_on_auto_http() {
    let engine = super::engine();

    let (auto_res, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": { "item": {} },
            "settings": { "fetch": { "kept_responses": { "urls": ["**/api/**"] } } },
            "response": ok_html_response(),
        }),
        |params| {
            Reply::Calls(
                vec![kept_responses_call(params)],
                Box::new(Reply::Records(Vec::new())),
            )
        },
    );
    assert_eq!(
        auto_res["result"]["ended"],
        json!({ "kind": "escalated", "call": "kept_responses" }),
        "auto http with fetch.kept_responses.urls must escalate: {auto_res}"
    );
}

/// Under forced `http` or `browser_fetch` with `fetch.kept_responses.urls`,
/// preflight passes (ADR 0110) and an in-attempt `crawl_request.kept_responses`
/// read fails with `browser_required` (Spec #5186, #5194).
#[rstest::rstest]
#[case::http("http")]
#[case::browser_fetch("browser_fetch")]
fn run_handler_kept_responses_requires_browser_on_forced_non_browser_tier(
    #[case] forced_tier: &str,
) {
    let engine = super::engine();

    let (forced_res, _, forced_replies) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "labels": {
                "item": {
                    "settings": {
                        "fetch": {
                            "tier": forced_tier,
                            "kept_responses": { "urls": ["**/api/**"] }
                        }
                    }
                }
            },
            "response": ok_html_response(),
        }),
        |params| {
            Reply::Calls(
                vec![kept_responses_call(params)],
                Box::new(Reply::Fails("browser_required", false)),
            )
        },
    );
    assert_eq!(
        refusal_code(&forced_replies[0]),
        json!("browser_required"),
        "forced {forced_tier} with fetch.kept_responses.urls must reply browser_required: {forced_replies:?}"
    );
    assert_eq!(
        forced_res["result"]["ended"]["kind"], "failed",
        "forced {forced_tier} propagating browser_required must end failed: {forced_res}"
    );
    assert_eq!(
        forced_res["result"]["ended"]["error"]["code"], "browser_required",
        "{forced_res}"
    );
}

/// On the `browser` tier with `fetch.kept_responses.urls`, `crawl.run_handler`
/// attaches a `KeptResponses` collector from canonical `HandOver.kept_config`
/// and returns matching subresource responses via `crawl_request.kept_responses`
/// (Spec #5186, #5194).
#[test]
fn run_handler_kept_responses_captures_matching_subresources_on_browser_tier() {
    let tiers = super::tiers();
    let browser = Arc::new(InspectingBrowserPages::new(tiers.clone()));
    tiers.open_scripted_browser(Arc::clone(&browser) as Arc<dyn BrowserPages>);
    let browser_engine = super::engine_with(tiers.clone());
    let tiers_for_handler = tiers.clone();

    let (browser_res, _, browser_replies) = call_rpc_with(
        &browser_engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "tier": "browser",
            "labels": { "item": {} },
            "settings": { "fetch": { "kept_responses": { "urls": ["**/api/**"] } } },
            "response": ok_html_response(),
        }),
        move |params| {
            let page_id = PageId(params["page_id"].as_str().unwrap().to_owned());
            let kept = tiers_for_handler
                .browser_kept_responses(&page_id)
                .expect("browser tier with fetch.kept_responses.urls must bind KeptResponses");
            let api_headers = vec![("content-type".to_owned(), "application/json".to_owned())];
            let api_body = br#"{"items":[1,2]}"#;
            ResponseObserver::on_response(
                &kept,
                &ObservedResponse {
                    page_id: &page_id,
                    request_id: "sub-api-1",
                    url: "https://shop.test/api/items",
                    method: "GET",
                    request_headers: &[],
                    request_body: None,
                    resource_type: "fetch",
                    is_main_frame_document: false,
                    from_the_network: true,
                    body_length: api_body.len(),
                    status: 200,
                    status_text: "OK",
                    headers: &api_headers,
                    from_service_worker: false,
                },
                Some(api_body),
            );
            ResponseObserver::on_response(
                &kept,
                &ObservedResponse {
                    page_id: &page_id,
                    request_id: "sub-img-2",
                    url: "https://shop.test/static/logo.png",
                    method: "GET",
                    request_headers: &[],
                    request_body: None,
                    resource_type: "image",
                    is_main_frame_document: false,
                    from_the_network: true,
                    body_length: 4,
                    status: 200,
                    status_text: "OK",
                    headers: &[],
                    from_service_worker: false,
                },
                Some(b"png!"),
            );
            Reply::Calls(
                vec![kept_responses_call(params)],
                Box::new(Reply::Records(Vec::new())),
            )
        },
    );
    assert_eq!(
        browser_res["result"]["ended"]["kind"], "returned",
        "{browser_res}"
    );
    assert_eq!(
        *browser.observer_present.lock(),
        vec![true],
        "browser opening must register a kept-responses observer"
    );
    let captured = browser_replies[0]["result"]["responses"]
        .as_array()
        .expect("crawl_request.kept_responses must return responses array");
    assert_eq!(
        captured.len(),
        1,
        "only matching /api/ response kept: {captured:?}"
    );
    assert_eq!(captured[0]["url"], "https://shop.test/api/items");
    assert_eq!(captured[0]["status"], 200);
}

/// `crawl.run_handler` evaluates Run-level and Label-level `session.page_check`
/// on document tiers through `delivery::attempt`, escalating under `auto`,
/// failing with `page_check_failed` on forced `http`, and classifying
/// `noindex` failures as `blocked(decoy)` (Spec #5186, #5194).
#[test]
fn run_handler_enforces_session_page_check_on_document_tier_for_run_and_label_overrides() {
    let engine = super::engine();
    let run_check = json!({
        "session": {
            "page_check": {
                "expected_page": { "kind": "css", "selector": ".product-title" }
            }
        }
    });

    // Run-level page_check on `auto` `http`: missing selector escalates `"page_check"`.
    let (escalated, handled, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": { "item": {} },
            "settings": run_check,
            "response": html_response("<html><body><h1>Loading...</h1></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        escalated["result"]["ended"],
        json!({ "kind": "escalated", "call": "page_check" }),
        "{escalated}"
    );
    assert!(
        handled.is_empty(),
        "handler must not run when page_check escalates"
    );

    // Run-level page_check on `auto` `http`: matching selector passes to handler.
    let (passed, handled, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": { "item": {} },
            "settings": run_check,
            "response": html_response("<html><body><h1 class=\"product-title\">Widget</h1></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(passed["result"]["ended"]["kind"], "returned", "{passed}");
    assert_eq!(handled.len(), 1);

    // Forced `http` missing selector -> `failed(page_check_failed)`.
    let (forced_fail, handled, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": { "item": { "settings": { "fetch": { "tier": "http" } } } },
            "settings": run_check,
            "response": html_response("<html><body><p>shell</p></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        forced_fail["result"]["ended"]["kind"], "failed",
        "{forced_fail}"
    );
    assert_eq!(
        forced_fail["result"]["ended"]["error"]["code"], "page_check_failed",
        "{forced_fail}"
    );
    assert_eq!(handled, Vec::<Value>::new());

    // Forced `http` missing selector + `<meta name="robots" content="noindex">` -> `blocked(decoy)`.
    let (decoy_blocked, handled, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": { "item": { "settings": { "fetch": { "tier": "http" } } } },
            "settings": run_check,
            "response": html_response(
                "<html><head><meta name=\"robots\" content=\"noindex\"></head><body><p>decoy</p></body></html>"
            ),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        decoy_blocked["result"]["ended"],
        json!({ "kind": "blocked", "cause": "decoy" }),
        "{decoy_blocked}"
    );
    assert_eq!(handled, Vec::<Value>::new());

    // Label-level `session.page_check` overrides Run-level check.
    let label_override = json!({
        "item": {
            "settings": {
                "session": {
                    "page_check": {
                        "expected_page": { "kind": "css", "selector": ".special" }
                    }
                }
            }
        }
    });
    let (label_escalated, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": label_override,
            "settings": run_check,
            "response": html_response("<html><body><h1 class=\"product-title\">Run only</h1></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        label_escalated["result"]["ended"],
        json!({ "kind": "escalated", "call": "page_check" }),
        "Label page_check must override Run page_check: {label_escalated}"
    );

    let (label_passed, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": label_override,
            "settings": run_check,
            "response": html_response("<html><body><div class=\"special\">OK</div></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        label_passed["result"]["ended"]["kind"], "returned",
        "{label_passed}"
    );

    // Label-level `session.page_check: { off: true }` disables Run-level check.
    let (label_off, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://shop.test/item/1",
            "label": "item",
            "labels": {
                "item": { "settings": { "session": { "page_check": { "off": true } } } }
            },
            "settings": run_check,
            "response": html_response("<html><body><p>no selector</p></body></html>"),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        label_off["result"]["ended"]["kind"], "returned",
        "{label_off}"
    );
}

fn engine_with_ephemeral_hand_over_inspector() -> goodfetch_engine::Engine {
    use goodfetch_engine::{Channel, Composition, Contribution, Engine, Handler, Identity};
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::foxhound::crawl::LabelDeclaration;

    const INSPECT_HAND_OVER: Operation = Operation {
        name: "test.inspect_ephemeral_hand_over",
        description: "Test-only: builds canonical single-attempt HandOver and returns typed fields.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    let tiers = super::tiers();
    let crawls = crate::serving::Crawls::default();
    Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        },
        &Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_session_pool::contribution())
            .with(goodfetch_dataset::contribution(crate::url_of))
            .with(crate::start::contribution(
                tiers.clone(),
                goodfetch_sink::Sinks::new(),
            ))
            .with(
                Contribution::new("test-inspect-ephemeral-hand-over").with_handler(Handler::new(
                    &INSPECT_HAND_OVER,
                    move |params: Value, context: CallContext| {
                        let tiers = tiers.clone();
                        let crawls = crawls.clone();
                        async move {
                            let url = params["url"].as_str().unwrap();
                            let raw_settings = params["settings"].as_object().unwrap();
                            let label_decl = LabelDeclaration::default();
                            let labels = BTreeMap::from([("item".to_owned(), label_decl.clone())]);
                            let datasets_map = BTreeMap::new();
                            let setup = crate::ephemeral::prepare_ephemeral_setup(
                                &context,
                                url,
                                &labels,
                                &datasets_map,
                                None,
                                "item",
                                &label_decl,
                                None,
                                None,
                                raw_settings,
                            )
                            .await?;
                            let attached_replay = crate::ephemeral::open_handler_replay(
                                "crawl.run_handler",
                                None,
                                None,
                                setup.settings.resolved(),
                                &context,
                            )
                            .await?;
                            let started = crate::ephemeral::start_ephemeral_run(
                                crate::ephemeral::EphemeralRunArgs {
                                    context: &context,
                                    crawls: &crawls,
                                    settings: &setup.settings,
                                    labels: &labels,
                                    datasets: &setup.datasets,
                                    invariants: &setup.invariants,
                                    request_id: "inspect-1",
                                    url,
                                    parsed_url: &setup.parsed_url,
                                    label: "item",
                                    attempt_num: 1,
                                    depth: 0,
                                    effects: &BTreeMap::new(),
                                    attached_replay,
                                    operation: "test.inspect_ephemeral_hand_over",
                                },
                            )
                            .await?;
                            let domain_key = crate::ephemeral::build_ephemeral_hand_over(
                                &started.run,
                                &context,
                                &tiers,
                                &started.opened,
                                &setup.settings,
                                &setup.declared_labels,
                                "item",
                                "inspect-1",
                                &setup.parsed_url,
                                BTreeMap::new(),
                                "test.inspect_ephemeral_hand_over",
                            )
                            .await
                            .map(|ephemeral| ephemeral.hand_over.domain_key.clone());
                            started.run_guard.close().await;
                            Ok(json!({ "domain_key": domain_key? }))
                        }
                    },
                )),
            ),
    )
    .unwrap()
}

/// Canonical single-attempt `HandOver` construction derives `HandOver.domain_key`
/// via `DomainKeys::of` (`of_run.keys.key(url)`), respecting both
/// `crawl.domain_keys` overrides and PSL registrable domains (Spec #5186, #5194).
#[rstest::rstest]
#[case::custom_override(
    json!({ "crawl": { "domain_keys": { "sub.shop.test": "custom-shop-key" } } }),
    "custom-shop-key"
)]
#[case::psl_default(json!({}), "shop.test")]
fn run_handler_applies_crawl_domain_keys_override_to_hand_over(
    #[case] settings: Value,
    #[case] expected_domain_key: &str,
) {
    let engine = engine_with_ephemeral_hand_over_inspector();
    let (res, _, _) = call_rpc_with(
        &engine,
        "test.inspect_ephemeral_hand_over",
        json!({
            "url": "https://sub.shop.test/items",
            "settings": settings,
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        res["result"]["domain_key"],
        json!(expected_domain_key),
        "single-attempt HandOver.domain_key mismatch: {res}"
    );
}

/// `crawl.run_hook` applies `params.secret_headers` to `HandOver` via
/// `HandOver::with_secret_headers` on all browser page stages
/// (`before_navigation`, `after_navigation`, `page_ready`) (Spec #5186, #5194).
#[rstest::rstest]
#[case::before_navigation("preNav", "before_navigation")]
#[case::after_navigation("afterNav", "after_navigation")]
#[case::page_ready("ready", "page_ready")]
fn run_hook_delivers_secret_headers_on_browser_page_stages(
    #[case] name: &str,
    #[case] stage: &str,
) {
    let tiers = super::tiers();
    let browser = Arc::new(InspectingBrowserPages::new(tiers.clone()));
    tiers.open_scripted_browser(Arc::clone(&browser) as Arc<dyn BrowserPages>);
    let engine = super::engine_with(tiers);

    let (res, _, _) = call_rpc_with(
        &engine,
        "crawl.run_hook",
        json!({
            "url": "https://shop.test/items",
            "label": "item",
            "tier": "browser",
            "labels": { "item": {} },
            "hooks": [{ "name": name, "stage": stage }],
            "hook": name,
            "secret_headers": {
                "Authorization": {
                    "form": "value",
                    "placeholder": "api_token",
                    "prefix": "Bearer "
                }
            },
            "response": ok_html_response(),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        res["result"]["ended"]["kind"], "answered",
        "crawl.run_hook stage={stage} must answer cleanly: {res}"
    );

    let expected = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretHeader::Value {
            placeholder: "api_token".to_owned(),
            prefix: Some("Bearer ".to_owned()),
        },
    )]);
    let observed = browser.secret_headers.lock().clone();
    assert_eq!(
        observed,
        vec![expected],
        "crawl.run_hook browser stage={stage} must deliver secret_headers on HandOver"
    );
}
