//! The engine's requests to the program, such as the Crawl requests a
//! crawl's handlers answer (ADR 0093): a Connection hands out each
//! method's requests as a stream, the program answers each once, with a
//! result or an error object, and one it drops unanswered goes back to the
//! engine as `call_cancelled` by the program (ADRs 0093 and 0102). Over a
//! peer the test plays on the in-memory network, and over stdio with the
//! Scripted engine as the Attached engine.

use std::future::Future;

use goodfetch_collie_client::transport::{AttachedEngine, Endpoint, Network};
use goodfetch_collie_client::{BoxError, ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_protocol::engine::{ENGINE_INFO, EngineInfoParams};
use goodfetch_test_support::{ATTACHED_SCRIPT, TestEnv, Tool, tools};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use crate::connection::{hello, reply, scripted};

/// The method the tests serve.
const HANDLE: &str = "crawl_request.handle";

/// What the played engine answers `hello` with.
fn said() -> Value {
    json!({
        "protocol_version": "0.1",
        "product": "collie",
        "product_version": "0.0.0",
        "engine_instance": "01J0000000000000000000000",
    })
}

/// The engine's request `id` of `method` with `params`, as one line.
fn request(id: &Value, method: &str, params: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .unwrap();
    line.push(b'\n');
    line
}

/// The error a dropped request is answered with (ADR 0102), its message
/// aside: a failure is matched on its Error code.
fn dropped() -> Value {
    json!({
        "code": -32006,
        "data": {"code": "call_cancelled", "retryable": false, "by": "program"},
    })
}

/// The error a request of a method no stream serves is answered with, its
/// message aside.
fn unserved() -> Value {
    json!({
        "code": -32601,
        "data": {"code": "method_not_found", "retryable": false},
    })
}

/// The error of the Client's answer `line` to the request `id`, its message
/// taken out.
fn error_of(line: &str, id: &Value) -> Value {
    let mut answer: Value = serde_json::from_str(line).unwrap();
    assert_eq!(answer["jsonrpc"], "2.0");
    assert_eq!(&answer["id"], id);
    let mut error = answer["error"].take();
    let message = error.as_object_mut().unwrap().remove("message").unwrap();
    assert!(message.is_string(), "an error has a message");
    error
}

/// `error` with `message`, as the Scripted engine reads an answer: whole.
fn with_message(mut error: Value, message: &str) -> Value {
    error["message"] = json!(message);
    error
}

/// The handler's own failure the tests answer with.
fn failure() -> Value {
    json!({
        "code": -32001,
        "message": "the program's code failed with BoxError: invalid digit found in string",
        "data": {
            "code": "handler_failed",
            "retryable": true,
            "exception_type": "BoxError",
            "exception_message": "invalid digit found in string",
            "exception_stack": "",
        },
    })
}

/// A handler of the program's own, which `?` turns any error into a
/// `BoxError` in (ADR 0109).
fn handle(text: &str) -> Result<u32, BoxError> {
    Ok(text.parse::<u32>()?)
}

/// The code the engine's handler requests fail with when the program's
/// own handler fails.
fn handler_failed() -> ErrorCode {
    ErrorCode::new("handler_failed").unwrap()
}

/// Opens a Connection over `network` on the runtime driving the test.
async fn open(network: &Network, endpoint: &Endpoint) -> ClientConnection {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        network,
        endpoint,
        hello(),
    )
    .await
    .unwrap();
    connection
}

/// Covers: `story:11-60`
#[test]
fn the_program_answers_the_engines_requests_with_a_result_and_with_an_error_object() {
    let (network, incoming) = scripted();
    let (serving, served) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            served.await.unwrap();
            writer
                .write_all(&request(&json!(1), HANDLE, &json!({"n": 1})))
                .await
                .unwrap();
            writer
                .write_all(&request(&json!("two"), HANDLE, &json!({"n": 2})))
                .await
                .unwrap();
            let answered: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                answered,
                json!({"jsonrpc": "2.0", "id": 1, "result": {"handled": 1}})
            );
            let failed: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(
                failed,
                json!({"jsonrpc": "2.0", "id": "two", "error": failure()})
            );
            assert_eq!(lines.next_line().await.unwrap(), None, "the Client closed");
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            let mut requests = connection.handler_requests(HANDLE).unwrap();
            serving.send(()).unwrap();
            let first = requests.next().await.unwrap();
            assert_eq!(first.method(), HANDLE);
            assert_eq!(first.params(), &json!({"n": 1}));
            first.answer(json!({"handled": 1})).unwrap();
            let second = requests.next().await.unwrap();
            assert_eq!(second.params(), &json!({"n": 2}));
            second
                .fail(handle("two").unwrap_err(), handler_failed())
                .unwrap();
            connection.close().await.unwrap();
            assert!(
                requests.next().await.is_none(),
                "a closed Connection ends its streams"
            );
        };
        tokio::join!(peer, program);
    });
}

