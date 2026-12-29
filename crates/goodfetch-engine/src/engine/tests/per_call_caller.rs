//! Per-call trusted caller isolation on shared SDK Connections (Spec #4875,
//! ticket #4935; ADR 0092): a Framework adapter call carrying `_meta.acting_for_model`
//! runs within model permissions while inheriting trusted Connection settings,
//! without changing the Connection's own role for interleaved, reversed,
//! cancelled, failed, or reconnected direct program calls.

use goodfetch_counted_work::Row;
use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};

use super::daemon::{TOKEN, connect, daemon, the_pick};
use super::{attached_on, engine, engine_with, exchange, hello, request};
use crate::metrics::Metrics;

fn rpc_call(id: i64, method: &str, params: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    })
}

fn hello_with_settings(surface: &str, settings: Value) -> Value {
    let mut msg = hello("collie", "0.1");
    msg["params"]["surface"] = json!(surface);
    msg["params"]["settings"] = settings;
    msg
}

fn model_call(id: i64, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({ "raw": true, "form": "tool", "acting_for_model": true });
    rpc_call(id, method, &params)
}

fn direct_call(id: i64, method: &str, params: &Value) -> Value {
    rpc_call(id, method, params)
}

/// Interleaving allowed direct program calls, a permitted adapter tool call
/// inheriting trusted Connection proxy settings, and a refused adapter override
/// on one shared SDK Connection keeps each call's authority independent in both
/// orders, without ever mutating the Connection role.
///
/// Covers: `operation:run.start`, `operation:config.explain`, `error:setting_locked`
#[rstest]
#[case::direct_first(false)]
#[case::tool_first(true)]
fn interleaved_direct_and_adapter_calls_preserve_per_call_authority_and_trusted_inheritance(
    #[case] tool_first: bool,
) {
    let env = TestEnv::new();
    let approved_proxy = "http://approved-proxy.test:8080";
    let override_proxy = "http://override-proxy.test:9090";
    let connection_hello = hello_with_settings(
        "sdk_typescript",
        json!({ "proxy": { "server": approved_proxy } }),
    );

    let responses = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[connection_hello]).await;
            let _hello = client.next().await.unwrap();

            let mut out = Vec::new();
            let direct_override = |id| {
                direct_call(
                    id,
                    "run.start",
                    &json!({ "settings": { "proxy": { "server": override_proxy } } }),
                )
            };
            let tool_refused = |id| {
                model_call(
                    id,
                    "run.start",
                    json!({ "settings": { "proxy": { "server": override_proxy } } }),
                )
            };
            let tool_inherited = |id| model_call(id, "run.start", json!({}));

            let sequence = if tool_first {
                vec![
                    tool_refused(1),
                    tool_inherited(2),
                    direct_override(3),
                    tool_refused(4),
                    direct_override(5),
                ]
            } else {
                vec![
                    direct_override(1),
                    tool_refused(2),
                    tool_inherited(3),
                    direct_override(4),
                    tool_refused(5),
                ]
            };

            for req in sequence {
                client.send(&[req]).await;
                out.push(client.next().await.unwrap());
            }

            // Inspect inherited proxy on the permitted tool-started Run.
            let tool_run_id = if tool_first {
                out[1]["result"]["run_id"].as_str().unwrap().to_owned()
            } else {
                out[2]["result"]["run_id"].as_str().unwrap().to_owned()
            };
            client
                .send(&[model_call(
                    6,
                    "config.explain",
                    json!({ "run_id": tool_run_id, "keys": ["proxy.server"] }),
                )])
                .await;
            out.push(client.next().await.unwrap());
            out
        },
    );

    if tool_first {
        assert_eq!(
            responses[0]["error"]["data"]["code"],
            json!("setting_locked")
        );
        assert!(
            responses[1].get("result").is_some(),
            "tool inheriting trusted proxy must succeed: {}",
            responses[1]
        );
        assert!(
            responses[2].get("result").is_some(),
            "direct program override must succeed: {}",
            responses[2]
        );
        assert_eq!(
            responses[3]["error"]["data"]["code"],
            json!("setting_locked")
        );
        assert!(
            responses[4].get("result").is_some(),
            "following direct override must succeed: {}",
            responses[4]
        );
    } else {
        assert!(
            responses[0].get("result").is_some(),
            "direct program override must succeed: {}",
            responses[0]
        );
        assert_eq!(
            responses[1]["error"]["data"]["code"],
            json!("setting_locked")
        );
        assert!(
            responses[2].get("result").is_some(),
            "tool inheriting trusted proxy must succeed: {}",
            responses[2]
        );
        assert!(
            responses[3].get("result").is_some(),
            "following direct override must succeed: {}",
            responses[3]
        );
        assert_eq!(
            responses[4]["error"]["data"]["code"],
            json!("setting_locked")
        );
    }

    let explained_proxy = responses[5]["result"]["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == "proxy.server")
        .unwrap();
    assert_eq!(explained_proxy["value"], json!(approved_proxy));
}

