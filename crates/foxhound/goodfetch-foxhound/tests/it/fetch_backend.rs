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
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use goodfetch_conformance::{
    PluginSuite, PluginTarget, ProvingGround as ConformanceProvingGround, run_plugin_suite,
};
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::plugin::PluginManifest;
use goodfetch_protocol::plugin::net::NetFetchBody;
use goodfetch_protocol::result_document::Outcome;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv, Tool, tools};
use serde_json::{Value, json};

use crate::attached;
use crate::fetch_tiers::{outcomes, settings};
use crate::frontier::{Inside, crawl_declaring};

/// The Proving ground's seed for Fetch backend tests.
const SEED: u64 = 1103;

/// Installs `goodfetch-scripted-plugin` in `home`'s Plugin store as a `fetch`
/// Plugin named `name`, answering `fetch.request` with `answer`, approved in
/// Operator policy and optionally given an Operator-configured `endpoint`
/// setting so its `net.fetch` callbacks can reach the local Proving ground.
fn install_fetch_plugin(home: &Path, name: &str, answer: &Value, endpoint: Option<&str>) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    let endpoint_section = endpoint.map_or_else(String::new, |url| {
        format!("[settings.plugins.{name}.settings]\nendpoint = \"{url}\"\n")
    });
    fs::write(
        &policy,
        format!("{written}\n[settings.plugins.{name}]\nallow = true\n{endpoint_section}"),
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
    if endpoint.is_some() {
        manifest["settings_schema"] = json!({
            "type": "object",
            "properties": { "endpoint": { "type": "string" } },
        });
    }
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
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
            json!({ "result": { "records": [] } })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    (headers, items)
}

/// A toy Fetch backend chosen by `fetch.backend` carries an `http` tier
/// request of a crawl against the Proving ground; when `fetch.backend` is
/// unset, the engine's own client carries it with zero Plugin calls.
///
/// Covers: story:7-201, plugin-kind:fetch, setting:fetch.backend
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
/// Covers: story:7-202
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
/// Covers: story:7-201, error:fetch_handler_failed, error:fetch_backend_unavailable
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
/// Covers: story:7-201, story:7-229, plugin-kind:fetch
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
            environment: BTreeMap::new(),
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
        vec![("transport".to_owned(), Outcome::Proved)]
    );
    assert_eq!(
        outcomes_of(&failed),
        vec![("transport".to_owned(), Outcome::Failed)]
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

/// Installs a third-party Fetch backend Plugin that declares
/// `permissions.grants: ["target_connections"]`, with optional
/// `approved.target_connections = true` and optional `settings.endpoint`.
fn install_target_connect_plugin(
    home: &Path,
    name: &str,
    answer: &Value,
    endpoint: Option<&str>,
    approve_target_connections: bool,
) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    let approved_section = if approve_target_connections {
        format!("[settings.plugins.{name}.approved]\ntarget_connections = true\n")
    } else {
        String::new()
    };
    let endpoint_section = endpoint.map_or_else(String::new, |url| {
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
        "permissions": {
            "grants": ["target_connections"],
        },
    });
    if endpoint.is_some() {
        manifest["settings_schema"] = json!({
            "type": "object",
            "properties": { "endpoint": { "type": "string" } },
        });
    }
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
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

/// Without `target_connections` approved in Operator policy, the engine fetches
/// the target itself (zero backend calls); with `target_connections` approved,
/// a third-party Fetch backend carries the call and its `net.connect` reaches
/// its call's target and its operator-configured endpoint while any other
/// destination is refused.
///
/// Covers: story:7-203, story:7-204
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

    install_target_connect_plugin(env.home(), "unapproved-tls", &ok_html, None, false);
    install_target_connect_plugin(
        env.home(),
        "approved-target",
        &connect_answer("catalog.test", target_port, &ok_html),
        None,
        true,
    );
    install_target_connect_plugin(
        env.home(),
        "approved-endpoint",
        &connect_answer("127.0.0.1", endpoint_port, &ok_html),
        Some(&endpoint_url),
        true,
    );
    install_target_connect_plugin(
        env.home(),
        "approved-other",
        &connect_answer("127.0.0.1", other_port, &ok_html),
        Some(&endpoint_url),
        true,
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