/// Covers: `story:11-60`, `error:call_cancelled`
#[test]
fn a_dropped_request_is_answered_as_cancelled_by_the_program_and_the_connection_keeps_serving() {
    let (network, incoming) = scripted();
    let (serving, served) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            served.await.unwrap();
            writer
                .write_all(&request(&json!(7), HANDLE, &json!({})))
                .await
                .unwrap();
            let given_back = lines.next_line().await.unwrap().unwrap();
            assert_eq!(error_of(&given_back, &json!(7)), dropped());
            writer
                .write_all(&request(&json!(8), HANDLE, &json!({})))
                .await
                .unwrap();
            let answered: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(answered, json!({"jsonrpc": "2.0", "id": 8, "result": {}}));
            (lines, writer)
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            let mut requests = connection.handler_requests(HANDLE).unwrap();
            serving.send(()).unwrap();
            drop(requests.next().await.unwrap());
            requests.next().await.unwrap().answer(json!({})).unwrap();
            connection
        };
        let (peer, connection) = tokio::join!(peer, program);
        connection.close().await.unwrap();
        drop(peer);
    });
}

/// Runs `program` on a Connection whose played engine answers `hello` and
/// then sends nothing until the Client closes, which `program` does.
fn on_a_quiet_connection<F, Fut>(program: F)
where
    F: FnOnce(ClientConnection) -> Fut,
    Fut: Future<Output = ()>,
{
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            assert_eq!(lines.next_line().await.unwrap(), None, "the Client closed");
        };
        let program = async { program(open(&network, &Endpoint::InMemory).await).await };
        tokio::join!(peer, program);
    });
}

#[test]
fn a_request_of_a_method_no_stream_serves_is_answered_with_the_method_error() {
    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            writer
                .write_all(&request(&json!(1), "nobody.serves", &json!({})))
                .await
                .unwrap();
            let refused = lines.next_line().await.unwrap().unwrap();
            assert_eq!(error_of(&refused, &json!(1)), unserved());
            (lines, writer)
        };
        let program = async { open(&network, &Endpoint::InMemory).await };
        let (peer, connection) = tokio::join!(peer, program);
        connection.close().await.unwrap();
        drop(peer);
    });
}

#[test]
fn a_second_stream_of_a_served_method_is_refused() {
    on_a_quiet_connection(|connection| async move {
        let _serving = connection.handler_requests(HANDLE).unwrap();
        assert!(matches!(
            connection.handler_requests(HANDLE),
            Err(error) if error.code() == ErrorCode::INTERNAL && error.message().contains(HANDLE)
        ));
        connection.close().await.unwrap();
    });
}

#[test]
fn a_dropped_stream_frees_its_method() {
    on_a_quiet_connection(|connection| async move {
        drop(connection.handler_requests(HANDLE).unwrap());
        assert!(connection.handler_requests(HANDLE).is_ok());
        connection.close().await.unwrap();
    });
}

#[test]
fn a_closed_connection_opens_no_stream() {
    on_a_quiet_connection(|connection| async move {
        connection.close().await.unwrap();
        assert!(
            matches!(&connection.handler_requests(HANDLE), Err(error) if error.code() == ErrorCode::CLOSED)
        );
    });
}

