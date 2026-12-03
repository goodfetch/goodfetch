#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::any::Any;

use goodfetch_protocol::foxhound::crawl::HandlerFailedDetails;
use goodfetch_protocol::foxhound::dataset::{
    DatasetDeclaration as WireDataset, DatasetDuplicateDetails, DatasetKeyInvalidDetails,
    KeyRefused,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Crawl, CrawlContext, DatasetDeclaration, panicked};
use crate::{Schema, error_code, schemars};

/// A Record whose title it may lack.
#[derive(schemars::JsonSchema, Serialize, Deserialize)]
struct Edition {
    isbn: String,
    title: Option<String>,
}

/// The editions Dataset, typed by its derived schema and keyed by `key`.
fn editions(key: &str) -> DatasetDeclaration<Edition> {
    DatasetDeclaration::new("editions")
        .schema(&Schema::derived())
        .key(&[key])
}

/// A second Dataset of one name, and a key on a field the schema does not
/// require, are refused as each is declared, before any connection; the
/// crawl declares the others alone, a Dataset without a schema keyed by
/// any field.
///
/// Covers: story:11-1057, error:dataset_duplicate, error:dataset_key_invalid
#[test]
fn a_second_dataset_and_a_key_its_schema_does_not_require_are_refused_as_declared() {
    let mut crawl = Crawl::new();
    crawl.dataset::<Value>("books").unwrap();

    let duplicate = crawl.dataset::<Edition>("books").unwrap_err();
    let not_required = crawl.dataset(editions("title")).unwrap_err();
    crawl.dataset(editions("isbn")).unwrap();
    crawl
        .dataset(DatasetDeclaration::<Value>::new("notes").key(&["page"]))
        .unwrap();

    assert_eq!(
        (duplicate.details(), not_required.details()),
        (
            Some(DatasetDuplicateDetails {
                dataset: "books".to_owned()
            }),
            Some(DatasetKeyInvalidDetails {
                dataset: "editions".to_owned(),
                refused: KeyRefused::NotRequired {
                    field: "title".to_owned()
                },
            }),
        )
    );
    // What `crawl.start` declares the Datasets with.
    assert_eq!(
        crawl.datasets,
        [
            WireDataset {
                name: "books".to_owned(),
                schema: None,
                key: Vec::new(),
            },
            WireDataset {
                name: "editions".to_owned(),
                schema: Some(Schema::<Edition>::derived().wire_schema().clone()),
                key: vec!["isbn".to_owned()],
            },
            WireDataset {
                name: "notes".to_owned(),
                schema: None,
                key: vec!["page".to_owned()],
            },
        ]
    );
}

/// What a handler's panic with `payload` fails its attempt with.
fn details_of(payload: &(dyn Any + Send)) -> HandlerFailedDetails {
    let error = panicked("page", payload);
    assert_eq!(error.code(), error_code::HANDLER_FAILED);
    error
        .details()
        .expect("invariant: a panic's error details its exception")
}

#[test]
fn a_handlers_panic_is_handler_failed_of_the_exception_type_panic() {
    let details = details_of(&"the shelf is gone");

    assert_eq!(
        details,
        HandlerFailedDetails {
            exception_type: "panic".to_owned(),
            exception_message: "the shelf is gone".to_owned(),
            exception_stack: String::new(),
        }
    );
}

/// A crawl that attaches a handler to one Label and none to another is
/// refused before its start is sent, with `label_unhandled`. The SDK
/// raises it itself, so no exercise record of a test that connects can show it (ADR
/// 0072): this test, which never reaches `rpc`, declares it.
///
/// Covers: error:label_unhandled
#[test]
fn a_label_left_unhandled_beside_a_handled_one_refuses_the_start_with_label_unhandled() {
    let mut crawl = Crawl::new();
    let page = crawl.label::<Value>("page").unwrap();
    let _detail = crawl.label::<Value>("detail").unwrap();
    crawl
        .handle(&page, |_ctx: CrawlContext<Value>| async { Ok(()) })
        .unwrap();

    let refused = crawl.start_params(Vec::new()).unwrap_err();

    assert_eq!(refused.code(), error_code::LABEL_UNHANDLED, "{refused}");
}

