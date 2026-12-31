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
/// Covers: `story:11-1057`, `error:dataset_duplicate`, `error:dataset_key_invalid`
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
/// Covers: `error:label_unhandled`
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

fn dropped_handler_details(
    kind: &'static str,
    method: &str,
    params: &Value,
    expected_code: &str,
) -> Value {
    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
    use goodfetch_protocol::jsonrpc::{ErrorResponse, RequestId};

    let (network, mut lines, mut writer) = scripted_network();
    goodfetch_test_support::runtime().block_on(async {
        let mut hello = foxhound_hello();
        hello
            .handlers
            .insert(kind.to_owned(), ["mine".to_owned()].into());
        let open = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &network,
            &Endpoint::InMemory,
            hello,
        );
        let greet = async {
            let line = lines.next_line().await.unwrap().unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            write_result(
                &mut writer,
                &request["id"],
                &json!({
                    "protocol_version": "0.1", "product": "foxhound",
                    "product_version": "0.0.0", "engine_instance": "01J0000000000000000000000",
                }),
            )
            .await;
        };
        let (opened, ()) = tokio::join!(open, greet);
        let (connection, _) = opened.unwrap();
        crate::foxhound::register_handler_kinds(&connection);
        let mut stream = connection.named_handler_requests(kind, "mine").unwrap();
        write_json(
            &mut writer,
            &json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params }),
        )
        .await;

        let line = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            drop(stream.next().await.unwrap().unwrap());
            lines.next_line().await.unwrap().unwrap()
        })
        .await
        .expect("the SDK answers a dropped call");
        let reply: ErrorResponse = serde_json::from_str(&line).unwrap();
        drop(writer);
        drop(lines);
        connection.close().await.unwrap();
        assert_eq!(reply.id, Some(RequestId::Number(7)));
        assert_eq!(reply.error.code, -32006);
        assert_eq!(reply.error.data.code, expected_code);
        assert!(reply.error.data.retryable);
        Value::Object(reply.error.data.details)
    })
}

/// Covers: `error:fetch_backend_unavailable`
#[test]
fn a_dropped_fetch_request_names_the_backend() {
    use goodfetch_protocol::foxhound::fetch::FetchBackendUnavailableDetails;

    let details = dropped_handler_details(
        "fetch",
        "fetch.request",
        &json!({ "handler": "mine", "method": "GET", "url": "https://shop.test/" }),
        "fetch_backend_unavailable",
    );
    let details: FetchBackendUnavailableDetails = serde_json::from_value(details).unwrap();
    assert_eq!(details.backend, "mine");
}

/// Covers: `error:sink_unavailable`
#[test]
fn a_dropped_sink_call_names_the_sink() {
    use goodfetch_protocol::foxhound::sink::SinkUnavailableDetails;

    let details = dropped_handler_details(
        "sink",
        "sink.finish",
        &json!({ "handler": "mine", "run_id": "run-a", "run_epoch": 1 }),
        "sink_unavailable",
    );
    let details: SinkUnavailableDetails = serde_json::from_value(details).unwrap();
    assert_eq!(details.sink, "mine");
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

async fn run_fake_hook_session_engine(
    mut lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    mut writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    run_id: &str,
) -> Vec<(String, Value)> {
    let mut recorded = Vec::new();
    let mut hook_answered = false;
    let mut finish_id: Option<Value> = None;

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
                write_json(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": "hook-req-1",
                        "method": "crawl_hook.handle",
                        "params": {
                            "run_id": run_id,
                            "hook": "open_sibling",
                            "stage": "page_ready",
                            "crawl_request": {
                                "id": "req-hook",
                                "url": "https://shop.test/req-hook",
                                "label": "page",
                                "method": "GET",
                            },
                            "attempt": 1,
                            "lease_epoch": 3,
                            "page": {
                                "page_id": "page-req-hook",
                                "session_id": "session-hook-7",
                            },
                            "tier": "browser",
                        },
                    }),
                )
                .await;
            }
            Some("session.new_page") => {
                recorded.push(("session.new_page".to_owned(), message["params"].clone()));
                write_result(
                    &mut writer,
                    &id,
                    &json!({ "page_id": "opened-sibling", "session_id": "session-hook-7" }),
                )
                .await;
            }
            Some("page.close") => write_result(&mut writer, &id, &json!({})).await,
            Some("run.report" | "run.finish") if hook_answered => {
                write_result(&mut writer, &id, &finished_crawl_report(run_id)).await;
            }
            Some("run.report" | "run.finish") => finish_id = Some(id),
            Some("run.abort") => {
                write_result(&mut writer, &id, &finished_crawl_report(run_id)).await;
            }
            None if id == json!("hook-req-1") => {
                assert!(
                    message.get("error").is_none(),
                    "hook returned error instead of result: {message}"
                );
                hook_answered = true;
                if let Some(pending) = finish_id.take() {
                    write_result(&mut writer, &pending, &finished_crawl_report(run_id)).await;
                }
            }
            _ => {}
        }
    }
    recorded
}

