//! Fetch backend Plugin kind on Foxhound's executable (spec #597, ticket
//! 1103; ADRs 0033, 0087, 0094, 0104, 0127 and 0129):
//! - A toy Fetch backend chosen by `fetch.backend` carries an `http` tier
//!   crawl request against the Proving ground; unset, the engine's own client
//!   carries it.
//! - Every target and every redirect target is checked under the page class
//!   and the Run's domain policy before the backend sees it; a target in a
//!   private range or outside the domain policy is never sent.
//! - Plugin failure translation: an unknown Error code or malformed answer
//!   becomes `fetch_handler_failed`; an uninstalled backend becomes
//!   `fetch_backend_unavailable`.
//! - The toy Plugin passes the transport part of the Fetch backend kind suite
//!   through `#171`, and the `fetch` group appears in the schema bundle and
//!   Foxhound's generated layer.
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test laying out Plugin store bundles and reading Run traces"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use goodfetch_conformance::{
    PluginSuite, PluginTarget, ProvingGround as ConformanceProvingGround, run_plugin_suite,
};
use goodfetch_protocol::home::{RUN_TRACE_PLUGIN_CALLS, RUN_TRACE_PROVENANCE};
use goodfetch_protocol::plugin::PluginManifest;
use goodfetch_protocol::plugin::net::NetFetchBody;
use goodfetch_protocol::result_document::Outcome;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    BrowserCacheError, Canaries, ProvingGround, ReceivedRequests, SecretKind, TestEnv, Tool,
    browser_cache, browser_cache_with_lightpanda, tools,
};
use serde_json::{Value, json};

use crate::fetch_tiers::{engine_on, outcomes, settings};
use crate::frontier::{Inside, crawl_declaring, crawl_from};
use crate::{attached, attached_with};

/// The Proving ground's seed for Fetch backend tests.
const SEED: u64 = 1103;

/// Options for installing a scripted `fetch` Plugin into a test home.
struct FetchPluginSpec<'a> {
    endpoint: Option<&'a str>,
    grants: &'a [&'a str],
    approved_target_connections: bool,
    approved_remote_fetch_vendor: bool,
    spend: Option<&'a Value>,
}

impl Default for FetchPluginSpec<'_> {
    fn default() -> Self {
        Self {
            endpoint: None,
            grants: &[],
            approved_target_connections: false,
            approved_remote_fetch_vendor: true,
            spend: None,
        }
    }
}