#[test]
fn a_panic_formatted_or_of_no_text_keeps_its_message_or_says_it_has_none() {
    let formatted = details_of(&format!("shelf {}", 3));
    let opaque = details_of(&7_u8);

    assert_eq!(
        [formatted.exception_message, opaque.exception_message],
        ["shelf 3", "a panic of no message"]
    );
}

/// One-shot in-memory [`goodfetch_collie_client::transport::Dial`] for SDK
/// handler-wiring tests.
struct ScriptedDial(crate::sync::Mutex<Option<goodfetch_collie_client::transport::Link>>);

impl goodfetch_collie_client::transport::Dial for ScriptedDial {
    fn dial(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::io::Result<goodfetch_collie_client::transport::Link>,
                > + Send
                + '_,
        >,
    > {
        let link = self.0.lock().take();
        Box::pin(async { link.ok_or_else(|| std::io::Error::other("dialed twice")) })
    }
}

/// Builds an in-memory client [`goodfetch_collie_client::transport::Network`]
/// paired with the peer's JSON-RPC lines reader and writer.
pub(crate) fn scripted_network() -> (
    goodfetch_collie_client::transport::Network,
    tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    use tokio::io::AsyncBufReadExt as _;

    let (client, peer) = tokio::io::duplex(64 * 1024);
    let (client_reader, client_writer) = tokio::io::split(client);
    let (peer_reader, peer_writer) = tokio::io::split(peer);
    let network = goodfetch_collie_client::transport::Network::in_memory(ScriptedDial(
        crate::sync::Mutex::new(Some(goodfetch_collie_client::transport::Link::new(
            client_reader,
            client_writer,
        ))),
    ));
    (
        network,
        tokio::io::BufReader::new(peer_reader).lines(),
        peer_writer,
    )
}

async fn write_json(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: &Value) {
    use tokio::io::AsyncWriteExt as _;

    let mut line = serde_json::to_vec(value).unwrap();
    line.push(b'\n');
    writer.write_all(&line).await.unwrap();
}

async fn write_result(
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    id: &Value,
    result: &Value,
) {
    write_json(
        writer,
        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
    )
    .await;
}

fn crawl_handle_request(run_id: &str, req_id: &str, epoch: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": format!("handle-{req_id}"),
        "method": "crawl_request.handle",
        "params": {
            "run_id": run_id,
            "crawl_request": {
                "id": req_id,
                "url": format!("https://shop.test/{req_id}"),
                "label": "page",
                "method": "GET",
            },
            "attempt": 1,
            "lease_epoch": epoch,
            "page_id": format!("page-{req_id}"),
            "session": { "id": "session-1", "proxy_tier": "none", "revalidate": false },
            "tier": "browser",
        },
    })
}