/// Async page Hooks wire `HookPageRef`'s real `session_id` (never empty `""`)
/// and attempt lease onto `ctx.page().session().new_page()` (BUG-01).
#[test]
fn async_page_hook_wires_real_session_id_and_attempt_on_session_new_page() {
    use std::sync::Arc;

    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};

    use super::{HookOn, PageHookContext, Seed, StartCrawl};
    use crate::crawl_requests::CrawlRequests;

    let (network, lines, writer) = scripted_network();
    let runtime = goodfetch_test_support::runtime();
    let seen = runtime.block_on(async {
        let peer = run_fake_hook_session_engine(lines, writer, "run-async-hook");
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
                .page_ready(
                    HookOn::from(&page).named("open_sibling"),
                    |ctx: PageHookContext<Value>| async move {
                        assert_eq!(ctx.page().session().id().0, "session-hook-7");
                        let sibling = ctx.page().session().new_page().await?;
                        assert_eq!(sibling.session().id().0, "session-hook-7");
                        sibling.close().await?;
                        Ok(())
                    },
                )
                .unwrap();
            crawl
                .handle(&page, |_ctx: CrawlContext<Value>| async { Ok(()) })
                .unwrap();

            let run = StartCrawl::new(
                &connection,
                &requests,
                &crawl,
                [Seed::new("https://shop.test/req-hook", &page, Value::Null)],
            )
            .await
            .unwrap();
            let report = crawl.serve(&run).await.unwrap();
            assert_eq!(
                report.report.lifecycle,
                goodfetch_protocol::run::Lifecycle::Finished
            );
            connection.close().await.unwrap();
        };
        let (recorded, ()) = tokio::join!(peer, program);
        recorded
    });

    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "session.new_page");
    assert_eq!(seen[0].1["session_id"], json!("session-hook-7"));
    assert_eq!(seen[0].1["attempt"]["crawl_request_id"], json!("req-hook"));
    assert_eq!(seen[0].1["attempt"]["lease_epoch"], json!(3));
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

    use super::super::context::Delivered;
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
        let delivered = Delivered::new(
            connection,
            &run,
            handle_params,
            CrawlId::next(),
            Arc::from(["page".to_owned()]),
        );
        (delivered.into_json_context(), recorded, peer)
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
        let (ctx, recorded, peer) = connect_mock(Some(1), true).await;

        let first = tokio::spawn({
            let wait = ctx.kept_response(glob("**/api/first")).no_timeout();
            async move { wait.await }
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !recorded
                .lock()
                .iter()
                .any(|(method, _)| method == "crawl_request.kept_response")
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("first kept_response call reached the mock engine");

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

/// Dropping `crawl.serve(&run)` enqueues `call_cancelled { by: "program" }`
/// before `run.stop()` is called. If the engine processes that release and
/// immediately re-leases the item (`lease_epoch = 2`) before `run.stop` arrives,
/// `CrawlRun::stop()` must drain and reject the unread re-leased request
/// (strictly after `run.stop` is written) instead of hanging until
/// `timeout.close`, while keeping the stream usable for a later resume on the
/// same connection.
#[expect(
    clippy::too_many_lines,
    reason = "inline JSON-RPC mock peer reproduces drop(serve) -> re-lease -> stop -> resume end to end"
)]
#[test]
fn stop_drains_released_request_after_dropping_serve_and_allows_resume() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
    use goodfetch_protocol::run::Lifecycle;
    use tokio::sync::Notify;

    use super::{Seed, StartCrawl};
    use crate::crawl_requests::CrawlRequests;

    let (network, mut lines, mut writer) = scripted_network();
    let runtime = goodfetch_test_support::runtime();
    let released_epoch_2 = Arc::new(Notify::new());
    let released_epoch_2_peer = Arc::clone(&released_epoch_2);

    let events = runtime.block_on(async {
        let peer = async move {
            let mut events = Vec::new();
            let mut starts = 0_u32;
            let mut stop_id: Option<Value> = None;
            let mut epoch_2_cancelled = false;
            let mut resumed_handled = false;
            let mut report_id: Option<Value> = None;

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
                        starts += 1;
                        let started_as = if starts == 1 { "new" } else { "resumed" };
                        write_result(
                            &mut writer,
                            &id,
                            &json!({
                                "run_id": "run-stop-race", "lifecycle": "running", "needs": "foxhound",
                                "started_as": started_as, "seeds": [],
                            }),
                        )
                        .await;
                        if starts == 1 {
                            write_json(
                                &mut writer,
                                &crawl_handle_request("run-stop-race", "item-1", 1),
                            )
                            .await;
                        } else {
                            write_json(
                                &mut writer,
                                &crawl_handle_request("run-stop-race", "item-resumed", 3),
                            )
                            .await;
                        }
                    }
                    Some("run.stop") => {
                        events.push("run.stop".to_owned());
                        if epoch_2_cancelled {
                            let mut stopped = finished_crawl_report("run-stop-race");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &id, &stopped).await;
                        } else {
                            stop_id = Some(id);
                        }
                    }
                    Some("run.report") => {
                        if resumed_handled {
                            write_result(
                                &mut writer,
                                &id,
                                &finished_crawl_report("run-stop-race"),
                            )
                            .await;
                        } else {
                            report_id = Some(id);
                        }
                    }
                    Some("run.abort") => {
                        let mut stopped = finished_crawl_report("run-stop-race");
                        stopped["lifecycle"] = json!("stopped");
                        write_result(&mut writer, &id, &stopped).await;
                    }
                    None if id == json!("handle-item-1") => {
                        assert_eq!(message["error"]["data"]["code"], json!("call_cancelled"));
                        assert_eq!(message["error"]["data"]["by"], json!("program"));
                        events.push("cancel-epoch-1".to_owned());
                        // Simulate the engine re-leasing item-1 at lease_epoch=2 before
                        // `run.stop` is sent.
                        let mut req2 = crawl_handle_request("run-stop-race", "item-1", 2);
                        req2["id"] = json!("handle-item-1-epoch-2");
                        write_json(&mut writer, &req2).await;
                        released_epoch_2_peer.notify_one();
                    }
                    None if id == json!("handle-item-1-epoch-2") => {
                        assert_eq!(message["error"]["data"]["code"], json!("call_cancelled"));
                        assert_eq!(message["error"]["data"]["by"], json!("program"));
                        events.push("cancel-epoch-2".to_owned());
                        epoch_2_cancelled = true;
                        if let Some(pending) = stop_id.take() {
                            let mut stopped = finished_crawl_report("run-stop-race");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &pending, &stopped).await;
                        }
                    }
                    None if id == json!("handle-item-resumed") => {
                        assert!(message.get("error").is_none(), "{message}");
                        events.push("handled-resumed".to_owned());
                        resumed_handled = true;
                        if let Some(pending) = report_id.take() {
                            write_result(
                                &mut writer,
                                &pending,
                                &finished_crawl_report("run-stop-race"),
                            )
                            .await;
                        }
                    }
                    _ => {}
                }
            }
            events
        };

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
            let entered = Arc::new(Notify::new());
            let entered_h = Arc::clone(&entered);

            let mut crawl = Crawl::new();
            let page = crawl.label::<Value>("page").unwrap();
            crawl
                .handle(&page, move |_ctx: CrawlContext<Value>| {
                    let entered = Arc::clone(&entered_h);
                    async move {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                        Ok(())
                    }
                })
                .unwrap();

            let run = StartCrawl::new(
                &connection,
                &requests,
                &crawl,
                [Seed::new("https://shop.test/item-1", &page, Value::Null)],
            )
            .await
            .unwrap();

            tokio::select! {
                served = crawl.serve(&run) => panic!("serve ended unexpectedly: {served:?}"),
                () = entered.notified() => {}
            }
            // Wait deterministically until the engine has re-leased at lease_epoch=2.
            released_epoch_2.notified().await;

            let stopped = tokio::time::timeout(Duration::from_secs(2), run.stop())
                .await
                .expect("run.stop must not hang on unread re-leased request")
                .unwrap()
                .into_inner();
            assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);

            // Resume on the same connection: the stream stays open and stopping is cleared.
            let mut resumed_crawl = Crawl::new();
            let resumed_page = resumed_crawl.label::<Value>("page").unwrap();
            resumed_crawl
                .handle(&resumed_page, |_ctx: CrawlContext<Value>| async { Ok(()) })
                .unwrap();
            let resumed = StartCrawl::new(
                &connection,
                &requests,
                &resumed_crawl,
                [Seed::new("https://shop.test/item-1", &resumed_page, Value::Null)],
            )
            .await
            .unwrap();
            let finished = tokio::time::timeout(Duration::from_secs(2), resumed_crawl.serve(&resumed))
                .await
                .expect("resumed serve must receive requests")
                .unwrap();
            assert_eq!(finished.report.lifecycle, Lifecycle::Finished);
            connection.close().await.unwrap();
        };

        let (events, ()) = tokio::join!(peer, program);
        events
    });

    assert_eq!(
        events,
        vec![
            "cancel-epoch-1",
            "run.stop",
            "cancel-epoch-2",
            "handled-resumed",
        ]
    );
}