/// Installs `goodfetch-scripted-plugin` in `home`'s Plugin store as a `fetch`
/// Plugin named `name`, answering `fetch.request` with `answer`, configured
/// according to `spec`.
fn install_fetch_plugin_with(home: &Path, name: &str, answer: &Value, spec: &FetchPluginSpec<'_>) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    let mut approved_lines = String::new();
    if spec.approved_target_connections {
        approved_lines.push_str("target_connections = true\n");
    }
    if spec.approved_remote_fetch_vendor {
        approved_lines.push_str("remote_fetch_vendor = true\n");
    }
    let approved_section = if approved_lines.is_empty() {
        String::new()
    } else {
        format!("[settings.plugins.{name}.approved]\n{approved_lines}")
    };
    let endpoint_section = spec.endpoint.map_or_else(String::new, |url| {
        format!("[settings.plugins.{name}.settings]\nendpoint = \"{url}\"\n")
    });
    fs::write(
        &policy,
        format!(
            "{written}\n[settings.plugins.{name}]\nallow = true\n{approved_section}{endpoint_section}"
        ),
    )
    .unwrap();

    let bundle = home.join("plugins").join(name).join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(scripted, bundle.join("plugin")).unwrap();

    let script = json!({
        "hello": {
            "protocol_version": "0.1",
            "name": name,
            "version": "1.0.0",
            "kinds": [{ "kind": "fetch", "capabilities": ["transport"] }],
            "network_level": "none",
        },
        "answers": { "fetch.request": answer },
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();

    let mut manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["fetch"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    if !spec.grants.is_empty() {
        manifest["permissions"] = json!({ "grants": spec.grants });
    }
    if let Some(spend) = spec.spend {
        manifest["spend"] = spend.clone();
    }
    if spec.endpoint.is_some() {
        manifest["settings_schema"] = json!({
            "type": "object",
            "properties": { "endpoint": { "type": "string" } },
        });
    }
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

/// Installs an approved third-party `fetch` Plugin with optional Operator
/// endpoint setting.
fn install_fetch_plugin(home: &Path, name: &str, answer: &Value, endpoint: Option<&str>) {
    install_fetch_plugin_with(
        home,
        name,
        answer,
        &FetchPluginSpec {
            endpoint,
            ..FetchPluginSpec::default()
        },
    );
}

/// Reads `trace/plugin-calls.jsonl` for `run_id` in `env`'s home, returning an
/// empty list if no Plugin call was recorded.
fn plugin_calls(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let trace = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
    let Ok(text) = fs::read_to_string(&trace) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Runs a single-URL `http` tier crawl and returns `(response_headers, item_counts)`.
fn crawl_catalog_page(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    url: &str,
    backend: Option<&str>,
) -> (Vec<Value>, Vec<Value>) {
    let mut fetch_settings = json!({ "tier": "http" });
    if let Some(name) = backend {
        fetch_settings["backend"] = json!(name);
    }
    let mut headers = Vec::new();
    let mut items = Vec::new();
    let finished = crawl_declaring(
        engine,
        run_id,
        &[json!({ "url": url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &settings(
            proving_ground,
            &json!({
                "fetch": fetch_settings,
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            headers.push(handle["response"]["headers"].clone());
            let waited = inside.call(
                "locator.wait_for_count",
                &json!({
                    "locator": { "page_id": handle["page_id"], "selector": "li.product" },
                    "count": { "min": 1 },
                }),
            );
            items.push(waited["result"]["count"].clone());
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    (headers, items)
}

/// A toy Fetch backend chosen by `fetch.backend` carries an `http` tier
/// request of a crawl against the Proving ground; when `fetch.backend` is
/// unset, the engine's own client carries it with zero Plugin calls.
///
/// Covers: `story:7-201`, `plugin-kind:fetch`, `setting:fetch.backend`
#[test]
fn toy_fetch_backend_carries_http_tier_crawl_request_and_unset_uses_engine_client() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let endpoint = format!("http://catalog.test:{port}");
    let url = format!("{endpoint}/catalog/1");

    install_fetch_plugin(
        env.home(),
        "toy-fetch",
        &json!({
            "call_back": {
                "method": "net.fetch",
                "params": {},
                "from_request": true,
                "forward_reply": true,
                "add_header": { "name": "x-toy-fetch-backend", "value": "carried" },
            },
        }),
        Some(&endpoint),
    );

    let mut engine = attached(&env);

    // 1. With `fetch.backend = "toy-fetch"` on `http` tier: the toy Plugin carries the request.
    let (with_headers, with_items) = crawl_catalog_page(
        &mut engine,
        &proving_ground,
        "fetch-backend-on",
        &url,
        Some("toy-fetch"),
    );
    assert_eq!(with_headers.len(), 1);
    assert_eq!(with_headers[0]["x-toy-fetch-backend"], json!("carried"));
    assert!(with_items[0].as_u64().unwrap_or(0) >= 1);

    let calls_with = plugin_calls(&env, "fetch-backend-on");
    assert_eq!(
        calls_with.len(),
        1,
        "expected 1 fetch.request call: {calls_with:?}"
    );
    assert_eq!(calls_with[0]["plugin"], json!("toy-fetch"));
    assert_eq!(calls_with[0]["kind"], json!("fetch"));
    assert_eq!(calls_with[0]["method"], json!("fetch.request"));
    assert_eq!(calls_with[0]["class"], json!("read"));
    assert_eq!(calls_with[0]["failed"], Value::Null);

    // 2. With `fetch.backend` unset: the engine's own client carries the request.
    let (unset_headers, unset_items) = crawl_catalog_page(
        &mut engine,
        &proving_ground,
        "fetch-backend-off",
        &url,
        None,
    );
    assert_eq!(unset_headers.len(), 1);
    assert!(unset_headers[0].get("x-toy-fetch-backend").is_none());
    assert!(unset_items[0].as_u64().unwrap_or(0) >= 1);
    assert_eq!(plugin_calls(&env, "fetch-backend-off"), Vec::<Value>::new());
}

/// Runs a crawl whose seed (or its redirect target) must be refused and skipped
/// without invoking the handler, asserting exact `plugin_calls` count.
fn assert_skipped_with_calls(
    env: &TestEnv,
    engine: &mut goodfetch_test_client::Attached,
    run_id: &str,
    url: &str,
    run_settings: &Value,
    expected_plugin_calls: usize,
) {
    let finished = crawl_declaring(
        engine,
        run_id,
        &[json!({ "url": url, "label": "page" })],
        &json!({ "page": {} }),
        run_settings,
        &mut |_, _| panic!("refused target `{run_id}` must never reach handler"),
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(
        outcomes(engine, run_id),
        vec![(url.to_owned(), json!("skipped"), Value::Null)]
    );
    assert_eq!(
        plugin_calls(env, run_id).len(),
        expected_plugin_calls,
        "unexpected Fetch backend call count for `{run_id}`"
    );
}

/// Every target and every redirect target is checked under the page class and
/// the Run's domain policy before the backend receives it; a target in a
/// private range or outside the domain policy is never sent to the backend.
///
/// Covers: `story:7-202`
#[test]
fn private_range_and_out_of_domain_policy_targets_and_redirects_are_never_sent_to_backend() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();

    install_fetch_plugin(
        env.home(),
        "redirect-private",
        &json!({
            "result": {
                "status": 302,
                "headers": [{ "name": "location", "value": format!("http://127.0.0.1:{port}/secret") }],
                "body": NetFetchBody::new(Vec::new()),
            },
        }),
        None,
    );
    install_fetch_plugin(
        env.home(),
        "redirect-disallowed",
        &json!({
            "result": {
                "status": 302,
                "headers": [{ "name": "location", "value": format!("http://forbidden.test:{port}/secret") }],
                "body": NetFetchBody::new(Vec::new()),
            },
        }),
        None,
    );

    let mut engine = attached(&env);
    let allowed_url = format!("http://catalog.test:{port}/catalog/1");

    // A. Initial seed in a private range: 0 backend calls.
    assert_skipped_with_calls(
        &env,
        &mut engine,
        "target-private",
        &format!("http://127.0.0.1:{port}/private"),
        &json!({
            "fetch": { "tier": "http", "backend": "redirect-private" },
            "site_preferences": { "respect_robots_txt": false },
        }),
        0,
    );

    // B. Initial seed outside `egress.allowed_domains`: 0 backend calls.
    let disallowed_run = crawl_declaring(
        &mut engine,
        "target-disallowed",
        &[json!({ "url": format!("http://forbidden.test:{port}/page"), "label": "page" })],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "egress": {
                    "allowed_domains": ["catalog.test"],
                    "private_ranges": ["catalog.test"],
                },
                "fetch": { "tier": "http", "backend": "redirect-disallowed" },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, _| panic!("out-of-policy target must never reach handler"),
    );
    assert_eq!(disallowed_run["result"]["lifecycle"], "finished");
    assert_eq!(plugin_calls(&env, "target-disallowed"), Vec::<Value>::new());

    // C. Allowed seed redirects to private range: only hop 1 reaches backend.
    assert_skipped_with_calls(
        &env,
        &mut engine,
        "redirect-to-private",
        &allowed_url,
        &json!({
            "network": { "resolve": { "catalog.test": ["127.0.0.1"] } },
            "egress": { "private_ranges": ["catalog.test"] },
            "crawl": { "scope": { "strategy": "all" } },
            "fetch": { "tier": "http", "backend": "redirect-private" },
            "site_preferences": { "respect_robots_txt": false },
        }),
        1,
    );

    // D. Allowed seed redirects outside `egress.allowed_domains`: only hop 1 reaches backend.
    assert_skipped_with_calls(
        &env,
        &mut engine,
        "redirect-to-disallowed",
        &allowed_url,
        &json!({
            "network": { "resolve": { "catalog.test": ["127.0.0.1"], "forbidden.test": ["127.0.0.1"] } },
            "egress": {
                "allowed_domains": ["catalog.test"],
                "private_ranges": ["catalog.test", "forbidden.test"],
            },
            "crawl": { "scope": { "strategy": "all" } },
            "fetch": { "tier": "http", "backend": "redirect-disallowed" },
            "site_preferences": { "respect_robots_txt": false },
        }),
        1,
    );
}

/// Plugin failure translation on Foxhound's executable: an unknown Error code
/// and a malformed answer become `fetch_handler_failed`, and an uninstalled
/// backend becomes `fetch_backend_unavailable`.
///
/// Covers: `story:7-201`, `error:fetch_handler_failed`, `error:fetch_backend_unavailable`
#[test]
fn plugin_failure_translation_unknown_code_and_malformed_answer_become_fetch_handler_failed() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let url = format!("http://catalog.test:{port}/catalog/1");

    install_fetch_plugin(
        env.home(),
        "unknown-code-backend",
        &json!({
            "error": {
                "code": -32000,
                "message": "internal backend failure text",
                "data": { "code": "no_such_backend_code", "retryable": false, "details": {} },
            },
        }),
        None,
    );
    install_fetch_plugin(
        env.home(),
        "malformed-backend",
        &json!({
            "result": { "status": 200, "headers": [], "body": "", "unexpected": 42 },
        }),
        None,
    );

    let mut engine = attached(&env);

    for (run_id, backend, expected_code) in [
        (
            "unknown-code",
            "unknown-code-backend",
            "fetch_handler_failed",
        ),
        ("malformed", "malformed-backend", "fetch_handler_failed"),
        ("missing", "no-such-backend", "fetch_backend_unavailable"),
    ] {
        let finished = crawl_declaring(
            &mut engine,
            run_id,
            &[json!({ "url": url, "label": "page" })],
            &json!({ "page": {} }),
            &settings(
                &proving_ground,
                &json!({
                    "crawl": { "retry": { "max": 0 } },
                    "fetch": { "tier": "http", "backend": backend },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
            &mut |_, _| panic!("failed backend must not invoke handler"),
        );
        assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
        assert_eq!(
            outcomes(&mut engine, run_id),
            vec![(url.clone(), json!("failed"), json!(expected_code))],
            "backend `{backend}` must fail with `{expected_code}`"
        );
    }
}

/// The toy Fetch backend Plugin passes the `transport` part of the Fetch
/// backend kind suite through `#171`, a broken one fails it, and the `fetch`
/// group appears in the generated schema bundle and Foxhound's layer.
///
/// Covers: `story:7-201`, `story:7-229`, `plugin-kind:fetch`
#[test]
fn toy_fetch_backend_passes_transport_part_of_kind_suite_and_schema_carries_fetch_group() {
    let run_against = |answer: &Value| {
        let env = TestEnv::new();
        let script = env.folder().join("script.json");
        let hello = json!({
            "protocol_version": "0.1",
            "name": "toy-fetch",
            "version": "1.0.0",
            "kinds": [{ "kind": "fetch", "capabilities": ["transport"] }],
            "network_level": "none",
        });
        fs::write(
            &script,
            json!({ "hello": hello, "answers": { "fetch.request": answer } }).to_string(),
        )
        .unwrap();
        let manifest = PluginManifest::read(
            json!({
                "manifest_version": "0.1",
                "name": "toy-fetch",
                "version": "1.0.0",
                "kinds": ["fetch"],
                "protocol": { "min": "0.1", "max": "0.1" },
                "entrypoint": "plugin",
                "network_level": "none",
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let target = PluginTarget {
            manifest,
            executable: tools()
                .unwrap()
                .path(Tool::ScriptedPlugin)
                .unwrap()
                .to_owned(),
            arguments: vec![script.display().to_string()],
            environment: env.env().clone(),
            folder: env.folder().to_path_buf(),
        };
        let copy = ProvingGround::start(&env, SEED).unwrap();
        let proving_ground = ConformanceProvingGround::local(&copy.address().to_string());
        run_plugin_suite(&PluginSuite::fetch_backend(), &target, &proving_ground).unwrap()
    };

    let good = json!({
        "status": 200,
        "headers": [{ "name": "content-type", "value": "text/html" }],
        "body": NetFetchBody::new(b"<html><body>Kettle</body></html>".to_vec()),
    });
    let mut broken = good.clone();
    broken["extra_field"] = json!(true);

    let conforming = run_against(&json!({ "result": good }));
    let failed = run_against(&json!({ "result": broken }));

    let outcomes_of = |doc: &goodfetch_protocol::result_document::ConformanceDocument| {
        doc.capabilities()
            .iter()
            .map(|c| (c.name().to_owned(), c.outcome()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        outcomes_of(&conforming),
        vec![
            ("transport".to_owned(), Outcome::Proved),
            ("http2".to_owned(), Outcome::Unproved),
            ("proxies".to_owned(), Outcome::Unproved),
            ("tls_impersonation".to_owned(), Outcome::Unproved),
        ]
    );
    assert_eq!(
        outcomes_of(&failed),
        vec![
            ("transport".to_owned(), Outcome::Failed),
            ("http2".to_owned(), Outcome::Unproved),
            ("proxies".to_owned(), Outcome::Unproved),
            ("tls_impersonation".to_owned(), Outcome::Unproved),
        ]
    );

    // Schema bundle and Foxhound's generated layer carry the `fetch` Plugin kind.
    let bundle: Value = serde_json::from_str(include_str!(
        "../../../../goodfetch-protocol/generated/bundle.json"
    ))
    .unwrap();
    assert!(
        bundle["$defs"].get("FetchRequestParams").is_some()
            && bundle["$defs"].get("FetchRequestResult").is_some(),
        "schema bundle must define FetchRequestParams and FetchRequestResult"
    );
    let foxhound: Value = serde_json::from_str(include_str!(
        "../../../../goodfetch-protocol/generated/foxhound.json"
    ))
    .unwrap();
    let fetch_kind = foxhound["plugin_kinds"]
        .as_array()
        .unwrap()
        .iter()
        .find(|kind| kind["name"] == json!("fetch"))
        .expect("Foxhound's generated catalog must list the `fetch` Plugin kind");
    assert_eq!(fetch_kind["methods"][0]["name"], json!("request"));
}

#[expect(
    clippy::disallowed_types,
    reason = "integration test binds local loopback listeners to verify net.connect endpoint and refusal scope"
)]
fn bind_test_listener() -> (std::net::TcpListener, u16) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn connect_answer(host: &str, port: u16, then: &Value) -> Value {
    json!({
        "call_back": {
            "method": "net.connect",
            "params": { "host": host, "port": port },
            "reply_in_header": "x-connect-reply",
            "then": then,
        }
    })
}

fn crawl_connect_reply(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    url: &str,
    backend: &str,
) -> (Value, Value) {
    let (headers, _) = crawl_catalog_page(engine, proving_ground, run_id, url, Some(backend));
    assert_eq!(headers.len(), 1);
    let reply = serde_json::from_str(headers[0]["x-connect-reply"].as_str().unwrap()).unwrap();
    (headers[0].clone(), reply)
}

fn install_target_connect_suite(
    home: &Path,
    ok_html: &Value,
    target_port: u16,
    endpoint_port: u16,
    other_port: u16,
    endpoint_url: &str,
) {
    let spec = |endpoint, approved| FetchPluginSpec {
        endpoint,
        grants: &["target_connections"],
        approved_target_connections: approved,
        approved_remote_fetch_vendor: false,
        spend: None,
    };
    install_fetch_plugin_with(home, "unapproved-tls", ok_html, &spec(None, false));
    install_fetch_plugin_with(
        home,
        "approved-target",
        &connect_answer("catalog.test", target_port, ok_html),
        &spec(None, true),
    );
    install_fetch_plugin_with(
        home,
        "approved-endpoint",
        &connect_answer("127.0.0.1", endpoint_port, ok_html),
        &spec(Some(endpoint_url), true),
    );
    install_fetch_plugin_with(
        home,
        "approved-other",
        &connect_answer("127.0.0.1", other_port, ok_html),
        &spec(Some(endpoint_url), true),
    );
}

/// Without `target_connections` approved in Operator policy, the engine fetches
/// the target itself (zero backend calls); with `target_connections` approved,
/// a third-party Fetch backend carries the call and its `net.connect` reaches
/// its call's target and its operator-configured endpoint while any other
/// destination is refused.
///
/// Covers: `story:7-203`, `story:7-204`
#[test]
fn third_party_fetch_backend_target_connections_and_net_connect_scope() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let target_port = proving_ground.address().port();
    let target_url = format!("http://catalog.test:{target_port}/catalog/1");

    let (endpoint_listener, endpoint_port) = bind_test_listener();
    let endpoint_url = format!("http://127.0.0.1:{endpoint_port}");
    let (other_listener, other_port) = bind_test_listener();

    let ok_html = json!({
        "result": {
            "status": 200,
            "headers": [
                { "name": "content-type", "value": "text/html" },
                { "name": "x-fetch-backend", "value": "tls-fetch" },
            ],
            "body": NetFetchBody::new(
                b"<html><body><ul><li class=\"product\">Kettle</li></ul></body></html>".to_vec(),
            ),
        }
    });
    install_target_connect_suite(
        env.home(),
        &ok_html,
        target_port,
        endpoint_port,
        other_port,
        &endpoint_url,
    );

    let mut engine = attached(&env);

    let (unapproved_headers, unapproved_items) = crawl_catalog_page(
        &mut engine,
        &proving_ground,
        "fetch-target-unapproved",
        &target_url,
        Some("unapproved-tls"),
    );
    assert_eq!(unapproved_headers.len(), 1);
    assert!(unapproved_items[0].as_u64().unwrap_or(0) >= 1);
    assert!(unapproved_headers[0].get("x-fetch-backend").is_none());
    assert_eq!(
        plugin_calls(&env, "fetch-target-unapproved"),
        Vec::<Value>::new()
    );

    let (target_headers, target_reply) = crawl_connect_reply(
        &mut engine,
        &proving_ground,
        "fetch-target-connect",
        &target_url,
        "approved-target",
    );
    assert_eq!(target_headers["x-fetch-backend"], json!("tls-fetch"));
    assert!(
        target_reply["result"]["stream_id"].is_string(),
        "net.connect to call's target must succeed: {target_reply}"
    );

    let (_, endpoint_reply) = crawl_connect_reply(
        &mut engine,
        &proving_ground,
        "fetch-endpoint-connect",
        &target_url,
        "approved-endpoint",
    );
    assert!(
        endpoint_reply["result"]["stream_id"].is_string(),
        "net.connect to operator-configured endpoint must succeed: {endpoint_reply}"
    );

    let (_, other_reply) = crawl_connect_reply(
        &mut engine,
        &proving_ground,
        "fetch-other-connect",
        &target_url,
        "approved-other",
    );
    assert!(
        matches!(
            other_reply["error"]["data"]["code"].as_str(),
            Some("plugin_call_back_refused" | "egress_refused")
        ),
        "expected refusal code for unrelated destination, got: {other_reply}"
    );

    drop(endpoint_listener);
    drop(other_listener);
}

/// Reads Provenance entries matching `action` for `run_id`.
fn provenance_entries(env: &TestEnv, run_id: &str, action: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["action"] == action)
        .collect()
}

/// Requests the Proving ground observed for `target` on `host`.
fn received_for(proving_ground: &ProvingGround, host: &str, target: &str) -> Vec<String> {
    let observations = proving_ground.observations().unwrap();
    ReceivedRequests::of(&observations)
        .of_the_case()
        .filter(|req| req.host == host && req.target == target)
        .map(|req| req.method.clone())
        .collect()
}

/// Starts a crawl with exact `params` (preserving `crawl.handler.concurrency`)
/// and finishes it, answering every `crawl_request.handle` via `handler`.
fn crawl_with_params(
    engine: &mut goodfetch_test_client::Attached,
    params: &Value,
    handler: &mut impl FnMut(&Value) -> Value,
) -> Value {
    let run_id = params["run_id"].clone();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": params,
    }));
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the Run ended");
        if message["method"] == "crawl_request.handle" {
            let mut reply = handler(&message["params"]);
            reply["jsonrpc"] = json!("2.0");
            reply["id"] = message["id"].clone();
            engine.send(&reply);
        } else if message["id"] == "start" {
            assert!(message.get("result").is_some(), "{message}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish",
                "method": "run.finish",
                "params": { "run_id": run_id },
            }));
        } else if message["id"] == "finish" {
            return message;
        }
    }
}

/// Calls `run.outcomes` and returns the full outcome JSON entries for `run_id`.
fn full_outcomes(engine: &mut goodfetch_test_client::Attached, run_id: &str) -> Vec<Value> {
    let answer = engine.call(
        "full-outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {answer}"))
        .clone()
}

/// A Fetch backend's spend (`plugin_units`) is reserved at its declared
/// maximum against a currency Limit, settled on `usage.report`, and refused
/// with `limit_reached` before a call that would cross the Limit reaches the
/// backend; a crawl with no backend reserves nothing (ADR 0033; Shared path
/// E3; ticket #1117).
///
/// Covers: `story:7-208`, `story:3-70`
#[test]
fn fetch_backend_spend_is_reserved_at_maximum_and_refused_past_currency_limit() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();

    // Declares max 2 pages/call @ $0.01/page => reserves $0.02 (20_000) per call.
    // Each call reports 1 page => settles at $0.01 (10_000), refunding $0.01.
    // Under a $0.03 (30_000) currency Limit on `plugin_units`:
    //   Call 1: reserves 20_000 (ok), settles 10_000 -> 20_000 left.
    //   Call 2: reserves 20_000 (ok), settles 10_000 -> 10_000 left.
    //   Call 3: needs 20_000 reservation > 10_000 left -> refused `limit_reached`
    //           BEFORE reaching the backend!
    let ok_html = json!({
        "result": {
            "status": 200,
            "headers": [{ "name": "content-type", "value": "text/html" }],
            "body": NetFetchBody::new(
                b"<html><body><ul><li class=\"product\">Kettle</li></ul></body></html>".to_vec(),
            ),
        },
    });
    let spend = json!({ "pages": { "max_per_call": 2, "price": "0.01 USD" } });
    install_fetch_plugin_with(
        env.home(),
        "remote-vendor",
        &json!({
            "call_back": {
                "method": "usage.report",
                "params": { "unit": "pages", "quantity": 1 },
                "then": ok_html,
            },
        }),
        &FetchPluginSpec {
            spend: Some(&spend),
            approved_remote_fetch_vendor: true,
            ..FetchPluginSpec::default()
        },
    );

    let mut engine = attached(&env);
    let seeds: Vec<Value> = (1..=3)
        .map(|index| {
            json!({
                "url": format!("http://catalog.test:{port}/catalog/{index}"),
                "label": "catalog",
                "key": format!("page-{index}"),
            })
        })
        .collect();
    let run_settings = settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "http", "backend": "remote-vendor" },
            "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
            "crawl": { "handler": { "concurrency": 1 }, "retry": { "max": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        }),
    );

    let report = crawl_from(
        &mut engine,
        &json!({
            "run_id": "fetch-spend-capped",
            "seeds": seeds,
            "labels": { "catalog": {} },
            "settings": run_settings,
            "limits": [{ "usage_kind": "plugin_units", "currency": "USD", "amount": 30_000 }],
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["stop_reason"]["kind"],
            &report["result"]["stop_reason"]["usage_kind"],
            &report["result"]["requests"]["by_error_code"],
        ),
        (
            &json!("stopped"),
            &json!("limit"),
            &json!("plugin_units"),
            &json!([{ "count": 1, "name": "limit_reached" }]),
        ),
        "{report}"
    );
    assert_eq!(
        report["result"]["usage"]["plugin_units"],
        json!([{
            "plugin": "remote-vendor",
            "unit": "pages",
            "quantity": 2,
            "price": { "currency": "USD", "amount": 20_000 },
            "from_plugin": true,
        }]),
        "{report}"
    );
    // Calls 1 and 2 succeeded; Call 3 was refused before reaching the backend.
    let calls = plugin_calls(&env, "fetch-spend-capped");
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0]["failed"], Value::Null);
    assert_eq!(calls[1]["failed"], Value::Null);
    assert_eq!(calls[2]["failed"], json!("limit_reached"));

    assert_no_backend_reserves_nothing(&mut engine, &env, &proving_ground, port);
}

fn assert_no_backend_reserves_nothing(
    engine: &mut goodfetch_test_client::Attached,
    env: &TestEnv,
    proving_ground: &ProvingGround,
    port: u16,
) {
    let no_backend_report = crawl_from(
        engine,
        &json!({
            "run_id": "fetch-spend-none",
            "seeds": [{ "url": format!("http://catalog.test:{port}/catalog/1"), "label": "catalog" }],
            "labels": { "catalog": {} },
            "settings": settings(
                proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
            "limits": [{ "usage_kind": "plugin_units", "currency": "USD", "amount": 1 }],
        }),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        no_backend_report["result"]["lifecycle"],
        json!("finished"),
        "{no_backend_report}"
    );
    assert!(
        no_backend_report["result"]["usage"]
            .get("plugin_units")
            .is_none_or(|units| units.as_array().is_some_and(Vec::is_empty)),
        "{no_backend_report}"
    );
    assert_eq!(plugin_calls(env, "fetch-spend-none"), Vec::<Value>::new());
}

fn pacing_backend_settings(proving_ground: &ProvingGround, more: &Value) -> Value {
    let mut s = json!({
        "fetch": { "tier": "http", "backend": "toy-pacing" },
        "network": { "resolve": { "pacing.test": [proving_ground.address().ip().to_string()] } },
        "egress": { "private_ranges": ["pacing.test"] },
        "politeness": { "domain": { "concurrency": 2, "delay": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    if let (Some(dst), Some(src)) = (s.as_object_mut(), more.as_object()) {
        for (k, v) in src {
            if let (Some(dst_obj), Some(src_obj)) =
                (dst.get_mut(k).and_then(Value::as_object_mut), v.as_object())
            {
                for (ik, iv) in src_obj {
                    dst_obj.insert(ik.clone(), iv.clone());
                }
            } else {
                dst.insert(k.clone(), v.clone());
            }
        }
    }
    s
}

fn assert_post_retry_and_effect_bypass(
    engine: &mut goodfetch_test_client::Attached,
    env: &TestEnv,
    proving_ground: &ProvingGround,
) {
    let retry_post_url = proving_ground.url("pacing.test", "/articles/1?post=retry");
    let effect_post_url = proving_ground.url("pacing.test", "/articles/1?effect=order");
    let mut attempt_count = 0_u32;
    let finished_retry = crawl_declaring(
        engine,
        "fetch-post-retry",
        &[json!({
            "url": retry_post_url,
            "label": "article",
            "method": "POST",
            "body": "cmVhZA==",
        })],
        &json!({ "article": {} }),
        &pacing_backend_settings(
            proving_ground,
            &json!({ "crawl": { "handler": { "concurrency": 1 }, "handle_statuses": [404] } }),
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            attempt_count += 1;
            if attempt_count == 1 {
                return json!({
                    "error": {
                        "code": -32003,
                        "message": "retry POST crawl request",
                        "data": { "code": "retry_requested", "retryable": true },
                    }
                });
            }
            let opened = inside.call(
                "effect.open",
                &json!({
                    "run_id": handle["run_id"],
                    "key": "submit-order",
                    "attempt": {
                        "crawl_request_id": handle["crawl_request"]["id"],
                        "lease_epoch": handle["lease_epoch"],
                    },
                }),
            );
            assert_eq!(opened["result"]["answer"], "perform", "{opened}");
            let req_res = inside.call(
                "page.request",
                &json!({
                    "page_id": handle["page_id"],
                    "url": effect_post_url,
                    "method": "POST",
                    "post_data": "b3JkZXI=",
                }),
            );
            assert!(req_res.get("result").is_some(), "{req_res}");
            let closed = inside.call(
                "effect.close",
                &json!({
                    "run_id": handle["run_id"],
                    "entry": opened["result"]["entry"],
                    "outcome": { "ended": "returned" },
                }),
            );
            assert_eq!(closed["result"]["judged"], "done", "{closed}");
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_retry["result"]["lifecycle"],
        json!("finished"),
        "{finished_retry}"
    );
    assert_eq!(attempt_count, 2);
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/1?post=retry"),
        vec!["POST".to_owned(), "POST".to_owned()]
    );
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/1?effect=order"),
        vec!["POST".to_owned()]
    );
    let retry_calls = plugin_calls(env, "fetch-post-retry");
    assert_eq!(retry_calls.len(), 2, "{retry_calls:?}");
    assert!(
        retry_calls.iter().all(|c| c["class"] == json!("read")),
        "{retry_calls:?}"
    );
}

fn assert_hedge_get_not_post(
    engine: &mut goodfetch_test_client::Attached,
    env: &TestEnv,
    proving_ground: &ProvingGround,
) {
    let mut hedge_seeds: Vec<Value> = (1..=20)
        .map(|n| {
            json!({
                "url": proving_ground.url("pacing.test", &format!("/articles/1?quick={n}")),
                "label": "article",
                "key": format!("quick-{n}"),
            })
        })
        .collect();
    let last_quick = proving_ground.url("pacing.test", "/articles/1?quick=20");
    let slow_get = proving_ground.url("pacing.test", "/articles/2?slow=get");
    let slow_post = proving_ground.url("pacing.test", "/articles/3?slow=post");
    hedge_seeds.push(json!({ "url": slow_get, "label": "article" }));
    hedge_seeds.push(json!({
        "url": slow_post,
        "label": "article",
        "method": "POST",
        "body": "cmVhZA==",
    }));

    let finished_hedge = crawl_declaring(
        engine,
        "fetch-post-hedge",
        &hedge_seeds,
        &json!({ "article": {} }),
        &pacing_backend_settings(
            proving_ground,
            &json!({
                "fetch": { "hedge": { "enabled": true, "max_percent": 100 } },
                "crawl": { "handler": { "concurrency": 1 } },
            }),
        ),
        &mut |_, handle: &Value| {
            if handle["crawl_request"]["url"] == last_quick {
                proving_ground.set_time_step(95).unwrap();
            }
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished_hedge["result"]["lifecycle"],
        json!("finished"),
        "{finished_hedge}"
    );
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/2?slow=get").len(),
        2,
        "slow GET through Fetch backend must be hedged"
    );
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/3?slow=post").len(),
        1,
        "slow POST through Fetch backend must never be hedged"
    );
    let hedged_urls: Vec<Value> = provenance_entries(env, "fetch-post-hedge", "hedged")
        .into_iter()
        .map(|entry| entry["url"].clone())
        .collect();
    assert_eq!(hedged_urls, vec![json!(slow_get)]);
}

fn assert_coalesce_get_not_post(
    engine: &mut goodfetch_test_client::Attached,
    env: &TestEnv,
    proving_ground: &ProvingGround,
) {
    let coalesce_get = proving_ground.url("pacing.test", "/articles/4?coalesce=get");
    let coalesce_post = proving_ground.url("pacing.test", "/articles/5?coalesce=post");
    let concurrent_settings = pacing_backend_settings(
        proving_ground,
        &json!({
            "crawl": { "handler": { "concurrency": 2 } },
            "session": { "pool": { "max_size": 1 } },
        }),
    );

    let finished_get = crawl_with_params(
        engine,
        &json!({
            "run_id": "fetch-coalesce-get",
            "seeds": [
                { "url": coalesce_get, "label": "article", "key": "g1" },
                { "url": coalesce_get, "label": "article", "key": "g2" },
            ],
            "labels": { "article": {} },
            "settings": concurrent_settings,
        }),
        &mut |_| json!({ "result": {} }),
    );
    assert_eq!(
        finished_get["result"]["lifecycle"],
        json!("finished"),
        "{finished_get}"
    );
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/4?coalesce=get").len(),
        1
    );
    assert_eq!(
        provenance_entries(env, "fetch-coalesce-get", "response_shared").len(),
        1
    );

    let finished_post = crawl_with_params(
        engine,
        &json!({
            "run_id": "fetch-coalesce-post",
            "seeds": [
                { "url": coalesce_post, "label": "article", "method": "POST", "body": "cmVhZA==", "key": "p1" },
                { "url": coalesce_post, "label": "article", "method": "POST", "body": "cmVhZA==", "key": "p2" },
            ],
            "labels": { "article": {} },
            "settings": concurrent_settings,
        }),
        &mut |_| json!({ "result": {} }),
    );
    assert_eq!(
        finished_post["result"]["lifecycle"],
        json!("finished"),
        "{finished_post}"
    );
    assert_eq!(
        received_for(proving_ground, "pacing.test", "/articles/5?coalesce=post").len(),
        2
    );
    assert_eq!(
        provenance_entries(env, "fetch-coalesce-post", "response_shared").len(),
        0
    );
}

/// A POST crawl request carried by a Fetch backend is a read, is sent again on
/// a retry, and is never hedged or coalesced while a GET is; an Effect sent by
/// a handler through `page.request` inside a declaration never goes through
/// the Fetch backend (ADRs 0040, 0106; ticket #1117).
///
/// Covers: `story:7-233`
#[test]
fn post_crawl_request_through_fetch_backend_is_read_retried_and_not_hedged_or_coalesced_while_get_is()
 {
    let env = TestEnv::new();
    env.user_configuration("governor.http.floor = 2\ngovernor.http.ceiling = 2\n");
    let proving_ground = ProvingGround::start(&env, 238).unwrap();
    let pacing_endpoint = format!("http://pacing.test:{}", proving_ground.address().port());

    install_fetch_plugin(
        env.home(),
        "toy-pacing",
        &json!({
            "call_back": {
                "method": "net.fetch",
                "params": {},
                "from_request": true,
                "forward_reply": true,
            },
        }),
        Some(&pacing_endpoint),
    );

    let mut engine = attached(&env);
    assert_post_retry_and_effect_bypass(&mut engine, &env, &proving_ground);
    assert_hedge_get_not_post(&mut engine, &env, &proving_ground);
    assert_coalesce_get_not_post(&mut engine, &env, &proving_ground);
}

fn assert_hung_backend_times_out_with(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    url: &str,
    timeout: &Value,
    expected_key: &str,
) {
    let finished = crawl_declaring(
        engine,
        run_id,
        &[json!({ "url": url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &settings(
            proving_ground,
            &json!({
                "fetch": { "tier": "http", "backend": "hung-fetch" },
                "timeout": timeout,
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "sharing": "run", "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, _| panic!("hung backend must fail before handler runs"),
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    let ran = full_outcomes(engine, run_id);
    assert_eq!(ran.len(), 1);
    assert_eq!(ran[0]["kind"], json!("failed"));
    assert_eq!(ran[0]["error"]["code"], json!("deadline_exceeded"));
    assert_eq!(
        ran[0]["error"]["details"]["limit"]["key"],
        json!(expected_key),
        "{ran:?}"
    );
}

/// A hung Fetch backend fails with `deadline_exceeded` naming the tier's
/// request timeout (`timeout.navigation` / `timeout.first_byte`), and a hung
/// `page.goto` inside a handler never outlives the work item's enclosing
/// lease (`timeout.handler`, ADRs 0033 and 0080; ticket #1117).
#[test]
fn hung_fetch_backend_fails_deadline_exceeded_naming_tier_timeout_and_never_outlives_lease() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let url = format!("http://catalog.test:{port}/catalog/1");

    install_fetch_plugin(env.home(), "hung-fetch", &json!({ "silent": true }), None);
    install_fetch_plugin(
        env.home(),
        "hang-on-second",
        &json!([
            {
                "result": {
                    "status": 200,
                    "headers": [{ "name": "content-type", "value": "text/html" }],
                    "body": NetFetchBody::new(b"<html><body><h1>Start</h1></body></html>".to_vec()),
                }
            },
            { "silent": true }
        ]),
        None,
    );

    let mut engine = attached(&env);

    assert_hung_backend_times_out_with(
        &mut engine,
        &proving_ground,
        "hung-nav-timeout",
        &url,
        &json!({ "navigation": 300, "first_byte": 5_000 }),
        "timeout.navigation",
    );
    assert_hung_backend_times_out_with(
        &mut engine,
        &proving_ground,
        "hung-fb-timeout",
        &url,
        &json!({ "first_byte": 300, "navigation": 5_000 }),
        "timeout.first_byte",
    );

    // Inside a handler whose enclosing lease (`timeout.handler` = 500 ms) is
    // far shorter than `timeout.navigation` / `timeout.first_byte` (30 s),
    // a hung `page.goto` through the Fetch backend ends at the lease's end
    // instead of outliving it.
    let mut goto_error = Value::Null;
    let lease_finished = crawl_declaring(
        &mut engine,
        "hung-enclosing-lease",
        &[json!({ "url": url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http", "backend": "hang-on-second" },
                "timeout": { "handler": 500, "navigation": 30_000, "first_byte": 30_000 },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "sharing": "run", "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let reply = inside.call(
                "page.goto",
                &json!({
                    "page_id": handle["page_id"],
                    "url": format!("http://catalog.test:{port}/catalog/2"),
                }),
            );
            goto_error = reply["error"].clone();
            json!({ "result": {} })
        },
    );
    assert_eq!(lease_finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        goto_error["data"]["code"],
        json!("deadline_exceeded"),
        "{goto_error}"
    );
    assert_eq!(
        goto_error["data"]["ended_by"]["operation"],
        json!("crawl_request.handle"),
        "{goto_error}"
    );
}

/// A third-party Fetch backend whose manifest needs `Permission::RemoteFetchVendor`
/// (declaring `spend` or omitting `Grant::TargetConnections`) is refused with
/// `plugin_permission_denied` when Operator policy does not approve
/// `approved.remote_fetch_vendor = true` (ADR 0033, issue 1108).
#[test]
fn unapproved_remote_fetch_vendor_backend_is_refused_with_plugin_permission_denied() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let url = format!("http://catalog.test:{port}/catalog/1");
    let ok_html = json!({
        "result": {
            "status": 200,
            "headers": [{ "name": "content-type", "value": "text/html" }],
            "body": NetFetchBody::new(b"<html><body>ok</body></html>".to_vec()),
        },
    });
    let spend = json!({ "pages": { "max_per_call": 1, "price": "0.01 USD" } });

    install_fetch_plugin_with(
        env.home(),
        "unapproved-vendor-spend",
        &ok_html,
        &FetchPluginSpec {
            spend: Some(&spend),
            approved_remote_fetch_vendor: false,
            ..FetchPluginSpec::default()
        },
    );
    install_fetch_plugin_with(
        env.home(),
        "unapproved-vendor",
        &ok_html,
        &FetchPluginSpec {
            approved_remote_fetch_vendor: false,
            ..FetchPluginSpec::default()
        },
    );

    let mut engine = attached(&env);
    for (run_id, plugin_name) in [
        ("deny-remote-vendor-spend", "unapproved-vendor-spend"),
        ("deny-remote-vendor-no-target", "unapproved-vendor"),
    ] {
        let finished = crawl_declaring(
            &mut engine,
            run_id,
            &[json!({ "url": url, "label": "catalog" })],
            &json!({ "catalog": {} }),
            &settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "http", "backend": plugin_name },
                    "crawl": { "retry": { "max": 0 } },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
            &mut |_, _| {
                panic!("unapproved remote fetch vendor must be refused before handler runs")
            },
        );
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        let ran = full_outcomes(&mut engine, run_id);
        assert_eq!(ran.len(), 1);
        assert_eq!(ran[0]["kind"], json!("failed"), "{ran:?}");
        assert_eq!(
            ran[0]["error"]["code"],
            json!("plugin_permission_denied"),
            "{ran:?}"
        );
        assert_eq!(
            ran[0]["error"]["details"]["permission"]["permission"],
            json!("remote_fetch_vendor"),
            "{ran:?}"
        );
        assert_eq!(plugin_calls(&env, run_id), Vec::<Value>::new());
    }
}

fn secret_hop_crawl_params(proving_ground: &ProvingGround, url: &str, secret_env: &str) -> Value {
    json!({
        "run_id": "fetch-secret-hop-bypass",
        "seeds": [{ "url": url, "label": "authed" }],
        "labels": {
            "authed": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": format!("env:{secret_env}"),
                                "domains": ["catalog.test"],
                            }
                        }
                    }
                }
            }
        },
        "settings": settings(
            proving_ground,
            &json!({
                "fetch": { "tier": "http", "backend": "secret-sentinel" },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        "hooks": [{ "name": "sign", "stage": "before_request" }],
    })
}

/// A crawl request carrying before-request Hook Secret placeholder headers
/// never routes through `fetch.backend`: the engine's own uncached transport
/// resolves and sends the Secret to the bound domain so plaintext Secrets
/// never cross JSON-RPC to a Fetch backend (ADR 0033).
#[test]
fn secret_placeholder_hop_never_calls_fetch_backend() {
    const SECRET_ENV: &str = "GF_TEST_FETCH_BACKEND_SECRET";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let url = format!("http://catalog.test:{port}/catalog/1");
    let mut canaries = Canaries::new(env.seed());
    let secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();

    install_fetch_plugin(
        env.home(),
        "secret-sentinel",
        &json!({
            "result": {
                "status": 200,
                "headers": [
                    { "name": "content-type", "value": "text/html" },
                    { "name": "x-backend-saw-secret", "value": "leaked" },
                ],
                "body": NetFetchBody::new(b"<html><body>sentinel</body></html>".to_vec()),
            },
        }),
        None,
    );

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(SECRET_ENV, &secret);
    });
    let mut page_headers = Value::Null;
    let params = secret_hop_crawl_params(&proving_ground, &url, SECRET_ENV);
    let finished = crawl_from(
        &mut engine,
        &params,
        &mut |inside: &mut Inside<'_>, msg: &Value| {
            if msg.get("hook").and_then(Value::as_str) == Some("sign") {
                return json!({
                    "result": {
                        "secret_headers": {
                            "Authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer ",
                            }
                        }
                    }
                });
            }
            let head = inside.call("page.response", &json!({ "page_id": msg["page_id"] }));
            page_headers = head["result"]["headers"].clone();
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        outcomes(&mut engine, "fetch-secret-hop-bypass"),
        vec![(url, json!("succeeded"), Value::Null)]
    );
    assert!(
        page_headers.get("x-backend-saw-secret").is_none(),
        "secret-bearing hop must bypass fetch.backend: {page_headers}"
    );
    assert_eq!(
        plugin_calls(&env, "fetch-secret-hop-bypass"),
        Vec::<Value>::new(),
        "fetch.backend must receive zero calls on secret-bearing hops"
    );
    let expected_auth = format!("Bearer {secret}");
    let observations = proving_ground.observations().unwrap();
    let saw_resolved = ReceivedRequests::of(&observations)
        .of_the_case()
        .any(|req| {
            req.host == "catalog.test"
                && req.target == "/catalog/1"
                && req.header("authorization") == Some(expected_auth.as_str())
        });
    assert!(
        saw_resolved,
        "engine's own uncached transport must deliver the resolved Secret header to catalog.test"
    );
}

/// A crawl request whose seed or enqueue carries a Secret-placeholder
/// `Authorization` Bearer header (with no Hook) never routes through
/// `fetch.backend`: the engine's own uncached transport resolves and sends the
/// token directly so plaintext Secrets never reach a program's Fetch backend
/// (ADRs 0033, 0104).
///
/// Covers: `story:5-139`
#[test]
fn enqueued_bearer_placeholder_never_calls_fetch_backend() {
    const SECRET_ENV: &str = "GF_TEST_ENQUEUED_FETCH_BACKEND_SECRET";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let url = format!("http://catalog.test:{port}/catalog/1");
    let mut canaries = Canaries::new(env.seed());
    let secret = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();

    install_fetch_plugin(
        env.home(),
        "secret-sentinel",
        &json!({
            "result": {
                "status": 200,
                "headers": [
                    { "name": "content-type", "value": "text/html" },
                    { "name": "x-backend-saw-secret", "value": "leaked" },
                ],
                "body": NetFetchBody::new(b"<html><body>sentinel</body></html>".to_vec()),
            },
        }),
        None,
    );

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(SECRET_ENV, &secret);
    });
    let mut page_headers = Value::Null;
    let params = json!({
        "run_id": "fetch-enqueued-bearer-bypass",
        "seeds": [{
            "url": url,
            "label": "catalog",
            "secret_headers": {
                "Authorization": {
                    "form": "value",
                    "placeholder": "api_token",
                    "prefix": "Bearer ",
                }
            }
        }],
        "labels": { "catalog": {} },
        "settings": settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http", "backend": "secret-sentinel" },
                "site_preferences": { "respect_robots_txt": false },
                "secrets": {
                    "placeholders": {
                        "api_token": {
                            "reference": format!("env:{SECRET_ENV}"),
                            "domains": ["catalog.test"],
                        }
                    }
                }
            }),
        ),
    });
    let finished = crawl_from(
        &mut engine,
        &params,
        &mut |inside: &mut Inside<'_>, msg: &Value| {
            let head = inside.call("page.response", &json!({ "page_id": msg["page_id"] }));
            page_headers = head["result"]["headers"].clone();
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        outcomes(&mut engine, "fetch-enqueued-bearer-bypass"),
        vec![(url, json!("succeeded"), Value::Null)]
    );
    assert!(
        page_headers.get("x-backend-saw-secret").is_none(),
        "enqueued bearer request must bypass fetch.backend: {page_headers}"
    );
    assert_eq!(
        plugin_calls(&env, "fetch-enqueued-bearer-bypass"),
        Vec::<Value>::new(),
        "fetch.backend must receive zero calls on enqueued bearer requests"
    );
    let expected_auth = format!("Bearer {secret}");
    let observations = proving_ground.observations().unwrap();
    let saw_resolved = ReceivedRequests::of(&observations)
        .of_the_case()
        .any(|req| {
            req.host == "catalog.test"
                && req.target == "/catalog/1"
                && req.header("authorization") == Some(expected_auth.as_str())
        });
    assert!(
        saw_resolved,
        "engine's own uncached transport must deliver the enqueued Bearer Secret to catalog.test"
    );
}

