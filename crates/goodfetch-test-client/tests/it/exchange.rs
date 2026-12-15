//! Requests in opposite directions can share an ID on one Connection.

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::log::LogLevel;
use goodfetch_test_client::{DaemonClient, Hello};
use goodfetch_test_support::{
    DaemonEndpoint, MESSAGE_DEADLINE, SCRIPTED_DAEMON_TOKEN, TestEnv, Tool, engine_script,
    reported_address, tools,
};
use serde_json::{Value, json};

/// Leave the navigation waiting for a route while the Client makes other calls.
fn navigate_with_route(mut send: impl FnMut(&Value)) {
    send(&json!({
        "jsonrpc": "2.0", "id": "route", "method": "page.route",
        "params": {"page_id": "page-1", "url": {"kind": "glob", "pattern": "**/*"}}
    }));
    send(&json!({
        "jsonrpc": "2.0", "id": "goto", "method": "page.goto",
        "params": {"page_id": "page-1", "url": "https://shop.test/cart"}
    }));
}

#[test]
fn only_a_handler_request_gets_an_answer_with_its_own_id() {
    let env = TestEnv::new();
    let mut command = env.process_command(tools().unwrap().path(Tool::ScriptedEngine).unwrap());
    command
        .args(["--mode", "tcp", "--script"])
        .arg(engine_script("daemon/health-during-hook.json"));
    let peer = env.spawn(&mut command).unwrap();
    let address = reported_address(&mut peer.child()).unwrap().address;
    let endpoint = DaemonEndpoint::Tcp(address.parse().unwrap());
    let mut client = DaemonClient::connect_within(&endpoint, MESSAGE_DEADLINE);
    let hello = Hello::needing(Product::Foxhound)
        .token(SCRIPTED_DAEMON_TOKEN)
        .with(|params| params.log_level = Some(LogLevel::Debug));
    assert_eq!(client.open(&hello)["result"]["product"], "foxhound");
    let crawl = json!({
        "run_id": "shop", "labels": {"page": {}},
        "seeds": [{"url": "https://shop.test/", "label": "page"}],
        "hooks": [{"name": "stamp", "stage": "before_request"}]
    });
    let started = client.call("start", "crawl.start", &crawl);
    let page = client.call(
        "page",
        "run.new_page",
        &json!({"run_id": started["result"]["run_id"]}),
    );
    assert_eq!(page["result"]["page_id"], "page-1");
    navigate_with_route(|message| client.send(message));
    let mut seen = Vec::new();

    // The Scripted engine numbers the route 1 and the Hook 2. It waits for
    // the Hook's answer before replying and rejects any extra answer up to EOF.
    let reply = client.call_handling(1, "daemon.health", &json!({}), &mut |params| {
        seen.push(params.clone());
        Some(json!({"result": {"headers": {"X-Hook": "1"}}}))
    });
    drop(client);

    let status = peer
        .wait_within(MESSAGE_DEADLINE)
        .unwrap()
        .expect("the peer exits");
    assert!(status.success(), "{status}");
    assert_eq!(
        seen,
        [json!({
            "run_id": "shop", "hook": "stamp", "stage": "before_request",
            "crawl_request": {
                "id": "1", "url": "https://shop.test/", "label": "page",
                "depth": 0, "method": "GET"
            },
            "attempt": 1, "lease_epoch": 1, "tier": "http"
        })]
    );
    assert_eq!(
        reply,
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"live": true, "ready": true, "unready": []}
        })
    );
}

#[cfg(unix)]
mod attached {
    //! The Scripted engine assigns numeric IDs and replies only to the last
    //! call. These stdio peers need string IDs and out-of-order replies.

    use goodfetch_test_client::Attached;

    use super::*;

    fn route(id: impl Into<Value>) -> Value {
        json!({
            "jsonrpc": "2.0", "id": id.into(), "method": "route.handle",
            "params": {
                "id": "route", "route_id": "route-1", "page_id": "page-1",
                "request": {
                    "url": "https://shop.test/cart", "method": "GET", "headers": {},
                    "resource_type": "document", "is_navigation_request": true
                }
            }
        })
    }

    /// The peer waits for the page and its route before starting the exchange.
    /// Only the negative framing case sends anything ahead of the hello reply.
    fn attached(
        env: &TestEnv,
        before_hello_reply: Option<Value>,
        exchange: &str,
        messages: &[Value],
    ) -> Attached {
        let opening = r#"
read -r hello
printf '%s' "$early"
echo '{"jsonrpc":"2.0","id":0,"result":{"product":"collie","product_version":"0.0.0","protocol_version":"0.1","engine_instance":"instance"}}'
read -r start
echo '{"jsonrpc":"2.0","id":"start","result":{"run_id":"shop","lifecycle":"running","needs":"collie","started_as":"new"}}'
read -r page
echo '{"jsonrpc":"2.0","id":"page","result":{"page_id":"page-1","session_id":"session-1"}}'
read -r route
read -r goto"#;
        let mut command = env.process_command("sh");
        command
            .args([
                "-ec",
                &[opening, exchange, "if read -r extra; then exit 1; fi"].join("\n"),
                "engine",
            ])
            .args(messages.iter().map(Value::to_string));
        if let Some(message) = before_hello_reply {
            command.env("early", format!("{message}\n"));
        }
        let mut engine = Attached::spawned(env, MESSAGE_DEADLINE, &mut command);
        let hello =
            Hello::needing(Product::Collie).with(|params| params.log_level = Some(LogLevel::Debug));
        let opened = engine.open(&hello);
        assert_eq!(opened["result"]["engine_instance"], "instance");
        let started = engine.ask("start", "run.start", &json!({"run_id": "shop"}));
        let page = engine.ask(
            "page",
            "run.new_page",
            &json!({"run_id": started["result"]["run_id"]}),
        );
        assert_eq!(page["result"]["page_id"], "page-1");
        navigate_with_route(|message| engine.send(message));
        engine
    }