/// Stopping a Run while another Run is actively serving on the same connection
/// drains only the unserved stopping Run's requests; stopping while a Run's own
/// `serve` is active never steals its in-flight request.
#[expect(
    clippy::too_many_lines,
    reason = "inline JSON-RPC mock peer verifies concurrent unserved and active runs under run.stop"
)]
#[test]
fn stop_drains_only_unserved_stopping_run_with_concurrent_active_serves() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
    use goodfetch_protocol::run::Lifecycle;
    use tokio::sync::Notify;

    use super::{Seed, StartCrawl};
    use crate::crawl_requests::CrawlRequests;

    let (network, mut lines, mut writer) = scripted_network();
    let runtime = goodfetch_test_support::runtime();
    let release_b = Arc::new(Notify::new());
    let release_b_handler = Arc::clone(&release_b);
    let b_entered = Arc::new(Notify::new());
    let b_entered_handler = Arc::clone(&b_entered);

    let events = runtime.block_on(async {
        let peer = async move {
            let mut events = Vec::new();
            let mut start_count = 0_u32;
            let mut stop_first_id: Option<Value> = None;
            let mut stop_second_id: Option<Value> = None;
            let mut report_b_id: Option<Value> = None;
            let mut a_cancelled = false;
            let mut b_handled = false;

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
                        start_count += 1;
                        let run_id = if start_count == 1 { "run-a" } else { "run-b" };
                        write_result(
                            &mut writer,
                            &id,
                            &json!({
                                "run_id": run_id, "lifecycle": "running", "needs": "foxhound",
                                "started_as": "new", "seeds": [],
                            }),
                        )
                        .await;
                        if start_count == 2 {
                            // Emit run-a's unserved request while run-b is actively reading.
                            write_json(&mut writer, &crawl_handle_request("run-a", "a-1", 1)).await;
                            write_json(&mut writer, &crawl_handle_request("run-b", "b-1", 1)).await;
                        }
                    }
                    Some("run.stop") => {
                        let target = message["params"]["run_id"].as_str().unwrap_or("");
                        if target == "run-a" {
                            events.push("stop-a".to_owned());
                            if a_cancelled {
                                let mut stopped = finished_crawl_report("run-a");
                                stopped["lifecycle"] = json!("stopped");
                                write_result(&mut writer, &id, &stopped).await;
                            } else {
                                stop_first_id = Some(id);
                            }
                        } else {
                            events.push("stop-b".to_owned());
                            // Send a second request for run-b while run-b is actively serving AND stopping.
                            write_json(&mut writer, &crawl_handle_request("run-b", "b-2", 1)).await;
                            if b_handled {
                                let mut stopped = finished_crawl_report("run-b");
                                stopped["lifecycle"] = json!("stopped");
                                write_result(&mut writer, &id, &stopped).await;
                            } else {
                                stop_second_id = Some(id);
                            }
                        }
                    }
                    Some("run.report") => {
                        if message["params"]["run_id"] == json!("run-b") {
                            if b_handled {
                                let mut stopped = finished_crawl_report("run-b");
                                stopped["lifecycle"] = json!("stopped");
                                write_result(&mut writer, &id, &stopped).await;
                            } else {
                                report_b_id = Some(id);
                            }
                        }
                    }
                    None if id == json!("handle-a-1") => {
                        assert_eq!(message["error"]["data"]["code"], json!("call_cancelled"));
                        events.push("cancel-a-1".to_owned());
                        a_cancelled = true;
                        if let Some(pending) = stop_first_id.take() {
                            let mut stopped = finished_crawl_report("run-a");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &pending, &stopped).await;
                        }
                    }
                    None if id == json!("handle-b-1") => {
                        assert!(message.get("error").is_none(), "{message}");
                        events.push("handled-b-1".to_owned());
                    }
                    None if id == json!("handle-b-2") => {
                        assert!(message.get("error").is_none(), "{message}");
                        events.push("handled-b-2".to_owned());
                        b_handled = true;
                        let mut stopped = finished_crawl_report("run-b");
                        stopped["lifecycle"] = json!("stopped");
                        if let Some(pending) = stop_second_id.take() {
                            write_result(&mut writer, &pending, &stopped).await;
                        }
                        if let Some(pending) = report_b_id.take() {
                            write_result(&mut writer, &pending, &stopped).await;
                        }
                    }
                    _ => {}
                }
            }
            events
        };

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

            let mut crawl_a = Crawl::new();
            let page_a = crawl_a.label::<Value>("page").unwrap();
            crawl_a
                .handle(&page_a, |_ctx: CrawlContext<Value>| async { Ok(()) })
                .unwrap();

            let mut crawl_b = Crawl::new();
            let page_b = crawl_b.label::<Value>("page").unwrap();
            crawl_b
                .handle(&page_b, move |ctx: CrawlContext<Value>| {
                    let b_entered = Arc::clone(&b_entered_handler);
                    let release_b = Arc::clone(&release_b_handler);
                    async move {
                        if ctx.url().ends_with("/b-1") {
                            b_entered.notify_one();
                            release_b.notified().await;
                        }
                        Ok(())
                    }
                })
                .unwrap();

            let run_a = StartCrawl::new(
                &connection,
                &requests,
                &crawl_a,
                [Seed::new("https://shop.test/a-1", &page_a, Value::Null)],
            )
            .await
            .unwrap();
            let run_b = StartCrawl::new(
                &connection,
                &requests,
                &crawl_b,
                [Seed::new("https://shop.test/b-1", &page_b, Value::Null)],
            )
            .await
            .unwrap();

            let (served_b, ()) = tokio::join!(crawl_b.serve(&run_b), async {
                // Wait until run-b's active reader has buffered run-a's request into `kept`
                // and entered `b-1`.
                b_entered.notified().await;
                let stopped_a = tokio::time::timeout(Duration::from_secs(2), run_a.stop())
                    .await
                    .expect("unserved run-a stop must drain kept request")
                    .unwrap()
                    .into_inner();
                assert_eq!(stopped_a.report.lifecycle, Lifecycle::Stopped);

                // Now stop run-b WHILE crawl_b.serve(&run_b) is actively serving: b-1 and b-2
                // must both complete cleanly without being cancelled.
                release_b.notify_one();
                let stopped_b = tokio::time::timeout(Duration::from_secs(2), run_b.stop())
                    .await
                    .expect("active run-b stop must settle once handler finishes")
                    .unwrap()
                    .into_inner();
                assert_eq!(stopped_b.report.lifecycle, Lifecycle::Stopped);
            });
            assert_eq!(served_b.unwrap().report.lifecycle, Lifecycle::Stopped);
            connection.close().await.unwrap();
        };

        let (events, ()) = tokio::join!(peer, program);
        events
    });

    let mut stop_a_pos = None;
    let mut cancel_a_pos = None;
    for (idx, event) in events.iter().enumerate() {
        if event == "stop-a" {
            stop_a_pos = Some(idx);
        }
        if event == "cancel-a-1" {
            cancel_a_pos = Some(idx);
        }
    }
    assert!(
        stop_a_pos < cancel_a_pos && stop_a_pos.is_some(),
        "run.stop must precede cancelling run-a's buffered call: {events:?}"
    );
    assert!(events.contains(&"handled-b-1".to_owned()), "{events:?}");
    assert!(events.contains(&"handled-b-2".to_owned()), "{events:?}");
}