/// Naming form (`_meta.form`) is strictly cosmetic: `form: "tool"` without
/// `acting_for_model` never restricts a program call, and `form: "typescript"`
/// with `acting_for_model: true` never relaxes a model call.
///
/// Covers: `operation:run.start`, `error:setting_locked`
#[test]
fn naming_form_never_confers_or_relaxes_authority() {
    let env = TestEnv::new();
    let mut conn_hello = hello("collie", "0.1");
    conn_hello["params"]["surface"] = json!("sdk_typescript");

    let responses = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[conn_hello]).await;
            let _ = client.next().await.unwrap();

            // Direct program call requesting tool-form hints keeps program rights.
            let tool_form_only = rpc_call(
                1,
                "run.start",
                &json!({
                    "_meta": { "raw": true, "form": "tool" },
                    "settings": { "proxy": { "server": "http://direct.test:8080" } }
                }),
            );
            // Model call requesting typescript-form hints stays restricted.
            let ts_form_model = rpc_call(
                2,
                "run.start",
                &json!({
                    "_meta": { "raw": true, "form": "typescript", "acting_for_model": true },
                    "settings": { "proxy": { "server": "http://model.test:8080" } }
                }),
            );

            client.send(&[tool_form_only]).await;
            let first = client.next().await.unwrap();
            client.send(&[ts_form_model]).await;
            let second = client.next().await.unwrap();
            (first, second)
        },
    );

    assert!(
        responses.0.get("result").is_some(),
        "form=tool alone must not restrict program: {}",
        responses.0
    );
    assert_eq!(
        responses.1["error"]["data"]["code"],
        json!("setting_locked")
    );
}

/// Restricted surfaces (`mcp`, `worker`, `http_listener`) stay monotonic:
/// `_meta.acting_for_model: false` and `_meta.form: "typescript"` never relax
/// a model-facing Connection.
///
/// Covers: `operation:run.start`, `error:setting_locked`
#[rstest]
#[case::mcp("mcp")]
#[case::worker("worker")]
#[case::http_listener("http_listener")]
fn restricted_surfaces_cannot_be_relaxed_by_meta(#[case] surface: &str) {
    let env = TestEnv::new();
    let mut conn_hello = hello("collie", "0.1");
    conn_hello["params"]["surface"] = json!(surface);

    let reply = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client| async move {
            client.send(&[conn_hello]).await;
            let _ = client.next().await.unwrap();
            client
                .send(&[rpc_call(
                    1,
                    "run.start",
                    &json!({
                        "_meta": { "acting_for_model": false, "form": "typescript" },
                        "settings": { "proxy": { "server": "http://escape.test:8080" } }
                    }),
                )])
                .await;
            client.next().await.unwrap()
        },
    );

    assert_eq!(reply["error"]["data"]["code"], json!("setting_locked"));
}

