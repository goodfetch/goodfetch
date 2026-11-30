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
use serde_json::Value;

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

mod kept_response_surface {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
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

    fn glob(pattern: &str) -> UrlMatcher {
        UrlMatcher::Glob {
            pattern: pattern.to_owned(),
        }
    }

    struct OnceDial(Mutex<Option<DuplexStream>>);

    impl Dial for OnceDial {
        fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
            let stream = self.0.lock().unwrap().take();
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
        let recorded_peer = Arc::clone(&recorded);
        let peer = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_end);
            let mut lines = BufReader::new(reader).lines();
            let mut held_id: Option<Value> = None;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_owned();
                let id = msg.get("id").cloned();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                if method == "hello" {
                    let mut result = json!({
                        "protocol_version": PROTOCOL_VERSION,
                        "product": "foxhound",
                        "product_version": "0.1.0",
                        "engine_instance": "test-engine",
                    });
                    if let Some(cap) = max_calls_in_flight {
                        result["max_calls_in_flight"] = json!(cap);
                    }
                    let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    let mut raw = serde_json::to_vec(&reply).unwrap();
                    raw.push(b'\n');
                    writer.write_all(&raw).await.unwrap();
                    writer.flush().await.unwrap();
                    continue;
                }
                if method == "run.start" {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "run_id": "run-1",
                            "lifecycle": "running",
                            "started_as": "new",
                            "needs": "foxhound",
                        }
                    });
                    let mut raw = serde_json::to_vec(&reply).unwrap();
                    raw.push(b'\n');
                    writer.write_all(&raw).await.unwrap();
                    writer.flush().await.unwrap();
                    continue;
                }
                if method == "$/cancel" {
                    if let Some(pending) = held_id.take() {
                        let reply = json!({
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
                        });
                        let mut raw = serde_json::to_vec(&reply).unwrap();
                        raw.push(b'\n');
                        let _ = writer.write_all(&raw).await;
                        let _ = writer.flush().await;
                    }
                    continue;
                }
                recorded_peer
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));
                if method == "crawl_request.kept_response" {
                    if hold_first_kept && held_id.is_none() {
                        held_id = id;
                        continue;
                    }
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": sample_response_json("req-1", "https://shop.test/api/items"),
                    });
                    let mut raw = serde_json::to_vec(&reply).unwrap();
                    raw.push(b'\n');
                    writer.write_all(&raw).await.unwrap();
                    writer.flush().await.unwrap();
                    continue;
                }
                if method == "crawl_request.kept_responses" {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "responses": [
                                sample_response_json("req-1", "https://shop.test/api/a"),
                                sample_response_json("req-2", "https://shop.test/api/b"),
                            ]
                        }
                    });
                    let mut raw = serde_json::to_vec(&reply).unwrap();
                    raw.push(b'\n');
                    writer.write_all(&raw).await.unwrap();
                    writer.flush().await.unwrap();
                }
            }
        });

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

        let sent = recorded.lock().unwrap().clone();
        assert_eq!(sent.len(), 6);
        // Default: `timeout` omitted on wire.
        assert_eq!(sent[0].0, "crawl_request.kept_response");
        assert!(sent[0].1.get("timeout").is_none(), "{}", sent[0].1);
        // Sub-ms rounded up via wire_millis (1500us -> 2ms).
        assert_eq!(sent[1].1["timeout"], json!(2));
        // Duration::ZERO preserved as 0 so engine refuses with setting_invalid.
        assert_eq!(sent[2].1["timeout"], json!(0));
        // no_timeout() sends explicit null.
        assert_eq!(sent[3].1["timeout"], Value::Null);
        // kept_responses(None) omits url; kept_responses(Some(..)) includes it.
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
        // Give the first call a tick to occupy the single in-flight slot.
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
        let sent = recorded.lock().unwrap().clone();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0].1["timeout"], json!(0));
        assert_eq!(sent[1].1["timeout"], Value::Null);
        assert_eq!(sent[2].0, "crawl_request.kept_responses");

        peer.abort();
        let _ = peer.await;
    }
}