/// An exhausted `CrawlRun::crawl_requests()` stream kept in local scope must
/// release its `ReaderGuard` on EOF so a same-connection resume that drops
/// `serve` and calls `stop()` still drains unserved requests instead of
/// hanging behind a stale reader count.
#[expect(
    clippy::too_many_lines,
    reason = "inline JSON-RPC mock peer reproduces exhausted crawl_requests stream -> resume -> drop(serve) -> stop"
)]
#[test]
fn exhausted_crawl_requests_stream_kept_in_scope_does_not_block_resumed_stop_drain() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_collie_client::transport::Endpoint;
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
    use goodfetch_protocol::run::Lifecycle;
    use tokio::sync::Notify;

    use super::{Seed, StartCrawl};
    use crate::crawl_requests::CrawlRequests;

    let (network, mut lines, mut writer) = scripted_network();
    let runtime = goodfetch_test_support::runtime();
    let entered = Arc::new(Notify::new());
    let entered_handler = Arc::clone(&entered);

    let cancelled_after_resume = runtime.block_on(async {
        let peer = async move {
            let mut starts = 0_u32;
            let mut reports = 0_u32;
            let mut stop_id: Option<Value> = None;
            let mut epoch_2_cancelled = false;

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
                        starts += 1;
                        let started_as = if starts == 1 { "new" } else { "resumed" };
                        write_result(
                            &mut writer,
                            &id,
                            &json!({
                                "run_id": "run-eof-leak", "lifecycle": "running", "needs": "foxhound",
                                "started_as": started_as, "seeds": [],
                            }),
                        )
                        .await;
                        if starts == 2 {
                            write_json(
                                &mut writer,
                                &crawl_handle_request("run-eof-leak", "item-1", 1),
                            )
                            .await;
                        }
                    }
                    Some("run.report") => {
                        reports += 1;
                        if reports == 1 {
                            // End the first `crawl_requests()` stream cleanly at EOF.
                            let mut stopped = finished_crawl_report("run-eof-leak");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &id, &stopped).await;
                        }
                    }
                    Some("run.stop") => {
                        if starts == 1 || epoch_2_cancelled {
                            let mut stopped = finished_crawl_report("run-eof-leak");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &id, &stopped).await;
                        } else {
                            stop_id = Some(id);
                        }
                    }
                    None if id == json!("handle-item-1") => {
                        assert_eq!(message["error"]["data"]["code"], json!("call_cancelled"));
                        // Re-lease as epoch 2 after `serve` dropped.
                        write_json(
                            &mut writer,
                            &crawl_handle_request("run-eof-leak", "item-2", 2),
                        )
                        .await;
                    }
                    None if id == json!("handle-item-2") => {
                        assert_eq!(message["error"]["data"]["code"], json!("call_cancelled"));
                        epoch_2_cancelled = true;
                        if let Some(pending) = stop_id.take() {
                            let mut stopped = finished_crawl_report("run-eof-leak");
                            stopped["lifecycle"] = json!("stopped");
                            write_result(&mut writer, &pending, &stopped).await;
                        }
                    }
                    _ => {}
                }
            }
            epoch_2_cancelled
        };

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
                .handle(&page, move |_ctx: CrawlContext<Value>| {
                    let entered = Arc::clone(&entered_handler);
                    async move {
                        entered.notify_one();
                        std::future::pending::<()>().await;
                        Ok(())
                    }
                })
                .unwrap();

            let run1 = StartCrawl::new(
                &connection,
                &requests,
                &crawl,
                [Seed::new("https://shop.test/item-1", &page, Value::Null)],
            )
            .await
            .unwrap();

            // Exhaust `crawl_requests()` to EOF on stop and intentionally keep it in scope.
            let mut exhausted_stream = run1.crawl_requests();
            let first_stopped = run1.stop().await.unwrap().into_inner();
            assert_eq!(first_stopped.report.lifecycle, Lifecycle::Stopped);
            assert!(exhausted_stream.next().await.is_none());

            // Resume the same Run on the same connection, drop `serve`, then call `stop()`.
            let resumed = StartCrawl::new(
                &connection,
                &requests,
                &crawl,
                [Seed::new("https://shop.test/item-1", &page, Value::Null)],
            )
            .run_id(run1.id())
            .await
            .unwrap();
            {
                let serve = crawl.serve(&resumed);
                tokio::pin!(serve);
                tokio::select! {
                    biased;
                    () = entered.notified() => {}
                    result = &mut serve => panic!("serve should not finish before drop: {result:?}"),
                }
            }

            let stopped = tokio::time::timeout(Duration::from_secs(2), resumed.stop())
                .await
                .expect("resumed.stop() must drain unserved requests even while exhausted_stream is in scope")
                .unwrap()
                .into_inner();
            assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);

            drop(exhausted_stream);
            connection.close().await.unwrap();
        };

        let (cancelled, ()) = tokio::join!(peer, program);
        cancelled
    });

    assert!(cancelled_after_resume);
}