    #[test]
    fn a_request_from_the_engine_may_share_the_call_id() {
        let env = TestEnv::new();
        let mut engine = attached(
            &env,
            None,
            r#"
read -r call
printf '%s\n' "$1"
echo '{"jsonrpc":"2.0","id":"shared","result":{"product":"collie","product_version":"0.0.0","protocol_version":"0.1","product_major":0}}'"#,
            &[route("shared")],
        );

        let reply = engine.call("shared", "engine.info", &json!({}), &mut |_| None);

        assert_eq!(
            reply,
            json!({
                "jsonrpc": "2.0", "id": "shared",
                "result": {"product": "collie", "product_version": "0.0.0", "protocol_version": "0.1", "product_major": 0}
            })
        );
        assert_eq!(engine.finish(), (vec![], true));
    }

    /// An unsolicited request before the hello reply is deliberately out
    /// of sequence. Neither it nor a request during cancellation is a reply.
    #[test]
    fn hello_and_cancellation_wait_for_replies_even_when_the_engine_reuses_their_ids() {
        let env = TestEnv::new();
        let sample = json!({
            "jsonrpc": "2.0", "method": "$/events",
            "params": {"id": "watch", "events": [{
                "position": 1, "event": "engine.system_info",
                "data": {
                    "level": "normal", "last_resort": false,
                    "memory": {
                        "allowance": 1_073_741_824, "allowance_source": "setting",
                        "used": 134_217_728, "browsers": 67_108_864, "host": "normal"
                    },
                    "cpu": {"parallelism": 4, "busy": 5, "tokio_busy": 1},
                    "concurrency": {
                        "http": {"floor": 1, "ceiling": 4, "target": 2, "in_use": 0},
                        "browser_page": {"floor": 1, "ceiling": 4, "target": 2, "in_use": 1},
                        "model_call": {"floor": 1, "ceiling": 4, "target": 2, "in_use": 0}
                    }
                }
            }]}
        });
        let mut engine = attached(
            &env,
            Some(route(0)),
            r#"
read -r subscribe
read -r credit
printf '%s\n' "$1"
read -r cancel
printf '%s\n' "$2"
echo '{"jsonrpc":"2.0","id":"watch","error":{"code":-32006,"message":"The call was cancelled by its Client.","data":{"code":"call_cancelled","retryable":false,"by":"client"}}}'"#,
            &[sample, route("watch")],
        );

        engine.wait_for_governor_samples("watch", 1);

        assert_eq!(engine.finish(), (vec![], true));
    }

    #[test]
    fn concurrent_calls_collect_only_their_own_replies_in_call_order() {
        let env = TestEnv::new();
        let mut engine = attached(
            &env,
            None,
            r#"
read -r other
read -r first
read -r second
read -r third
echo '{"jsonrpc":"2.0","id":13,"result":{"session_id":"third"}}'
echo '{"jsonrpc":"2.0","method":"$/log","params":{"level":"debug","target":"goodfetch::rpc::dispatch","message":"Dispatching a call."}}'
printf '%s\n' "$1"
echo '{"jsonrpc":"2.0","id":99,"result":{"session_id":"other"}}'
echo '{"jsonrpc":"2.0","id":7,"result":{"session_id":"second"}}'
echo '{"jsonrpc":"2.0","id":41,"result":{"session_id":"first"}}'"#,
            &[route(41)],
        );
        let params = json!({"run_id": "shop"});
        engine.send(&json!({
            "jsonrpc": "2.0", "id": 99, "method": "run.new_session", "params": params
        }));

        let replies = engine.at_once(&[
            (41, "run.new_session", params.clone()),
            (7, "run.new_session", params.clone()),
            (13, "run.new_session", params),
        ]);

        assert_eq!(
            replies,
            [
                json!({"jsonrpc": "2.0", "id": 41, "result": {"session_id": "first"}}),
                json!({"jsonrpc": "2.0", "id": 7, "result": {"session_id": "second"}}),
                json!({"jsonrpc": "2.0", "id": 13, "result": {"session_id": "third"}}),
            ]
        );
        assert_eq!(engine.finish(), (vec![], true));
    }
}