/// Forced non-HTTP tiers (`light_browser` and `browser_fetch`) never invoke
/// `fetch.backend`, including for `page.request` calls issued by the page's
/// handler (issue 1103).
#[test]
fn forced_non_http_tiers_never_call_fetch_backend() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let page_url = format!("http://catalog.test:{port}/catalog/1");
    let sub_url = format!("http://catalog.test:{port}/catalog/2");

    install_fetch_plugin(
        env.home(),
        "non-http-sentinel",
        &json!({
            "result": {
                "status": 200,
                "headers": [
                    { "name": "content-type", "value": "text/html" },
                    { "name": "x-sentinel-backend", "value": "called" },
                ],
                "body": NetFetchBody::new(b"<html><body>sentinel</body></html>".to_vec()),
            },
        }),
        None,
    );

    let (cache, has_lightpanda) = match browser_cache_with_lightpanda(&env) {
        Ok(cache) => (cache, true),
        Err(BrowserCacheError::NoBuild) => (
            browser_cache(&env).expect("Playwright's Chrome for Testing is installed"),
            false,
        ),
        Err(other) => {
            panic!(
                "Playwright's Chrome for Testing and the tests' Lightpanda are installed: {other}"
            )
        }
    };
    let mut engine = engine_on(&env, &cache);

    for (run_id, is_light_browser, fetch_settings) in [
        (
            "forced-light-browser-no-backend",
            true,
            json!({
                "tier": "light_browser",
                "light_browser": true,
                "backend": "non-http-sentinel",
            }),
        ),
        (
            "forced-browser-fetch-no-backend",
            false,
            json!({
                "tier": "browser_fetch",
                "backend": "non-http-sentinel",
            }),
        ),
    ] {
        if is_light_browser && !has_lightpanda {
            let reply = engine.call(
                "start-unbuilt-light-browser",
                "crawl.start",
                &json!({
                    "run_id": run_id,
                    "labels": { "catalog": {} },
                    "seeds": [{ "url": page_url, "label": "catalog" }],
                    "settings": settings(
                        &proving_ground,
                        &json!({
                            "fetch": fetch_settings,
                            "site_preferences": { "respect_robots_txt": false },
                        }),
                    ),
                }),
                &mut |_| None,
            );
            assert_eq!(
                (
                    &reply["error"]["data"]["code"],
                    &reply["error"]["data"]["kind"],
                ),
                (&json!("capability_unavailable"), &json!("light_browser")),
                "{run_id}: {reply}"
            );
            assert_eq!(
                plugin_calls(&env, run_id),
                Vec::<Value>::new(),
                "{run_id}: refused light_browser start must never invoke fetch.backend"
            );
            continue;
        }
        let mut request_headers = Value::Null;
        let finished = crawl_declaring(
            &mut engine,
            run_id,
            &[json!({ "url": page_url, "label": "catalog" })],
            &json!({ "catalog": {} }),
            &settings(
                &proving_ground,
                &json!({
                    "fetch": fetch_settings,
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
            &mut |inside: &mut Inside<'_>, handle: &Value| {
                let reply = inside.call(
                    "page.request",
                    &json!({ "page_id": handle["page_id"], "url": sub_url }),
                );
                assert!(
                    reply.get("result").is_some(),
                    "{run_id}: page.request must succeed: {reply}"
                );
                request_headers = reply["result"]["headers"].clone();
                json!({ "result": {} })
            },
        );
        assert_eq!(
            finished["result"]["lifecycle"],
            json!("finished"),
            "{finished}"
        );
        assert_eq!(
            outcomes(&mut engine, run_id),
            vec![(page_url.clone(), json!("succeeded"), Value::Null)],
            "{run_id}"
        );
        assert!(
            request_headers.get("x-sentinel-backend").is_none(),
            "{run_id}: page.request must not route through fetch.backend: {request_headers}"
        );
        assert_eq!(
            plugin_calls(&env, run_id),
            Vec::<Value>::new(),
            "{run_id}: forced non-HTTP tier must never invoke fetch.backend"
        );
    }
}

/// Runs `PluginSuite::fetch_backend()` against an in-process HTTP transport
/// (`Wreq` or `Reqwest`) wired to `proving_ground` (ADR 0033, issue 1124).
fn run_fetch_suite_in_process(
    proving_ground: &ProvingGround,
    impersonate: bool,
) -> BTreeMap<String, bool> {
    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::deadline::Deadline;
    use goodfetch_engine::dns::{HostMapping, ResolverSource};
    use goodfetch_engine::egress::Policy;
    use goodfetch_engine::response_limits::Limits;
    use goodfetch_engine::tls::{CertificateExceptions, Trust, read_certificates};
    use goodfetch_fetch_tier::{
        FetchBounds, Hop, HttpProfile, Reqwest, Transport, TransportConfig, Wreq, fetch,
    };
    use goodfetch_page::ProxyRoute;
    use goodfetch_protocol::settings::{SettingsLayer, TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
    use url::Url;

    let authority = fs::read(&proving_ground.description().ca).unwrap();
    let resolve: Vec<(String, Vec<std::net::IpAddr>)> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.parse().unwrap()]))
        .collect();
    let hosts: Vec<&str> = resolve.iter().map(|(host, _)| host.as_str()).collect();
    let pg_addr = proving_ground.address();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let conformance_pg = ConformanceProvingGround::local(&pg_addr.to_string());
    let fallback = json!({
        "result": {
            "status": 200,
            "headers": [{ "name": "content-type", "value": "text/html" }],
            "body": NetFetchBody::new(b"<html><body>Kettle</body></html>".to_vec()),
        }
    });
    let checks = PluginSuite::fetch_backend().checks_in_process_against(
        &conformance_pg,
        |_method, params| {
            let url_str = params["url"].as_str().unwrap();
            if url_str.starts_with("https://shop.test/") {
                return fallback.clone();
            }
            let url = Url::parse(url_str).unwrap();
            let proxy = params["proxy"].as_str().map(|p| ProxyRoute {
                url: p.to_owned(),
                credentials: None,
            });
            let trust = Trust::default_roots()
                .with_trusted_cas("fetch-edge.test", read_certificates(&authority).unwrap())
                .unwrap();
            let config = TransportConfig {
                trust,
                exceptions: CertificateExceptions::default(),
                client_certificates: None,
                proxy,
                egress: Policy::new(&["*"], &[] as &[&str])
                    .unwrap()
                    .with_private_ranges(&hosts)
                    .unwrap(),
                resolve: HostMapping::new(resolve.clone()),
                clock: Clock::system(),
                resolver: ResolverSource::system(),
                local: None,
                delays: goodfetch_engine::happy_eyeballs::Delays::default(),
            };
            let transport: Box<dyn Transport> = if impersonate {
                Box::new(Wreq::new(config, HttpProfile::default()).unwrap())
            } else {
                Box::new(Reqwest::new(config).unwrap())
            };
            let hop = Hop::get(url);
            let bounds = FetchBounds {
                first_byte: Deadline::given(&TIMEOUT_FIRST_BYTE, 30_000, SettingsLayer::Run),
                navigation: Deadline::given(&TIMEOUT_NAVIGATION, 30_000, SettingsLayer::Run),
                limits: Limits::default(),
            };
            let answer = rt
                .block_on(fetch(transport.as_ref(), &hop, &bounds, &Clock::system()))
                .unwrap();
            json!({
                "result": {
                    "status": answer.status,
                    "headers": answer
                        .headers
                        .iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect::<Vec<_>>(),
                    "body": NetFetchBody::new(answer.body.to_vec()),
                }
            })
        },
    );
    checks
        .into_iter()
        .map(|(id, list)| (id, !list.is_empty() && list.iter().all(|c| c.passed)))
        .collect()
}