#[cfg(unix)]
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous Daemon export test setup and filesystem verification outside any async worker"
)]
fn export_save_as_over_daemon_streams_without_path_and_reports_post_install_eacces() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use goodfetch_collie_client::transport::{Endpoint, Network};
    use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
    use goodfetch_protocol::checkpoint::{FileWriteFailedDetails, WriteDurability, WriteSide};
    use goodfetch_protocol::connection::DaemonEndpoint;
    use goodfetch_protocol::foxhound::export::{
        Export as WireExport, ExportCompression, ExportFormat, ExportId,
    };
    use goodfetch_protocol::run::RunId;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, msg: &Value) {
        let mut bytes = serde_json::to_vec(msg).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
    }

    let folder = tempfile::tempdir().unwrap();
    let socket = folder.path().join("daemon.sock");
    let out_path = folder.path().join("nested/export.jsonl");
    let eacces_dir = folder.path().join("write-only");
    std::fs::create_dir(&eacces_dir).unwrap();
    let eacces_path = eacces_dir.join("export.jsonl");
    std::fs::write(&eacces_path, b"prior-export").unwrap();
    let test_eacces = std::fs::metadata(folder.path()).unwrap().uid() != 0;
    if test_eacces {
        std::fs::set_permissions(&eacces_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    }
    let guard = Restore(eacces_dir.clone());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (sent_params, saved_async, eacces_err) = rt.block_on(async {
        #[expect(
            clippy::disallowed_types,
            reason = "test stands in for a local Daemon on a Unix socket"
        )]
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let hello: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            send(
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": hello["id"],
                    "result": {
                        "protocol_version": "0.1",
                        "product": "foxhound",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000000000",
                    },
                }),
            )
            .await;

            let expected_calls = if test_eacces { 2 } else { 1 };
            let mut params_seen = Vec::new();
            for idx in 0..expected_calls {
                let req: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(req["method"], "export.save_as");
                params_seen.push(req["params"].clone());
                let credit: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(credit["method"], "$/credit");
                let payload = if idx == 1 {
                    "eyJpZCI6ImVhY2NlcyJ9Cg=="
                } else {
                    "eyJpZCI6MX0K"
                };
                send(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "$/chunk",
                        "params": { "id": req["id"], "offset": 0, "data": payload },
                    }),
                )
                .await;
                let _credit_after = lines.next_line().await.unwrap().unwrap();
                send(
                    &mut writer,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {
                            "size": if idx == 1 { 16 } else { 9 },
                            "sha256": "0000000000000000000000000000000000000000000000000000000000000001",
                            "written": false,
                            "run_epoch": 1,
                        },
                    }),
                )
                .await;
            }
            assert!(lines.next_line().await.unwrap().is_none());
            // On macOS/BSD, `shutdown(SHUT_WR)` after the peer already closed
            // the Unix socket returns `ENOTCONN` (`NotConnected`).
            if let Err(err) = writer.shutdown().await {
                assert_eq!(
                    err.kind(),
                    std::io::ErrorKind::NotConnected,
                    "unexpected shutdown error after peer EOF: {err}"
                );
            }
            params_seen
        };

        let client = async {
            let mut hello = foxhound_hello();
            hello.token = Some("tok".to_owned());
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &Network::Os,
                &Endpoint::Daemon(DaemonEndpoint::Unix(socket.clone())),
                hello,
            )
            .await
            .unwrap();
            let sha = "0000000000000000000000000000000000000000000000000000000000000001";
            let descriptor = WireExport {
                export_id: ExportId::of(&RunId::parse("run-daemon-1").unwrap(), 1, sha),
                format: ExportFormat::Jsonl,
                compression: ExportCompression::None,
                records: 1,
                last_number: 1,
                size: 9,
                sha256: sha.to_owned(),
                run_epoch: 1,
                personal_columns: Vec::new(),
            };
            let export = super::export::Export::new(connection.clone(), descriptor);
            let saved_async = export.save_as(&out_path).await.unwrap();

            let eacces_err = if test_eacces {
                Some(export.save_as(&eacces_path).await.unwrap_err())
            } else {
                None
            };
            connection.close().await.unwrap();
            (saved_async, eacces_err)
        };

        let (sent_params, (saved_async, eacces_err)) = tokio::join!(daemon, client);
        (sent_params, saved_async, eacces_err)
    });
    drop(guard);

    assert!(!saved_async.written);
    assert_eq!(std::fs::read(&out_path).unwrap(), b"{\"id\":1}\n");
    for params in &sent_params {
        assert!(
            params.get("path").is_none(),
            "Daemon export.save_as must not send client path: {params}"
        );
    }
    if let Some(err) = eacces_err {
        assert_eq!(err.code(), ErrorCode::FILE_WRITE_FAILED);
        assert!(!err.retryable());
        let details = err.details::<FileWriteFailedDetails>().unwrap();
        assert_eq!(
            (
                details.reason.as_str(),
                details.os_code.as_deref(),
                details.side,
                details.replaced,
                details.durability,
            ),
            (
                "permission_denied",
                Some("EACCES"),
                WriteSide::Program,
                true,
                Some(WriteDurability::Uncertain),
            )
        );
        assert!(std::error::Error::source(&err).is_some());
        assert_eq!(
            std::fs::read(&eacces_path).unwrap(),
            b"{\"id\":\"eacces\"}\n"
        );
    }
}