/// On a local person Connection (`cli`), a per-call `acting_for_model: true`
/// invocation cannot call a `Reach::PersonOnly` operation (`person_required`),
/// while the next direct CLI call on the same Connection still answers as a
/// person.
///
/// Covers: `operation:config.policy_read`, `error:person_required`
#[test]
fn acting_for_model_refuses_person_only_operation_on_person_connection() {
    let env = TestEnv::new();
    let (_, (refused, allowed)) = daemon(
        &engine(Product::Collie),
        &env,
        the_pick(),
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "cli",
                        "product_version": super::version(),
                        "needs": "collie",
                        "token": TOKEN,
                    }
                })])
                .await;
            let _ = client.next().await.unwrap();

            client
                .send(&[model_call(1, "config.policy_read", json!({}))])
                .await;
            let refused = client.next().await.unwrap();

            client
                .send(&[direct_call(2, "config.policy_read", &json!({}))])
                .await;
            let allowed = client.next().await.unwrap();
            (refused, allowed)
        },
    );

    assert_eq!(
        refused["error"]["data"]["code"],
        json!("person_required"),
        "{refused}"
    );
    assert!(
        allowed.get("result").is_some(),
        "subsequent direct CLI call must still act as person: {allowed}"
    );
}

/// Cancelling a call, hitting a failure, and reconnecting on a fresh
/// Connection leave subsequent calls with their own independent rights.
///
/// Covers: `operation:run.start`, `error:call_cancelled`, `error:setting_locked`
#[test]
fn cancel_failure_and_reconnect_preserve_independent_call_rights() {
    let env = TestEnv::new();
    let (_, (cancelled, failed, after_fail_direct, reconnected_model, reconnected_direct)) = daemon(
        &engine(Product::Collie),
        &env,
        the_pick(),
        |dialer| async move {
            let mut client = connect(&dialer).await;
            client
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "sdk_typescript",
                        "product_version": super::version(),
                        "needs": "collie",
                        "token": TOKEN,
                    }
                })])
                .await;
            let _ = client.next().await.unwrap();

            // Start a slow model call, then cancel it.
            client
                .send(&[
                    model_call(1, "test.wait", json!({})),
                    json!({ "jsonrpc": "2.0", "method": "$/cancel", "params": { "id": 1 } }),
                ])
                .await;
            let cancelled = client.next().await.unwrap();

            // Cause a model-call failure on a locked setting.
            client
                .send(&[model_call(
                    2,
                    "run.start",
                    json!({ "settings": { "proxy": { "server": "http://bad.test:8080" } } }),
                )])
                .await;
            let failed = client.next().await.unwrap();

            // Next direct call on the same Connection retains full program rights.
            client
                .send(&[direct_call(
                    3,
                    "run.start",
                    &json!({ "settings": { "proxy": { "server": "http://good.test:8080" } } }),
                )])
                .await;
            let after_fail_direct = client.next().await.unwrap();
            drop(client);

            // Reconnect and check both model and direct calls remain independent.
            let mut client2 = connect(&dialer).await;
            client2
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "hello",
                    "params": {
                        "protocol_version": "0.1",
                        "surface": "sdk_typescript",
                        "product_version": super::version(),
                        "needs": "collie",
                        "token": TOKEN,
                    }
                })])
                .await;
            let _ = client2.next().await.unwrap();

            client2
                .send(&[model_call(
                    4,
                    "run.start",
                    json!({ "settings": { "proxy": { "server": "http://bad2.test:8080" } } }),
                )])
                .await;
            let reconnected_model = client2.next().await.unwrap();

            client2
                .send(&[direct_call(
                    5,
                    "run.start",
                    &json!({ "settings": { "proxy": { "server": "http://good2.test:8080" } } }),
                )])
                .await;
            let reconnected_direct = client2.next().await.unwrap();
            (
                cancelled,
                failed,
                after_fail_direct,
                reconnected_model,
                reconnected_direct,
            )
        },
    );

    assert_eq!(
        cancelled["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancelled}"
    );
    assert_eq!(
        failed["error"]["data"]["code"],
        json!("setting_locked"),
        "{failed}"
    );
    assert!(
        after_fail_direct.get("result").is_some(),
        "{after_fail_direct}"
    );
    assert_eq!(
        reconnected_model["error"]["data"]["code"],
        json!("setting_locked"),
        "{reconnected_model}"
    );
    assert!(
        reconnected_direct.get("result").is_some(),
        "{reconnected_direct}"
    );
}