#[test]
fn a_request_after_its_stream_is_dropped_is_answered_with_the_method_error() {
    let (network, incoming) = scripted();
    let (dropped_stream, stream_dropped) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            stream_dropped.await.unwrap();
            writer
                .write_all(&request(&json!(1), HANDLE, &json!({})))
                .await
                .unwrap();
            let refused = lines.next_line().await.unwrap().unwrap();
            assert_eq!(error_of(&refused, &json!(1)), unserved());
            (lines, writer)
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            drop(connection.handler_requests(HANDLE).unwrap());
            dropped_stream.send(()).unwrap();
            connection
        };
        let (peer, connection) = tokio::join!(peer, program);
        connection.close().await.unwrap();
        drop(peer);
    });
}

/// Covers: `error:call_cancelled`
#[test]
fn a_dropped_stream_answers_the_requests_it_held_as_dropped() {
    let (network, incoming) = scripted();
    let (serving, served) = oneshot::channel();
    let (held, holding) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            served.await.unwrap();
            for id in [1, 2] {
                writer
                    .write_all(&request(&json!(id), HANDLE, &json!({})))
                    .await
                    .unwrap();
            }
            // The Client reads its input in order, so once the third
            // request's answer comes, the stream holds the first two.
            writer
                .write_all(&request(&json!(3), "nobody.serves", &json!({})))
                .await
                .unwrap();
            let refused = lines.next_line().await.unwrap().unwrap();
            assert_eq!(error_of(&refused, &json!(3)), unserved());
            held.send(()).unwrap();
            let mut given_back = Vec::new();
            for _ in 0..2 {
                let answer = lines.next_line().await.unwrap().unwrap();
                let id: Value = serde_json::from_str::<Value>(&answer).unwrap()["id"].take();
                assert_eq!(error_of(&answer, &id), dropped());
                given_back.push(id.as_i64().unwrap());
            }
            given_back.sort_unstable();
            assert_eq!(given_back, [1, 2]);
            (lines, writer)
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            let requests = connection.handler_requests(HANDLE).unwrap();
            serving.send(()).unwrap();
            holding.await.unwrap();
            drop(requests);
            connection
        };
        let (peer, connection) = tokio::join!(peer, program);
        connection.close().await.unwrap();
        drop(peer);
    });
}

#[test]
fn a_request_held_past_close_cannot_be_answered() {
    let (network, incoming) = scripted();
    let (serving, served) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let hello = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&hello, &said())).await.unwrap();
            served.await.unwrap();
            writer
                .write_all(&request(&json!(1), HANDLE, &json!({})))
                .await
                .unwrap();
            assert_eq!(lines.next_line().await.unwrap(), None, "the Client closed");
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            let mut requests = connection.handler_requests(HANDLE).unwrap();
            serving.send(()).unwrap();
            let held = requests.next().await.unwrap();
            connection.close().await.unwrap();
            assert!(
                matches!(&held.answer(json!({})), Err(error) if error.code() == ErrorCode::CLOSED)
            );
        };
        tokio::join!(peer, program);
    });
}

/// The Scripted engine's play: it sends requests over stdio and checks
/// each answer, a dropped one's included, before it sends the next. Its
/// player matches an answer whole, so the script names the messages too.
fn attached_script() -> Value {
    let request =
        |method: &str, n: u32| json!({"send": {"request": {"method": method, "params": {"n": n}}}});
    json!({
        "description": "An Attached engine sends the program requests of a method it serves and of one it does not, and reads each answer: a result, the handler's error object, the method error, and call_cancelled for the request it dropped.",
        "steps": [
            {"expect": {"method": "hello", "params": serde_json::to_value(hello()).unwrap()}},
            {"reply": {"result": said()}},
            // The program's call comes once it serves the method, as a
            // crawl's start would: a request sent before would find no stream.
            {"expect": {"method": ENGINE_INFO.name, "params": serde_json::to_value(EngineInfoParams::default()).unwrap()}},
            {"reply": {"result": {}}},
            request(HANDLE, 1),
            {"await_reply": {"result": {"handled": 1}}},
            request(HANDLE, 2),
            {"await_reply": {"error": failure()}},
            request("nobody.serves", 3),
            {"await_reply": {"error": with_message(unserved(), "this Client serves no `nobody.serves`")}},
            request(HANDLE, 4),
            {"await_reply": {"error": with_message(dropped(), "the program dropped the engine's request without answering it")}},
            request(HANDLE, 5),
            {"await_reply": {"result": {"handled": 5}}},
        ],
    })
}

