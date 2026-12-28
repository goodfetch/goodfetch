use std::time::Duration;

use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
use tokio::sync::mpsc;

use super::{HELLO_DEADLINE, Line, Relayed, hello};

/// Longer than any answer these tests wait for, so a call that never ends
/// fails the test instead of holding it (the runtime's clock is paused).
const HANG: Duration = Duration::from_secs(3600);

/// A Line over an in-memory pipe, its tasks `owner`'s, and the engine's
/// end of the pipe; lines that answer no call of the gateway's go to
/// `client`.
fn line(owner: &TaskOwner, client: Option<mpsc::Sender<String>>) -> (Line, DuplexStream) {
    let (gateway, engine) = tokio::io::duplex(4096);
    let (reader, writer) = tokio::io::split(gateway);
    (
        Line::open(BufReader::new(reader), writer, client, owner),
        engine,
    )
}

/// Covers: story:12-232
#[rstest]
#[case::collies_engine(Product::Collie)]
#[case::foxhounds_engine(Product::Foxhound)]
fn the_gateways_hello_says_it_is_the_gateway_and_announces_the_engines_product(
    #[case] product: Product,
) {
    let sent = hello(product, None, None);

    assert_eq!((sent.surface, sent.needs), (Surface::Cloud, Some(product)));
}

#[test]
fn the_gateways_hello_for_a_client_names_the_clients_surface() {
    let relayed = Relayed {
        surface: Surface::Mcp,
        form: None,
        log_level: None,
        settings: serde_json::Map::new(),
        handlers: std::collections::BTreeMap::new(),
    };

    let sent = hello(Product::Collie, None, Some(&relayed));

    assert_eq!(
        (sent.surface, sent.client_surface),
        (Surface::Cloud, Some(Surface::Mcp))
    );
}

#[test]
fn a_call_on_an_engine_that_exits_before_it_answers_fails_instead_of_waiting() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (line, engine) = line(&owner, None);
        owner.spawn(async move {
            // The engine reads the request, then exits without answering.
            let mut lines = BufReader::new(engine).lines();
            let _ = lines.next_line().await;
        });

        let answered = tokio::time::timeout(HANG, line.call("run.start", json!({}))).await;

        assert!(matches!(answered, Ok(Err(_))), "{answered:?}");
    });
}

#[test]
fn a_hello_an_engine_never_answers_fails_at_its_deadline() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (line, _engine) = line(&owner, None);

        let answered =
            tokio::time::timeout(HANG, line.call_within("hello", json!({}), HELLO_DEADLINE)).await;

        assert!(
            matches!(&answered, Ok(Err(error)) if error.kind() == std::io::ErrorKind::TimedOut),
            "{answered:?}"
        );
    });
}

#[test]
fn an_engines_line_that_answers_no_call_of_the_gateways_reaches_the_client() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (client, mut received) = mpsc::channel(4);
        let (line, engine) = line(&owner, Some(client));
        owner.spawn(async move {
            let (reader, mut writer) = tokio::io::split(engine);
            let mut lines = BufReader::new(reader).lines();
            let Ok(Some(request)) = lines.next_line().await else {
                return;
            };
            let request: Value = serde_json::from_str(&request).unwrap();
            let mut answers = String::new();
            answers.push_str(&json!({"jsonrpc": "2.0", "id": 7, "result": {}}).to_string());
            answers.push('\n');
            answers.push_str(
                &json!({"jsonrpc": "2.0", "id": request["id"], "result": {"own": true}})
                    .to_string(),
            );
            answers.push('\n');
            let _ = writer.write_all(answers.as_bytes()).await;
            let _ = lines.next_line().await;
        });

        let answered = line.call("engine.info", json!({})).await.unwrap();

        assert_eq!(
            (answered["result"].clone(), received.recv().await),
            (
                json!({"own": true}),
                Some(json!({"jsonrpc": "2.0", "id": 7, "result": {}}).to_string())
            )
        );
    });
}

#[test]
fn call_with_id_preserves_client_id_for_cancel_and_forwards_engine_requests_with_same_id() {
    goodfetch_test_support::runtime().block_on(async {
        let owner = TaskOwner::root(BlockingPolicy::Inline);
        let (client, mut received) = mpsc::channel(4);
        let (line, engine) = line(&owner, Some(client));
        let (seen_request_tx, seen_request_rx) = tokio::sync::oneshot::channel();
        owner.spawn(async move {
            let (reader, mut writer) = tokio::io::split(engine);
            let mut lines = BufReader::new(reader).lines();
            let Ok(Some(raw_request)) = lines.next_line().await else {
                return;
            };
            let request: Value = serde_json::from_str(&raw_request).unwrap();
            assert_eq!(request["id"], json!(42));
            assert_eq!(request["method"], json!("run.new_session"));

            // Engine sends a server-to-client request carrying the same numeric
            // ID; `Line::read` must forward it to `client` rather than matching
            // it as the response to the in-flight `call_with_id`.
            let engine_req = json!({
                "jsonrpc": "2.0",
                "id": 42,
                "method": "human.ask",
                "params": {},
            });
            let _ = writer.write_all(format!("{engine_req}\n").as_bytes()).await;
            let _ = seen_request_tx.send(());

            // Engine receives verbatim `$/cancel` naming the client's exact ID.
            let Ok(Some(raw_cancel)) = lines.next_line().await else {
                return;
            };
            let cancel: Value = serde_json::from_str(&raw_cancel).unwrap();
            assert_eq!(cancel["method"], json!("$/cancel"));
            assert_eq!(cancel["params"]["id"], json!(42));

            let reply = json!({
                "jsonrpc": "2.0",
                "id": 42,
                "error": {
                    "code": -32000,
                    "message": "cancelled",
                    "data": { "code": "call_cancelled" }
                }
            });
            let _ = writer.write_all(format!("{reply}\n").as_bytes()).await;
            let _ = lines.next_line().await;
        });

        let line = std::sync::Arc::new(line);
        let cancel_line = std::sync::Arc::clone(&line);
        owner.spawn(async move {
            let _ = seen_request_rx.await;
            let cancel = json!({
                "jsonrpc": "2.0",
                "method": "$/cancel",
                "params": { "id": 42 }
            });
            let _ = cancel_line.send(&cancel.to_string()).await;
        });

        let answered = tokio::time::timeout(
            HANG,
            line.call_with_id(json!(42), "run.new_session", json!({ "run_id": "r1" })),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(answered["id"], json!(42));
        assert_eq!(answered["error"]["data"]["code"], json!("call_cancelled"));
        assert_eq!(
            received.recv().await,
            Some(
                json!({
                    "jsonrpc": "2.0",
                    "id": 42,
                    "method": "human.ask",
                    "params": {},
                })
                .to_string()
            )
        );
    });
}