/// Runs an in-memory JSON-RPC fake engine that serves one `crawl.start`
/// followed by `attempts` (`(crawl_request_id, lease_epoch)`) in `session-1`,
/// records every `session.new_page` and `run.new_page` params payload, and
/// completes `run.report` / `run.finish` once every handler answered.
pub(crate) async fn run_fake_attempt_engine(
    mut lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    mut writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    run_id: &str,
    attempts: &[(&str, u64)],
) -> Vec<(String, Value)> {
    let mut recorded = Vec::new();
    let mut answers = 0_usize;
    let mut finish_id: Option<Value> = None;
    let mut next_page = 0_u32;

    while let Some(line) = lines.next_line().await.unwrap() {
        let message: Value = serde_json::from_str(&line).unwrap();
        let id = message["id"].clone();
        match message["method"].as_str() {
            Some("hello") => {
                write_result(
                    &mut writer,
                    &id,
                    &json!({
                        "protocol_version": "0.1", "product": "foxhound",
                        "product_version": "0.0.0", "engine_instance": "01J0000000000000000000000",
                    }),
                )
                .await;
            }
            Some("crawl.start") => {
                write_result(
                    &mut writer,
                    &id,
                    &json!({
                        "run_id": run_id, "lifecycle": "running", "needs": "foxhound",
                        "started_as": "new", "seeds": [],
                    }),
                )
                .await;
                for (req_id, epoch) in attempts {
                    write_json(&mut writer, &crawl_handle_request(run_id, req_id, *epoch)).await;
                }
            }
            Some(method @ ("session.new_page" | "run.new_page")) => {
                next_page += 1;
                recorded.push((method.to_owned(), message["params"].clone()));
                write_result(
                    &mut writer,
                    &id,
                    &json!({ "page_id": format!("opened-{next_page}"), "session_id": "session-1" }),
                )
                .await;
            }
            Some("run.report" | "run.finish") if answers >= attempts.len() => {
                write_result(&mut writer, &id, &finished_crawl_report(run_id)).await;
            }
            Some("run.report" | "run.finish") => finish_id = Some(id),
            Some("page.close") => write_result(&mut writer, &id, &json!({})).await,
            Some("run.abort") => {
                write_result(&mut writer, &id, &finished_crawl_report(run_id)).await;
            }
            None if id.is_string() => {
                assert!(
                    message.get("error").is_none(),
                    "handler returned error instead of result: {message}"
                );
                answers += 1;
                if answers >= attempts.len()
                    && let Some(pending) = finish_id.take()
                {
                    write_result(&mut writer, &pending, &finished_crawl_report(run_id)).await;
                }
            }
            _ => {}
        }
    }
    recorded
}

fn finished_crawl_report(run_id: &str) -> Value {
    json!({
        "run_id": run_id,
        "lifecycle": "finished",
        "completeness": "complete",
        "verdict": "verified",
        "started_at": "2026-01-01T00:00:00Z",
        "ended_at": "2026-01-01T00:00:01Z",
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
        "records": [],
        "learned_rules": [],
    })
}

pub(crate) fn foxhound_hello() -> goodfetch_protocol::connection::HelloParams {
    goodfetch_protocol::connection::HelloParams {
        needs: Some(goodfetch_protocol::catalog::Product::Foxhound),
        ..goodfetch_protocol::connection::HelloParams::new(
            goodfetch_protocol::connection::Surface::Rust,
            goodfetch_protocol::connection::ProductVersion::parse("0.0.0").unwrap(),
        )
    }
}

pub(crate) fn assert_attempt_new_pages(seen: &[(String, Value)], expected: &[(&str, u64)]) {
    let mut session_attempts: Vec<(String, u64)> = Vec::new();
    let mut run_new_pages = 0_usize;
    for (method, params) in seen {
        if method == "session.new_page" {
            let id = params["attempt"]["crawl_request_id"]
                .as_str()
                .expect("handler session.new_page must carry attempt.crawl_request_id")
                .to_owned();
            let epoch = params["attempt"]["lease_epoch"]
                .as_u64()
                .expect("handler session.new_page must carry attempt.lease_epoch");
            session_attempts.push((id, epoch));
        } else if method == "run.new_page" {
            run_new_pages += 1;
            assert!(
                params.get("attempt").is_none(),
                "program run.new_page must omit attempt: {params}"
            );
        }
    }
    session_attempts.sort();
    let mut expected: Vec<(String, u64)> = expected
        .iter()
        .map(|(id, epoch)| ((*id).to_owned(), *epoch))
        .collect();
    expected.sort();
    assert_eq!(session_attempts, expected);
    assert_eq!(run_new_pages, 1);
}