/// Covers: `story:11-60`, `error:call_cancelled`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Scripted engine's script before any async worker runs"
)]
fn an_attached_engine_reaches_the_program_over_stdio() {
    let env = TestEnv::new();
    let installed = env.home().join(ATTACHED_SCRIPT);
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::write(&installed, serde_json::to_vec(&attached_script()).unwrap()).unwrap();
    let engine = Endpoint::Attached(AttachedEngine {
        executable: tools()
            .unwrap()
            .path(Tool::ScriptedEngine)
            .unwrap()
            .to_path_buf(),
        environment: env
            .env()
            .iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect(),
    });
    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
        let connection = open(&Network::Os, &engine).await;
        let mut requests = connection.handler_requests(HANDLE).unwrap();
        let _info: Value = connection
            .call(ENGINE_INFO.name, &EngineInfoParams::default())
            .await
            .unwrap();
        let first = requests.next().await.unwrap();
        first.answer(json!({"handled": 1})).unwrap();
        requests
            .next()
            .await
            .unwrap()
            .fail(handle("two").unwrap_err(), handler_failed())
            .unwrap();
        drop(requests.next().await.unwrap());
        let last = requests.next().await.unwrap();
        assert_eq!(
            last.params(),
            &json!({"n": 5}),
            "the engine read every answer before"
        );
        last.answer(json!({"handled": 5})).unwrap();
        connection.close().await.unwrap();
    });
}

async fn drive_named_sdk_handler_peer(
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    >,
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ready_rx: oneshot::Receiver<()>,
    dropped_rx: oneshot::Receiver<()>,
) {
    let hello_line = lines.next_line().await.unwrap().unwrap();
    writer
        .write_all(&reply(&hello_line, &said()))
        .await
        .unwrap();
    ready_rx.await.unwrap();

    // 1. Extractor "alpha" answered, "beta" dropped unanswered -> extractor_unavailable (retryable).
    writer
        .write_all(&request(
            &json!(10),
            "extract.content",
            &json!({"url": "https://a.test", "html": "<p>a</p>", "handler": "alpha"}),
        ))
        .await
        .unwrap();
    writer
        .write_all(&request(
            &json!(11),
            "extract.content",
            &json!({"url": "https://b.test", "html": "<p>b</p>", "handler": "beta"}),
        ))
        .await
        .unwrap();
    let ans10: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert_eq!(ans10["id"], json!(10));
    assert_eq!(ans10["result"]["text"], json!("from-alpha"));

    let err11 = error_of(&lines.next_line().await.unwrap().unwrap(), &json!(11));
    assert_eq!(err11["data"]["code"], json!("extractor_unavailable"));
    assert_eq!(err11["data"]["retryable"], json!(true));
    assert_eq!(err11["data"]["extractor"], json!("beta"));

    // 2. Notification "pager" dropped unanswered -> notification_channel_unavailable (retryable).
    writer
        .write_all(&request(
            &json!(12),
            "notification.send",
            &json!({"event_id": "e1", "event": "run_failed", "text": "hi", "handler": "pager"}),
        ))
        .await
        .unwrap();
    let err12 = error_of(&lines.next_line().await.unwrap().unwrap(), &json!(12));
    assert_eq!(
        err12["data"]["code"],
        json!("notification_channel_unavailable")
    );
    assert_eq!(err12["data"]["retryable"], json!(true));
    assert_eq!(err12["data"]["channel"], json!("pager"));

    // 3. Secret "vault" dropped unanswered -> secret_unavailable.
    writer
        .write_all(&request(
            &json!(13),
            "secret.resolve",
            &json!({"reference": "plugin:vault:k", "handler": "vault"}),
        ))
        .await
        .unwrap();
    let err13 = error_of(&lines.next_line().await.unwrap().unwrap(), &json!(13));
    assert_eq!(err13["data"]["code"], json!("secret_unavailable"));
    assert_eq!(err13["data"]["provider"], json!("vault"));

    // 4. After "alpha" stream is dropped mid-Run, a new call fails immediately with extractor_unavailable.
    dropped_rx.await.unwrap();
    writer
        .write_all(&request(
            &json!(14),
            "extract.content",
            &json!({"url": "https://a.test/2", "html": "<p>2</p>", "handler": "alpha"}),
        ))
        .await
        .unwrap();
    let err14 = error_of(&lines.next_line().await.unwrap().unwrap(), &json!(14));
    assert_eq!(err14["data"]["code"], json!("extractor_unavailable"));
    assert_eq!(err14["data"]["retryable"], json!(true));
    assert_eq!(err14["data"]["extractor"], json!("alpha"));
}