/// `test.surface` observes per-call `acts_for_model` through `CallContext::acts_for_model()`
/// without changing the Connection's own surface.
#[test]
fn surface_endpoint_observes_per_call_acting_for_model() {
    let mut sdk_hello = hello("collie", "0.1");
    sdk_hello["params"]["surface"] = json!("sdk_typescript");

    let received = exchange(
        &engine(Product::Collie),
        &[
            sdk_hello,
            request(1, "test.surface"),
            model_call(2, "test.surface", json!({})),
            request(3, "test.surface"),
        ],
    );

    assert_eq!(received[1]["result"]["acts_for_model"], json!(false));
    assert_eq!(received[2]["result"]["acts_for_model"], json!(true));
    assert_eq!(received[3]["result"]["acts_for_model"], json!(false));
}

/// Spec #4875 / #4936 (ADR 0092): an inline `recipe` object on `run.start`
/// cannot escalate a model caller's authority on either `Surface::Mcp` or a
/// shared `sdk_typescript` Connection carrying `_meta.acting_for_model: true`,
/// while a direct program `run.start` with the same inline `recipe` retains
/// Recipe authority.
/// Covers: `story:4-15`, `error:setting_locked`, `setting:proxy.kind`, `setting:proxy.sticky_lifetime`
#[test]
fn inline_recipe_in_run_start_cannot_escalate_model_caller_authority() {
    fn reply_for(replies: &[Value], id: i64) -> &Value {
        replies
            .iter()
            .find(|msg| msg.get("id") == Some(&json!(id)))
            .unwrap_or_else(|| panic!("missing reply for id {id} in {replies:?}"))
    }

    let inline_recipe = json!({
        "version": "0.1",
        "name": "escalation-probe",
        "product": "collie",
        "entry": { "steps": "index.steps.json" },
        "settings": {
            "proxy": {
                "kind": "mobile",
                "sticky_lifetime": 60000
            }
        }
    });

    // 1. Shared SDK Connection: model call with inline recipe is refused,
    //    interleaved direct program call with the same inline recipe succeeds.
    let mut sdk_hello = hello("collie", "0.1");
    sdk_hello["params"]["surface"] = json!("sdk_typescript");
    let sdk_replies = exchange(
        &engine(Product::Collie),
        &[
            sdk_hello,
            model_call(
                1,
                "run.start",
                json!({ "run_id": "model-recipe-blocked", "recipe": inline_recipe.clone() }),
            ),
            rpc_call(
                2,
                "run.start",
                &json!({ "run_id": "program-recipe-allowed", "recipe": inline_recipe.clone() }),
            ),
        ],
    );
    let model_reply = reply_for(&sdk_replies, 1);
    let direct_reply = reply_for(&sdk_replies, 2);
    assert_eq!(
        model_reply["error"]["data"]["code"],
        json!("setting_locked"),
        "shared SDK model call with inline recipe must fail: {model_reply}"
    );
    assert_eq!(
        model_reply["error"]["data"]["key"],
        json!("proxy.kind"),
        "{model_reply}"
    );
    assert!(
        direct_reply.get("result").is_some(),
        "direct program call with inline recipe must succeed: {direct_reply}"
    );

    // 2. Native `Surface::Mcp` Connection: inline recipe with model-restricted
    //    settings is refused identically.
    let mut mcp_hello = hello("collie", "0.1");
    mcp_hello["params"]["surface"] = json!("mcp");
    let mcp_replies = exchange(
        &engine(Product::Collie),
        &[
            mcp_hello,
            rpc_call(
                1,
                "run.start",
                &json!({ "run_id": "mcp-recipe-blocked", "recipe": inline_recipe }),
            ),
        ],
    );
    let mcp_reply = reply_for(&mcp_replies, 1);
    assert_eq!(
        mcp_reply["error"]["data"]["code"],
        json!("setting_locked"),
        "MCP surface inline recipe must fail: {mcp_reply}"
    );
    assert_eq!(
        mcp_reply["error"]["data"]["key"],
        json!("proxy.kind"),
        "{mcp_reply}"
    );
}