/// Async [`CrawlContext`] handlers bind `ctx.page()?.session().new_page()` to
/// their `(crawl_request_id, lease_epoch)`, while program `Run::new_page()`
/// omits `attempt` (#2288).
#[test]
fn async_crawl_handler_attaches_attempt_pair_on_session_new_page() {
    use std::sync::Arc;

    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};

    use super::{Seed, StartCrawl};
    use crate::crawl_requests::CrawlRequests;

    let (network, lines, writer) = scripted_network();
    let runtime = goodfetch_test_support::runtime();
    let seen = runtime.block_on(async {
        let peer = run_fake_attempt_engine(
            lines,
            writer,
            "run-async-crawl",
            &[("req-a", 1), ("req-b", 2)],
        );
        let program = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                foxhound_hello(),
            )
            .await
            .unwrap();
            let requests = Arc::new(CrawlRequests::default());
            let mut crawl = Crawl::new();
            let page = crawl.label::<Value>("page").unwrap();
            crawl
                .handle(&page, |ctx: CrawlContext<Value>| async move {
                    let _opened = ctx.page()?.session().new_page().await?;
                    Ok(())
                })
                .unwrap();

            let run = StartCrawl::new(
                &connection,
                &requests,
                &crawl,
                [Seed::new("https://shop.test/req-a", &page, Value::Null)],
            )
            .await
            .unwrap();
            let program_page = run.run.new_page().await.unwrap();
            let report = crawl.serve(&run).await.unwrap();
            assert_eq!(
                report.report.lifecycle,
                goodfetch_protocol::run::Lifecycle::Finished
            );
            drop(program_page);
            connection.close().await.unwrap();
        };
        let (recorded, ()) = tokio::join!(peer, program);
        recorded
    });

    assert_attempt_new_pages(&seen, &[("req-a", 1), ("req-b", 2)]);
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit tests drive an in-memory JSON-RPC mock peer on tokio::test"
)]
mod kept_response_surface {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_collie_client::transport::{Dial, Endpoint, Link, Network};
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
    use goodfetch_protocol::catalog::PROTOCOL_VERSION;
    use goodfetch_protocol::connection::HelloParams;
    use goodfetch_protocol::foxhound::crawl::CrawlRequestHandleParams;
    use goodfetch_protocol::page::route::UrlMatcher;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};

    use super::super::context::Attempt;
    use super::super::{CrawlContext, CrawlId};
    use crate::blocking;
    use crate::sync::Mutex;

    fn glob(pattern: &str) -> UrlMatcher {
        UrlMatcher::Glob {
            pattern: pattern.to_owned(),
        }
    }

    struct OnceDial(Mutex<Option<DuplexStream>>);

    impl Dial for OnceDial {
        fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
            let stream = self.0.lock().take();
            Box::pin(async move {
                let stream = stream.ok_or_else(|| io::Error::other("dialed more than once"))?;
                let (reader, writer) = tokio::io::split(stream);
                Ok(Link::new(reader, writer))
            })
        }
    }

    fn sample_response_json(request_id: &str, url: &str) -> Value {
        json!({
            "request_id": request_id,
            "url": url,
            "status": 200,
            "status_text": "OK",
            "headers": { "content-type": "application/json" },
            "from_service_worker": false,
        })
    }

    async fn write_line(writer: &mut tokio::io::WriteHalf<DuplexStream>, reply: &Value) {
        let mut raw = serde_json::to_vec(reply).unwrap();
        raw.push(b'\n');
        let _ = writer.write_all(&raw).await;
        let _ = writer.flush().await;
    }

    async fn run_mock_peer(
        server_end: DuplexStream,
        max_calls_in_flight: Option<u32>,
        hold_first_kept: bool,
        recorded: Arc<Mutex<Vec<(String, Value)>>>,
    ) {
        let (reader, mut writer) = tokio::io::split(server_end);
        let mut lines = BufReader::new(reader).lines();
        let mut held_id: Option<Value> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg["method"].as_str().unwrap_or("").to_owned();
            let id = msg.get("id").cloned();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);
            match method.as_str() {
                "hello" => {
                    let mut result = json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "product": "foxhound",
                        "product_version": "0.1.0",
                        "engine_instance": "test-engine",
                    });
                    if let Some(cap) = max_calls_in_flight {
                        result["max_calls_in_flight"] = json!(cap);
                    }
                    write_line(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    )
                    .await;
                }
                "run.start" => {
                    let result = json!({
                        "run_id": "run-1",
                        "lifecycle": "running",
                        "started_as": "new",
                        "needs": "foxhound",
                    });
                    write_line(
                        &mut writer,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    )
                    .await;
                }
                "$/cancel" => {
                    if let Some(pending) = held_id.take() {
                        write_line(
                            &mut writer,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": pending,
                                "error": {
                                    "code": -32000,
                                    "message": "cancelled",
                                    "data": {
                                        "code": "call_cancelled",
                                        "group": "engine",
                                        "retryable": false,
                                    }
                                }
                            }),
                        )
                        .await;
                    }
                }
                "crawl_request.kept_response" => {
                    recorded.lock().push((method, params));
                    if hold_first_kept && held_id.is_none() {
                        held_id = id;
                        continue;
                    }
                    write_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": sample_response_json("req-1", "https://shop.test/api/items"),
                        }),
                    )
                    .await;
                }
                "crawl_request.kept_responses" => {
                    recorded.lock().push((method, params));
                    write_line(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "responses": [
                                    sample_response_json("req-1", "https://shop.test/api/a"),
                                    sample_response_json("req-2", "https://shop.test/api/b"),
                                ]
                            }
                        }),
                    )
                    .await;
                }
                _ => {}
            }
        }
    }

    async fn connect_mock(
        max_calls_in_flight: Option<u32>,
        hold_first_kept: bool,
    ) -> (
        CrawlContext<Value>,
        Arc<Mutex<Vec<(String, Value)>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let recorded: Arc<Mutex<Vec<(String, Value)>>> = Arc::default();
        let peer = tokio::spawn(run_mock_peer(
            server_end,
            max_calls_in_flight,
            hold_first_kept,
            Arc::clone(&recorded),
        ));

        let dial = OnceDial(Mutex::new(Some(client_end)));
        let hello: HelloParams = serde_json::from_value(json!({
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "product_version": "0.1.0",
            "needs": "foxhound",
        }))
        .unwrap();
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::in_memory(dial),
            &Endpoint::InMemory,
            hello,
        )
        .await
        .expect("connect over in-memory duplex");
        let run = connection.start().await.expect("start run");
        let handle_params: CrawlRequestHandleParams = serde_json::from_value(json!({
            "run_id": "run-1",
            "crawl_request": {
                "id": "cr-1",
                "url": "https://shop.test/",
                "label": "page",
                "method": "GET",
                "depth": 2,
            },
            "attempt": 1,
            "lease_epoch": 1,
            "page_id": "page-1",
            "session": {
                "id": "session-1",
                "proxy_tier": "none",
                "revalidate": false,
            },
            "tier": "discovered_api",
            "response": {
                "url": "https://shop.test/final",
                "status": 200,
                "status_text": "OK",
                "headers": { "content-type": "text/html; charset=utf-8" },
                "encoding": "UTF-8",
                "request_id": "doc-1",
                "from_service_worker": false,
                "redirect_chain": [
                    { "url": "https://shop.test/", "status": 302, "refresh": false },
                    { "url": "https://shop.test/bounce", "status": 200, "refresh": true }
                ]
            }
        }))
        .unwrap();
        let attempt = Arc::new(Attempt::new(
            connection,
            &run,
            handle_params,
            CrawlId::next(),
            Arc::from(["page".to_owned()]),
        ));
        (CrawlContext::new(attempt, Value::Null), recorded, peer)
    }

    #[tokio::test]
    async fn kept_response_encodes_timeout_variants_and_lists_kept_responses() {
        let (ctx, recorded, peer) = connect_mock(None, false).await;

        let default_resp = ctx.kept_response(glob("**/api/default")).await.unwrap();
        assert_eq!(default_resp.url(), "https://shop.test/api/items");

        let _ = ctx
            .kept_response(glob("**/api/subms"))
            .timeout(Duration::from_micros(1_500))
            .await
            .unwrap();
        let _ = ctx
            .kept_response(glob("**/api/zero"))
            .timeout(Duration::ZERO)
            .await
            .unwrap();
        let _ = ctx
            .kept_response(glob("**/api/off"))
            .no_timeout()
            .await
            .unwrap();

        let all = ctx.kept_responses(None).await.unwrap();
        assert_eq!(all.len(), 2);
        let filtered = ctx.kept_responses(Some(glob("**/api/*"))).await.unwrap();
        assert_eq!(filtered.len(), 2);

        let sent = recorded.lock().clone();
        assert_eq!(sent.len(), 6);
        assert_eq!(sent[0].0, "crawl_request.kept_response");
        assert!(sent[0].1.get("timeout").is_none(), "{}", sent[0].1);
        assert_eq!(sent[1].1["timeout"], json!(2));
        assert_eq!(sent[2].1["timeout"], json!(0));
        assert_eq!(sent[3].1["timeout"], Value::Null);
        assert_eq!(sent[4].0, "crawl_request.kept_responses");
        assert!(sent[4].1.get("url").is_none(), "{}", sent[4].1);
        assert_eq!(sent[5].0, "crawl_request.kept_responses");
        assert_eq!(
            sent[5].1["url"],
            json!({ "kind": "glob", "pattern": "**/api/*" })
        );

        drop(ctx);
        peer.abort();
        let _ = peer.await;
    }

    #[tokio::test]
    async fn kept_response_bounds_queue_wait_behind_calls_in_flight_under_timeout_wait() {
        let (ctx, _recorded, peer) = connect_mock(Some(1), true).await;

        let first = tokio::spawn({
            let wait = ctx.kept_response(glob("**/api/first")).no_timeout();
            async move { wait.await }
        });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let err = ctx
            .kept_response(glob("**/api/queued"))
            .timeout(Duration::from_millis(25))
            .await
            .expect_err("queued call must time out behind calls_in_flight");
        assert_eq!(err.code().as_str(), "deadline_exceeded", "{err}");
        let limit_key = err.limit().map(|l| l.key);
        assert_eq!(
            limit_key.as_deref(),
            Some("timeout.wait"),
            "error should name timeout.wait: {err}"
        );

        first.abort();
        drop(ctx);
        peer.abort();
        let _ = peer.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn blocking_crawl_context_exposes_kept_response_and_kept_responses() {
        let (ctx, recorded, peer) = connect_mock(None, false).await;
        let blocking_ctx = blocking::CrawlContext::new(ctx);

        let (resp_url, listed_len) = std::thread::spawn(move || {
            let r1 = blocking_ctx
                .kept_response(glob("**/api/blocking-zero"))
                .timeout(Duration::ZERO)
                .send()
                .unwrap();
            let _ = blocking_ctx
                .kept_response(glob("**/api/blocking-off"))
                .no_timeout()
                .send()
                .unwrap();
            let listed = blocking_ctx.kept_responses(Some(glob("**/api/*"))).unwrap();
            (r1.url().to_owned(), listed.len())
        })
        .join()
        .unwrap();

        assert_eq!(resp_url, "https://shop.test/api/items");
        assert_eq!(listed_len, 2);
        let sent = recorded.lock().clone();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].1["timeout"], json!(0));
        assert_eq!(sent[1].1["timeout"], Value::Null);
        assert_eq!(sent[2].0, "crawl_request.kept_responses");

        peer.abort();
        let _ = peer.await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn crawl_context_and_blocking_twin_expose_depth_tier_and_response() {
        let (ctx, _recorded, peer) = connect_mock(None, false).await;
        assert_eq!(ctx.depth(), 2);
        assert_eq!(ctx.tier().as_str(), "discovered_api");
        assert_eq!(ctx.response().url(), "https://shop.test/final");
        assert_eq!(ctx.response().status(), 200);
        assert_eq!(ctx.response().redirect_chain().len(), 2);
        assert!(ctx.response().redirect_chain()[1].refresh);

        let blocking_ctx = blocking::CrawlContext::new(ctx);
        assert_eq!(blocking_ctx.depth(), 2);
        assert_eq!(blocking_ctx.tier().as_str(), "discovered_api");
        let blocking_resp = blocking_ctx.response();
        assert_eq!(blocking_resp.url(), "https://shop.test/final");
        assert_eq!(blocking_resp.status(), 200);
        assert_eq!(blocking_resp.redirect_chain().len(), 2);
        assert!(blocking_resp.redirect_chain()[1].refresh);

        peer.abort();
        let _ = peer.await;
    }
}
