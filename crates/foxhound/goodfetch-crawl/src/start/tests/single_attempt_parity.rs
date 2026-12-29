//! Single-attempt execution parity tests for `crawl.run_handler` and
//! `crawl.run_hook` (Spec #5186, ticket #5194): shared Crawl preflight,
//! canonical `HandOver` construction, `delivery::attempt` page/tier parity,
//! and browser page-stage `secret_headers` delivery.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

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

fn refusal_code(answer: &Value) -> Value {
    answer["error"]["data"]["code"].clone()
}

#[expect(
    clippy::disallowed_types,
    reason = "in-memory test adapter records HandOver observations under plain locks, on no loom path"
)]
struct InspectingBrowserPages {
    inner: ScriptedBrowserPages,
    tiers: FetchTiers,
    gate_debugs: Mutex<Vec<String>>,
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
            gate_debugs: Mutex::new(Vec::new()),
            observer_present: Mutex::new(Vec::new()),
            secret_headers: Mutex::new(Vec::new()),
        }
    }

    fn record_opening(&self, run_id: &RunId, pooled: &PooledSession, own: &OwnFetch<'_>) {
        if let Some(attempt) = own.attempt {
            let opening = PageOpening::Own(attempt);
            let value = HandlerPages::value(&self.tiers, run_id, &pooled.id, opening);
            self.gate_debugs.lock().unwrap().push(format!("{value:?}"));
            let observer = HandlerPages::observer(&self.tiers, run_id, &pooled.id, opening);
            self.observer_present
                .lock()
                .unwrap()
                .push(observer.is_some());
            let secrets =
                HandlerPages::own_secret_headers(&self.tiers, run_id, &pooled.id, opening);
            self.secret_headers.lock().unwrap().push(secrets);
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
            let handled = client.handled.clone();
            let replies = client.replies.clone();
            client.close().await;
            (reply, handled, replies)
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

/// `crawl.run_handler` kept-responses parity across unset (`responses_not_kept`),
/// `auto` `http` (`escalated`), forced `http` / `browser_fetch`
/// (`browser_required`), and `browser` tier subresource capture (Spec #5186, #5194).
#[test]
fn run_handler_kept_responses_parity_across_unset_auto_forced_http_and_browser() {
    let engine = super::engine();

    // 1. Unset `fetch.kept_responses.urls`: `crawl_request.kept_responses` returns `responses_not_kept`.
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
                vec![(
                    "crawl_request.kept_responses",
                    json!({
                        "run_id": params["run_id"],
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                    }),
                )],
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
        "unset fetch.kept_responses.urls must return responses_not_kept: {:?}",
        unset_replies
    );

    // 2. `auto` `http` with `fetch.kept_responses.urls`: calling `crawl_request.kept_responses`
    // escalates (`ended: { kind: "escalated", call: "kept_responses" }`).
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
                vec![(
                    "crawl_request.kept_responses",
                    json!({
                        "run_id": params["run_id"],
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                    }),
                )],
                Box::new(Reply::Records(Vec::new())),
            )
        },
    );
    assert_eq!(
        auto_res["result"]["ended"],
        json!({ "kind": "escalated", "call": "kept_responses" }),
        "auto http with fetch.kept_responses.urls must escalate: {auto_res}"
    );

    // 3. Forced `http` and forced `browser_fetch` with `fetch.kept_responses.urls`:
    // preflight passes (ADR 0110) and in-attempt read fails with `browser_required`.
    for forced_tier in ["http", "browser_fetch"] {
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
                    vec![(
                        "crawl_request.kept_responses",
                        json!({
                            "run_id": params["run_id"],
                            "crawl_request_id": params["crawl_request"]["id"],
                            "lease_epoch": params["lease_epoch"],
                        }),
                    )],
                    Box::new(Reply::Fails("browser_required", false)),
                )
            },
        );
        assert_eq!(
            refusal_code(&forced_replies[0]),
            json!("browser_required"),
            "forced {forced_tier} with fetch.kept_responses.urls must reply browser_required: {:?}",
            forced_replies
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

    // 4. `browser` tier with `fetch.kept_responses.urls`: `browser_opening`
    // attaches a `KeptResponses` collector from canonical `HandOver.kept_config`,
    // and matching subresource responses are returned by `crawl_request.kept_responses`.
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
                vec![(
                    "crawl_request.kept_responses",
                    json!({
                        "run_id": params["run_id"],
                        "crawl_request_id": params["crawl_request"]["id"],
                        "lease_epoch": params["lease_epoch"],
                    }),
                )],
                Box::new(Reply::Records(Vec::new())),
            )
        },
    );
    assert_eq!(
        browser_res["result"]["ended"]["kind"], "returned",
        "{browser_res}"
    );
    assert_eq!(
        *browser.observer_present.lock().unwrap(),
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
    assert!(handled.is_empty());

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
    assert!(handled.is_empty());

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

/// `crawl.run_handler` derives `HandOver.domain_key` via `DomainKeys::of`
/// (`of_run.keys.key(url)`), respecting both `crawl.domain_keys` overrides and
/// PSL registrable domains (Spec #5186, #5194).
#[test]
fn run_handler_applies_crawl_domain_keys_override_to_hand_over() {
    let tiers = super::tiers();
    let browser = Arc::new(InspectingBrowserPages::new(tiers.clone()));
    tiers.open_scripted_browser(Arc::clone(&browser) as Arc<dyn BrowserPages>);
    let engine = super::engine_with(tiers);

    let (custom_res, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://sub.shop.test/items",
            "label": "item",
            "tier": "browser",
            "labels": { "item": {} },
            "settings": {
                "crawl": { "domain_keys": { "sub.shop.test": "custom-shop-key" } }
            },
            "response": ok_html_response(),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(
        custom_res["result"]["ended"]["kind"], "returned",
        "{custom_res}"
    );

    let (psl_res, _, _) = call_rpc_with(
        &engine,
        "crawl.run_handler",
        json!({
            "url": "https://sub.shop.test/items",
            "label": "item",
            "tier": "browser",
            "labels": { "item": {} },
            "response": ok_html_response(),
        }),
        |_| Reply::Records(Vec::new()),
    );
    assert_eq!(psl_res["result"]["ended"]["kind"], "returned", "{psl_res}");

    let gates = browser.gate_debugs.lock().unwrap().clone();
    assert_eq!(gates.len(), 2, "{gates:?}");
    assert!(
        gates[0].contains("domain_key: \"custom-shop-key\""),
        "crawl.domain_keys override must populate HandOver.domain_key: {}",
        gates[0]
    );
    assert!(
        gates[1].contains("domain_key: \"shop.test\""),
        "default domain_key must resolve PSL registrable domain, not raw host: {}",
        gates[1]
    );
}

/// `crawl.run_hook` applies `params.secret_headers` to `HandOver` via
/// `HandOver::with_secret_headers` on all browser page stages
/// (`before_navigation`, `after_navigation`, `page_ready`) (Spec #5186, #5194).
#[test]
fn run_hook_delivers_secret_headers_on_browser_page_stages() {
    let tiers = super::tiers();
    let browser = Arc::new(InspectingBrowserPages::new(tiers.clone()));
    tiers.open_scripted_browser(Arc::clone(&browser) as Arc<dyn BrowserPages>);
    let engine = super::engine_with(tiers);

    for (name, stage) in [
        ("preNav", "before_navigation"),
        ("afterNav", "after_navigation"),
        ("ready", "page_ready"),
    ] {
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
    }

    let expected = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretHeader::Value {
            placeholder: "api_token".to_owned(),
            prefix: Some("Bearer ".to_owned()),
        },
    )]);
    let observed = browser.secret_headers.lock().unwrap().clone();
    assert_eq!(observed.len(), 3, "{observed:?}");
    for (idx, stage) in ["before_navigation", "after_navigation", "page_ready"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(
            observed[idx], expected,
            "crawl.run_hook browser stage={stage} must deliver secret_headers on HandOver"
        );
    }
}