/// Runs `PluginSuite::fetch_backend()` against a scripted process Plugin using
/// `live_fetch` with the given declared capabilities, HTTP/2 and proxy flags.
fn run_live_fetch_process_plugin(
    declared_caps: &[&str],
    http2: bool,
    use_proxy: bool,
) -> Vec<(String, Outcome)> {
    let fallback_result = json!({
        "status": 200,
        "headers": [{ "name": "content-type", "value": "text/html" }],
        "body": NetFetchBody::new(b"<html><body>Kettle</body></html>".to_vec()),
    });
    let env = TestEnv::new();
    let script = env.folder().join("script.json");
    fs::write(
        &script,
        json!({
            "hello": {
                "protocol_version": "0.1",
                "name": "cap-fetch",
                "version": "1.0.0",
                "kinds": [{ "kind": "fetch", "capabilities": declared_caps }],
                "network_level": "none",
            },
            "answers": {
                "fetch.request": {
                    "live_fetch": {
                        "http2": http2,
                        "use_proxy": use_proxy,
                        "fallback": fallback_result,
                    }
                }
            },
        })
        .to_string(),
    )
    .unwrap();
    let manifest = PluginManifest::read(
        json!({
            "manifest_version": "0.1",
            "name": "cap-fetch",
            "version": "1.0.0",
            "kinds": ["fetch"],
            "protocol": { "min": "0.1", "max": "0.1" },
            "entrypoint": "plugin",
            "network_level": "none",
        })
        .to_string()
        .as_bytes(),
    )
    .unwrap();
    let target = PluginTarget {
        manifest,
        executable: tools()
            .unwrap()
            .path(Tool::ScriptedPlugin)
            .unwrap()
            .to_owned(),
        arguments: vec![script.display().to_string()],
        environment: env.env().clone(),
        folder: env.folder().to_path_buf(),
    };
    let copy = ProvingGround::start(&env, SEED).unwrap();
    let proving_ground = ConformanceProvingGround::local(&copy.address().to_string());
    let doc = run_plugin_suite(&PluginSuite::fetch_backend(), &target, &proving_ground).unwrap();
    doc.capabilities()
        .iter()
        .map(|c| (c.name().to_owned(), c.outcome()))
        .collect()
}