/// Named SDK handler `EventStreams` route by `(kind, name)`, refuse undeclared
/// names and duplicate streams with `setting_invalid`, fail dropped calls
/// with each kind's `<kind>_unavailable` code, and drop held calls when the
/// stream is dropped mid-Run without holding any open.
///
/// Covers: `story:7-74`, `error:setting_invalid`, `error:extractor_unavailable`, `error:notification_channel_unavailable`
#[test]
fn named_sdk_handler_streams_route_reject_duplicates_and_fail_unavailable_on_drop() {
    use std::collections::{BTreeMap, BTreeSet};

    let (network, incoming) = scripted();
    let (ready_tx, ready_rx) = oneshot::channel();
    let (dropped_tx, dropped_rx) = oneshot::channel();
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            drive_named_sdk_handler_peer(&mut lines, &mut writer, ready_rx, dropped_rx).await;
            (lines, writer)
        };
        let program = async {
            let mut hello_params = hello();
            hello_params.handlers = BTreeMap::from([
                (
                    "extract".to_owned(),
                    BTreeSet::from(["alpha".to_owned(), "beta".to_owned()]),
                ),
                (
                    "notification".to_owned(),
                    BTreeSet::from(["pager".to_owned()]),
                ),
                ("secret".to_owned(), BTreeSet::from(["vault".to_owned()])),
            ]);
            let (connection, _said) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello_params,
            )
            .await
            .unwrap();

            // Undeclared name -> setting_invalid.
            let undeclared = connection.extract_requests("unknown").unwrap_err();
            assert_eq!(undeclared.code(), ErrorCode::SETTING_INVALID);

            let mut alpha = connection.extract_requests("alpha").unwrap();
            // Duplicate stream -> setting_invalid.
            let dup = connection.extract_requests("alpha").unwrap_err();
            assert_eq!(dup.code(), ErrorCode::SETTING_INVALID);

            let mut beta = connection.extract_requests("beta").unwrap();
            let mut pager = connection.notification_requests("pager").unwrap();
            let mut vault = connection.secret_provider_requests("vault").unwrap();
            ready_tx.send(()).unwrap();

            let call10 = alpha.next().await.unwrap().unwrap();
            call10
                .answer(
                    goodfetch_protocol::plugin::extractor::ExtractContentResult {
                        title: None,
                        text: "from-alpha".to_owned(),
                        markdown: "from-alpha".to_owned(),
                        metadata: std::collections::BTreeMap::new(),
                    },
                )
                .unwrap();

            // Drop calls unanswered -> each kind's unavailable error.
            drop(beta.next().await.unwrap().unwrap());
            drop(pager.next().await.unwrap().unwrap());
            drop(vault.next().await.unwrap().unwrap());

            // Drop stream mid-Run -> next call fails immediately with extractor_unavailable.
            drop(alpha);
            dropped_tx.send(()).unwrap();
            connection
        };
        let (peer, connection) = tokio::join!(peer, program);
        connection.close().await.unwrap();
        drop(peer);
    });
}