fn read_e1(work: &goodfetch_counted_work::CountedWork) -> (u64, u64, u64, u64) {
    (
        work.read(Row::MessageEncodes),
        work.read(Row::MessageDecodes),
        work.read(Row::MessageDeepCopies),
        work.read(Row::MessageStoreReads),
    )
}

fn diff_e1(before: (u64, u64, u64, u64), after: (u64, u64, u64, u64)) -> (u64, u64, u64, u64) {
    (
        after.0 - before.0,
        after.1 - before.1,
        after.2 - before.2,
        after.3 - before.3,
    )
}

/// Spec #4875 / #4939 (ADR 0140): E1 per RPC message keeps at most one decode,
/// at most one encode, zero full copies, and zero response-shaping store reads
/// across at least three admitted per-call model invocations, three refused
/// person-only attempts (carrying forged `form` / arguments), and three direct
/// control calls on a shared Connection.
#[test]
fn e1_counted_work_stays_within_register_limits_across_model_and_person_only_calls() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let (_, (admitted_deltas, refused_deltas, direct_deltas)) = daemon(
        &engine(Product::Collie).with_metrics(metrics),
        &env,
        the_pick(),
        |dialer| {
            let work = work.clone();
            async move {
                let mut client = connect(&dialer).await;
                client
                    .send(&[json!({
                        "jsonrpc": "2.0", "id": 0, "method": "hello",
                        "params": {
                            "protocol_version": "0.1", "surface": "cli",
                            "product_version": super::version(), "needs": "collie", "token": TOKEN,
                        }
                    })])
                    .await;
                let _ = client.next().await.unwrap();

                let mut admitted_deltas = Vec::new();
                for idx in 0..3 {
                    let before = read_e1(&work);
                    client
                        .send(&[model_call(10 + idx, "test.surface", json!({}))])
                        .await;
                    let reply = client.next().await.unwrap();
                    assert_eq!(reply["result"]["acts_for_model"], json!(true), "{reply}");
                    admitted_deltas.push(diff_e1(before, read_e1(&work)));
                }

                let mut refused_deltas = Vec::new();
                for (idx, forged_form) in ["cli", "typescript", "tool"].into_iter().enumerate() {
                    let before = read_e1(&work);
                    client
                        .send(&[rpc_call(
                            20 + i64::try_from(idx).unwrap(),
                            "config.policy_read",
                            &json!({
                                "_meta": { "raw": true, "form": forged_form, "acting_for_model": true }
                            }),
                        )])
                        .await;
                    let reply = client.next().await.unwrap();
                    assert_eq!(
                        reply["error"]["data"]["code"],
                        json!("person_required"),
                        "forged form `{forged_form}` must not bypass person_required: {reply}"
                    );
                    refused_deltas.push(diff_e1(before, read_e1(&work)));
                }

                let mut direct_deltas = Vec::new();
                for idx in 0..3 {
                    let before = read_e1(&work);
                    client
                        .send(&[direct_call(30 + idx, "test.surface", &json!({}))])
                        .await;
                    let reply = client.next().await.unwrap();
                    assert_eq!(reply["result"]["acts_for_model"], json!(false), "{reply}");
                    direct_deltas.push(diff_e1(before, read_e1(&work)));
                }
                (admitted_deltas, refused_deltas, direct_deltas)
            }
        },
    );

    for (label, deltas) in [
        ("admitted_model", &admitted_deltas),
        ("refused_person_only", &refused_deltas),
        ("direct_control", &direct_deltas),
    ] {
        assert!(deltas.len() >= 3, "{label}: expected >= 3 units");
        for (encodes, decodes, deep_copies, store_reads) in deltas {
            assert!(*encodes <= 1, "{label} E1.encodes > 1: {deltas:?}");
            assert!(*decodes <= 1, "{label} E1.decodes > 1: {deltas:?}");
            assert_eq!(*deep_copies, 0, "{label} E1.deep_copies != 0: {deltas:?}");
            assert_eq!(*store_reads, 0, "{label} E1.store_reads != 0: {deltas:?}");
        }
    }
}