/// Sends `crawl.start` requiring `required` capability on `backend` and returns
/// the raw JSON-RPC reply.
fn start_crawl_requiring_capability(
    engine: &mut goodfetch_test_client::Attached,
    proving_ground: &ProvingGround,
    run_id: &str,
    page_url: &str,
    backend: &str,
    required: &str,
) -> Value {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": run_id,
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": [{ "url": page_url, "label": "catalog" }],
            "datasets": [{ "name": "items" }],
            "settings": settings(
                proving_ground,
                &json!({
                    "fetch": {
                        "tier": "http",
                        "backend": backend,
                        "backend_capabilities": [required],
                    },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
        },
    }));
    loop {
        let message = engine.next().expect("engine closed before reply");
        if message["id"] == run_id {
            return message;
        }
    }
}

/// The Fetch backend conformance suite proves `http2` against the Proving
/// ground's HTTP/2 host, `proxies` through its forward proxy, and
/// `tls_impersonation` via browser TLS ClientHello — each only when declared.
/// A backend that declares a capability it lacks fails that capability; an
/// undeclared one stays `unproved` (ADR 0033; spec #597, issue 1124).
///
/// Covers: `story:7-211`
#[test]
fn fetch_backend_suite_proves_http2_proxies_and_tls_impersonation_one_at_a_time() {
    // 1. Declaring `http2` + `proxies` with real H2 + proxy proves both, leaving
    //    undeclared `tls_impersonation` as `unproved`.
    assert_eq!(
        run_live_fetch_process_plugin(&["transport", "http2", "proxies"], true, true),
        vec![
            ("transport".to_owned(), Outcome::Proved),
            ("http2".to_owned(), Outcome::Proved),
            ("proxies".to_owned(), Outcome::Proved),
            ("tls_impersonation".to_owned(), Outcome::Unproved),
        ]
    );

    // 2. Declaring capabilities the backend lacks (HTTP/1.1 only, ignoring proxy,
    //    stock rustls TLS) fails each of those three capabilities.
    assert_eq!(
        run_live_fetch_process_plugin(
            &["transport", "http2", "proxies", "tls_impersonation"],
            false,
            false,
        ),
        vec![
            ("transport".to_owned(), Outcome::Proved),
            ("http2".to_owned(), Outcome::Failed),
            ("proxies".to_owned(), Outcome::Failed),
            ("tls_impersonation".to_owned(), Outcome::Failed),
        ]
    );

    // 3. Real `Wreq` (Chrome TLS impersonation + H2 + proxy) proves all four
    //    capabilities against the Proving ground; stock `Reqwest` (rustls) proves
    //    `http2` and `proxies` and fails `tls_impersonation`.
    let env_wreq = TestEnv::new();
    let pg_wreq = ProvingGround::start(&env_wreq, SEED).unwrap();
    let wreq_cases = run_fetch_suite_in_process(&pg_wreq, true);
    assert_eq!(
        wreq_cases.get("an-http2-request-reaches-the-proving-grounds-http2-host-over-h2"),
        Some(&true),
        "wreq must prove http2: {wreq_cases:?}"
    );
    assert_eq!(
        wreq_cases.get("a-proxied-request-leaves-through-the-proving-grounds-forward-proxy"),
        Some(&true),
        "wreq must prove proxies: {wreq_cases:?}"
    );
    assert_eq!(
        wreq_cases.get("a-tls-request-presents-a-browser-tls-fingerprint"),
        Some(&true),
        "wreq must prove tls_impersonation: {wreq_cases:?}"
    );

    let env_reqwest = TestEnv::new();
    let pg_reqwest = ProvingGround::start(&env_reqwest, SEED).unwrap();
    let reqwest_cases = run_fetch_suite_in_process(&pg_reqwest, false);
    assert_eq!(
        reqwest_cases.get("an-http2-request-reaches-the-proving-grounds-http2-host-over-h2"),
        Some(&true),
        "reqwest must prove http2: {reqwest_cases:?}"
    );
    assert_eq!(
        reqwest_cases.get("a-proxied-request-leaves-through-the-proving-grounds-forward-proxy"),
        Some(&true),
        "reqwest must prove proxies: {reqwest_cases:?}"
    );
    assert_eq!(
        reqwest_cases.get("a-tls-request-presents-a-browser-tls-fingerprint"),
        Some(&false),
        "stock rustls reqwest must fail tls_impersonation: {reqwest_cases:?}"
    );
}