async fn drive_page_of_peer(
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    >,
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
) -> Vec<(String, Value)> {
    let mut recorded = Vec::new();
    let mut next_page = 0_u32;
    while let Some(line) = lines.next_line().await.unwrap() {
        let message: Value = serde_json::from_str(&line).unwrap();
        match message["method"].as_str() {
            Some("hello") => {
                writer.write_all(&reply(&line, &said())).await.unwrap();
            }
            Some("run.start") => {
                writer
                    .write_all(&reply(
                        &line,
                        &json!({
                            "run_id": "run-attempt-collie",
                            "lifecycle": "running",
                            "needs": "collie",
                            "started_as": "new",
                        }),
                    ))
                    .await
                    .unwrap();
            }
            Some(method @ ("session.new_page" | "run.new_page")) => {
                next_page += 1;
                recorded.push((method.to_owned(), message["params"].clone()));
                writer
                    .write_all(&reply(
                        &line,
                        &json!({
                            "page_id": format!("opened-{next_page}"),
                            "session_id": "session-1",
                        }),
                    ))
                    .await
                    .unwrap();
            }
            Some("page.close") => {
                writer.write_all(&reply(&line, &json!({}))).await.unwrap();
            }
            Some("run.abort" | "run.finish") => {
                writer
                    .write_all(&reply(
                        &line,
                        &json!({
                            "run_id": "run-attempt-collie",
                            "lifecycle": "stopped",
                            "verdict": "verified",
                            "completeness": "complete",
                            "started_at": "2026-01-01T00:00:00Z",
                            "ended_at": "2026-01-01T00:00:00Z",
                            "usage": {
                                "model": {
                                    "calls": 0,
                                    "tokens": 0,
                                    "input_tokens": 0,
                                    "cache_read_tokens": 0,
                                    "cache_write_tokens": 0,
                                    "output_tokens": 0,
                                    "reasoning_tokens": 0,
                                    "price": null,
                                },
                                "browser_time": 0,
                                "proxy_bytes": 0,
                                "requests": 0,
                            },
                        }),
                    ))
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }
    recorded
}

/// `Run::page_of(..., Some(attempt))` binds the returned page's `Session` so
/// `session().new_page()` attaches `(crawl_request_id, lease_epoch)` per
/// attempt, while `Run::page_of(..., None)` and `Run::new_page()` omit
/// `attempt` (#2288).
#[test]
fn page_of_attaches_attempt_pair_and_program_pages_omit_it() {
    use goodfetch_protocol::page::{PageAttempt, PageId, SessionId};

    let (network, incoming) = scripted();
    let runtime = goodfetch_test_support::runtime();
    let seen = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            drive_page_of_peer(&mut lines, &mut writer).await
        };
        let program = async {
            let connection = open(&network, &Endpoint::InMemory).await;
            let run = connection.start().await.unwrap();
            let handler_a = run.page_of(
                PageId("page-a".to_owned()),
                SessionId("session-1".to_owned()),
                Some(PageAttempt {
                    crawl_request_id: "req-a".to_owned(),
                    lease_epoch: 1,
                }),
            );
            let handler_b = run.page_of(
                PageId("page-b".to_owned()),
                SessionId("session-1".to_owned()),
                Some(PageAttempt {
                    crawl_request_id: "req-b".to_owned(),
                    lease_epoch: 2,
                }),
            );
            let program_page = run.page_of(
                PageId("page-p".to_owned()),
                SessionId("session-1".to_owned()),
                None,
            );

            let opened_a = handler_a.session().new_page().await.unwrap();
            let opened_b = handler_b.session().new_page().await.unwrap();
            let opened_program_session = program_page.session().new_page().await.unwrap();
            let opened_program_run = run.new_page().await.unwrap();

            connection.close().await.unwrap();
            drop((
                opened_a,
                opened_b,
                opened_program_session,
                opened_program_run,
                handler_a,
                handler_b,
                program_page,
                run,
            ));
        };
        let (recorded, ()) = tokio::join!(peer, program);
        recorded
    });

    assert_eq!(seen.len(), 4, "{seen:?}");
    assert_eq!(seen[0].0, "session.new_page");
    assert_eq!(
        seen[0].1["attempt"],
        json!({ "crawl_request_id": "req-a", "lease_epoch": 1 })
    );
    assert_eq!(seen[1].0, "session.new_page");
    assert_eq!(
        seen[1].1["attempt"],
        json!({ "crawl_request_id": "req-b", "lease_epoch": 2 })
    );
    assert_eq!(seen[2].0, "session.new_page");
    assert!(
        seen[2].1.get("attempt").is_none(),
        "program page_of(None) must omit attempt: {}",
        seen[2].1
    );
    assert_eq!(seen[3].0, "run.new_page");
    assert!(
        seen[3].1.get("attempt").is_none(),
        "program run.new_page must omit attempt: {}",
        seen[3].1
    );
}