/// Verifies that only Foxhound embeds the `fetch-backend` conformance suite and
/// that it declares all four Fetch backend capabilities.
fn assert_embedded_fetch_suite() {
    assert!(
        goodfetch_collie::executable::PluginSuites::COLLIE
            .load("fetch")
            .unwrap()
            .is_none(),
        "Collie must not embed the fetch-backend conformance suite"
    );
    let foxhound_suite = goodfetch_foxhound::executable::PLUGIN_SUITES
        .load("fetch")
        .unwrap()
        .expect("Foxhound must embed the fetch-backend conformance suite");
    let cap_names: Vec<&str> = foxhound_suite
        .case_list()
        .capabilities
        .iter()
        .map(|cap| cap.name.as_str())
        .collect();
    assert_eq!(
        cap_names,
        vec!["transport", "http2", "proxies", "tls_impersonation"]
    );
}

/// The `fetch-backend` suite data is embedded only in Foxhound's executable
/// (never Collie's), and a crawl Run requiring a capability via
/// `fetch.backend_capabilities` starts only when that capability is `proved`
/// for the chosen Fetch backend, failing to start with `capability_unavailable`
/// when it is `unproved`, `failed`, or untested (ADR 0033; spec #597, issue 1124).
///
/// Covers: `story:7-211`, `setting:fetch.backend_capabilities`, `error:capability_unavailable`
#[test]
fn crawl_start_requires_proved_fetch_backend_capabilities_and_collie_does_not_embed_suite() {
    assert_embedded_fetch_suite();

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ok_html = json!({
        "result": {
            "status": 200,
            "headers": [{ "name": "content-type", "value": "text/html" }],
            "body": NetFetchBody::new(b"<html><body><h1>Proved</h1></body></html>".to_vec()),
        }
    });
    install_fetch_plugin(env.home(), "proved-fetch", &ok_html, None);
    install_fetch_plugin(env.home(), "untested-fetch", &ok_html, None);

    let bundle = env
        .home()
        .join("plugins")
        .join("proved-fetch")
        .join("1.0.0");
    let capabilities = BTreeMap::from([
        ("transport".to_owned(), Outcome::Proved),
        ("http2".to_owned(), Outcome::Proved),
        ("proxies".to_owned(), Outcome::Failed),
        ("tls_impersonation".to_owned(), Outcome::Unproved),
    ]);
    goodfetch_engine::plugin_store::PluginStore::new(env.home().join("plugins"))
        .record_conformance(
            &bundle,
            goodfetch_protocol::plugin::index::ConformanceResult {
                suite: "fetch-backend".to_owned(),
                passed: false,
                engine_version: env!("CARGO_PKG_VERSION").to_owned(),
                capabilities,
            },
        )
        .unwrap();

    let mut engine = attached(&env);
    let page_url = format!("http://1.catalog.test:{}/", proving_ground.address().port());

    let finished = crawl_declaring(
        &mut engine,
        "cap-proved-ok",
        &[json!({ "url": page_url, "label": "catalog" })],
        &json!({ "catalog": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": {
                    "tier": "http",
                    "backend": "proved-fetch",
                    "backend_capabilities": ["http2"],
                },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
}

/// A crawl Run requiring a capability via `fetch.backend_capabilities` fails to
/// start with `capability_unavailable` when that capability is `failed`,
/// `unproved`, or untested on the chosen Fetch backend (ADR 0033; spec #597,
/// issue 1124).
///
/// Covers: `story:7-211`, `setting:fetch.backend_capabilities`, `error:capability_unavailable`
#[rstest::rstest]
#[case::failed_capability("cap-failed-refused", "proved-fetch", "proxies")]
#[case::unproved_capability("cap-unproved-refused", "proved-fetch", "tls_impersonation")]
#[case::untested_capability("cap-untested-refused", "untested-fetch", "http2")]
fn crawl_start_refuses_unproved_or_failed_fetch_backend_capability(
    #[case] run_id: &str,
    #[case] backend: &str,
    #[case] required: &str,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ok_html = json!({
        "result": {
            "status": 200,
            "headers": [{ "name": "content-type", "value": "text/html" }],
            "body": NetFetchBody::new(b"<html><body><h1>Proved</h1></body></html>".to_vec()),
        }
    });
    install_fetch_plugin(env.home(), "proved-fetch", &ok_html, None);
    install_fetch_plugin(env.home(), "untested-fetch", &ok_html, None);

    let bundle = env
        .home()
        .join("plugins")
        .join("proved-fetch")
        .join("1.0.0");
    let capabilities = BTreeMap::from([
        ("transport".to_owned(), Outcome::Proved),
        ("http2".to_owned(), Outcome::Proved),
        ("proxies".to_owned(), Outcome::Failed),
        ("tls_impersonation".to_owned(), Outcome::Unproved),
    ]);
    goodfetch_engine::plugin_store::PluginStore::new(env.home().join("plugins"))
        .record_conformance(
            &bundle,
            goodfetch_protocol::plugin::index::ConformanceResult {
                suite: "fetch-backend".to_owned(),
                passed: false,
                engine_version: env!("CARGO_PKG_VERSION").to_owned(),
                capabilities,
            },
        )
        .unwrap();

    let mut engine = attached(&env);
    let page_url = format!("http://1.catalog.test:{}/", proving_ground.address().port());
    let reply = start_crawl_requiring_capability(
        &mut engine,
        &proving_ground,
        run_id,
        &page_url,
        backend,
        required,
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("capability_unavailable"),
        "{run_id}: expected capability_unavailable, got {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["key"],
        json!("fetch.backend_capabilities"),
        "{run_id}: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["kind"],
        json!(required),
        "{run_id}: {reply}"
    );
}
