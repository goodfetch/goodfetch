//! Public `Page::formats` passage extraction, resolution, refusal, and
//! cancellation over an in-memory scripted peer (spec #4757).

use goodfetch_collie_client::transport::Endpoint;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_protocol::page::passages::{
    BudgetReport, ExtractionIdentity, MainContentSource, PASSAGE_INVALID, Passage, PassageChunk,
    PassageInvalidDetails, PassageKind, PassageRankMode, PassageRef, PassageRejectionReason,
    PassageSelection, Passages, RangeUnit, ResolvedPassage, TokenCount, TokenCountMode,
};
use goodfetch_protocol::page::{Asked, FormatsRequest, MainContent, MarkdownContent};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use crate::connection::{hello, reply, said, scripted};

fn sample_extraction() -> ExtractionIdentity {
    ExtractionIdentity {
        id: "dom_smoothie@0.15.0:main:retry:v1".to_owned(),
        extractor: "dom_smoothie".to_owned(),
        extractor_version: "0.15.0".to_owned(),
        content: MarkdownContent::Main,
        readability: "retry".to_owned(),
        rules_version: "v1".to_owned(),
        clean_up_version: None,
        main_content_source: MainContentSource::Extractor,
    }
}

fn sample_citation() -> PassageRef {
    PassageRef {
        source_sha256: "a".repeat(64),
        extraction: "dom_smoothie@0.15.0:main:retry:v1".to_owned(),
        start: 0,
        end: 17,
        unit: RangeUnit::Utf8Bytes,
        page: Some(1),
        excerpt: Some("Pricing starts at".to_owned()),
    }
}

fn run_started_reply() -> Value {
    json!({
        "run_id": "run-1",
        "started_as": "new",
        "lifecycle": "running",
        "needs": "collie",
    })
}

fn page_opened_reply() -> Value {
    json!({
        "page_id": "page-1",
        "session_id": "session-1",
    })
}

fn aborted_report_reply() -> Value {
    json!({
        "run_id": "run-1",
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
    })
}

async fn finish_peer(
    lines: &mut tokio::io::Lines<
        tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    >,
    writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let report = aborted_report_reply();
    while let Some(line) = lines.next_line().await.unwrap() {
        let msg: Value = serde_json::from_str(&line).unwrap();
        if msg.get("id").is_some() {
            writer.write_all(&reply(&line, &report)).await.unwrap();
        }
    }
    writer.shutdown().await.unwrap();
}

#[test]
fn page_formats_forwards_passages_selection_and_resolve_and_decodes_answer() {
    let (network, incoming) = scripted();
    let said = said();
    let extraction = sample_extraction();
    let citation = sample_citation();
    let selection = PassageSelection {
        query: Some("pricing".to_owned()),
        rank: Some(PassageRankMode::Keyword),
        max_tokens: Some(128),
        token_count: Some(TokenCountMode::Exact),
        numbered_links: true,
    };
    let expected_passages = Passages {
        source_sha256: citation.source_sha256.clone(),
        extraction: extraction.clone(),
        passages: vec![Passage {
            citation: citation.clone(),
            kind: PassageKind::Paragraph,
            heading_path: vec!["Pricing".to_owned()],
            page: Some(1),
            excerpt: "Pricing starts at".to_owned(),
            score: Some(10_000),
        }],
        unavailable_ranges: Vec::new(),
        chunks: vec![PassageChunk {
            text: "# Pricing\n\nPricing starts at".to_owned(),
            citations: vec![citation.clone()],
            token_count: TokenCount {
                tokens: 6,
                mode: TokenCountMode::Exact,
                counter: "o200k_base".to_owned(),
            },
        }],
        budget: Some(BudgetReport {
            max_tokens: 128,
            used: TokenCount {
                tokens: 6,
                mode: TokenCountMode::Exact,
                counter: "o200k_base".to_owned(),
            },
            truncated: false,
            omitted_passages: 0,
            oversized_units: Vec::new(),
        }),
    };
    let expected_resolved = ResolvedPassage {
        source_sha256: citation.source_sha256.clone(),
        extraction,
        heading_path: vec!["Pricing".to_owned()],
        page: Some(1),
        unit: RangeUnit::Utf8Bytes,
        start: 0,
        end: 17,
        excerpt: "Pricing starts at".to_owned(),
    };

    let expected_citation_json = serde_json::to_value(&citation).unwrap();
    let expected_selection_json = serde_json::to_value(&selection).unwrap();
    let wire_result = json!({
        "url": "https://example.test/docs",
        "base_url": "https://example.test/docs",
        "main_content": "found",
        "passages": expected_passages,
        "resolved": expected_resolved,
    });

    let runtime = goodfetch_test_support::runtime();
    let answer = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&greeting, &said)).await.unwrap();

            let start = lines.next_line().await.unwrap().unwrap();
            let start_req: Value = serde_json::from_str(&start).unwrap();
            assert_eq!(start_req["method"], "run.start");
            writer
                .write_all(&reply(&start, &run_started_reply()))
                .await
                .unwrap();

            let new_page = lines.next_line().await.unwrap().unwrap();
            let new_page_req: Value = serde_json::from_str(&new_page).unwrap();
            assert_eq!(new_page_req["method"], "run.new_page");
            writer
                .write_all(&reply(&new_page, &page_opened_reply()))
                .await
                .unwrap();

            let formats_line = lines.next_line().await.unwrap().unwrap();
            let formats_req: Value = serde_json::from_str(&formats_line).unwrap();
            assert_eq!(formats_req["method"], "page.formats");
            assert_eq!(formats_req["params"]["page_id"], "page-1");
            assert_eq!(
                formats_req["params"]["formats"],
                json!({ "passages": true })
            );
            assert_eq!(formats_req["params"]["resolve"], expected_citation_json);
            assert_eq!(formats_req["params"]["selection"], expected_selection_json);
            writer
                .write_all(&reply(&formats_line, &wire_result))
                .await
                .unwrap();

            finish_peer(&mut lines, &mut writer).await;
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let answer = page
                .formats(FormatsRequest {
                    passages: Some(Asked),
                    ..FormatsRequest::default()
                })
                .resolve(citation.clone())
                .selection(selection.clone())
                .await
                .unwrap();
            connection.close().await.unwrap();
            answer
        };

        let (answer, ()) = tokio::join!(client, peer);
        answer
    });

    assert_eq!(answer.url, "https://example.test/docs");
    assert_eq!(answer.base_url, "https://example.test/docs");
    assert_eq!(answer.main_content, Some(MainContent::Found));
    assert_eq!(answer.passages.as_ref(), Some(&expected_passages));
    assert_eq!(answer.resolved.as_ref(), Some(&expected_resolved));
}

#[test]
fn page_formats_maps_passage_invalid_error_with_typed_details() {
    let (network, incoming) = scripted();
    let said = said();
    let citation = sample_citation();

    let runtime = goodfetch_test_support::runtime();
    let error = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&greeting, &said)).await.unwrap();

            let start = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&start, &run_started_reply()))
                .await
                .unwrap();

            let new_page = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&new_page, &page_opened_reply()))
                .await
                .unwrap();

            let formats_line = lines.next_line().await.unwrap().unwrap();
            let formats_req: Value = serde_json::from_str(&formats_line).unwrap();
            assert_eq!(formats_req["method"], "page.formats");
            let mut err_wire = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": formats_req["id"],
                "error": {
                    "code": PASSAGE_INVALID.group.json_rpc_class(),
                    "message": "passage citation could not be resolved",
                    "data": {
                        "code": PASSAGE_INVALID.name,
                        "retryable": PASSAGE_INVALID.retryable,
                        "reason": "source_changed",
                        "message": "observed document SHA-256 differs from citation",
                    },
                },
            }))
            .unwrap();
            err_wire.push(b'\n');
            writer.write_all(&err_wire).await.unwrap();

            finish_peer(&mut lines, &mut writer).await;
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let err = page
                .formats(FormatsRequest::default())
                .resolve(citation.clone())
                .await
                .unwrap_err();
            connection.close().await.unwrap();
            err
        };

        let (error, ()) = tokio::join!(client, peer);
        error
    });

    assert_eq!(error.code(), ErrorCode::PASSAGE_INVALID);
    assert!(!error.retryable());
    let details: PassageInvalidDetails = error.details().unwrap();
    assert_eq!(details.reason, PassageRejectionReason::SourceChanged);
    assert_eq!(
        details.message,
        "observed document SHA-256 differs from citation"
    );
}

#[test]
fn dropping_in_flight_page_formats_sends_cancel_notification() {
    let (network, incoming) = scripted();
    let said = said();
    let (received_tx, received_rx) = oneshot::channel::<()>();

    let runtime = goodfetch_test_support::runtime();
    let (formats_id, cancel_msg) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = incoming.accept().await;
            let greeting = lines.next_line().await.unwrap().unwrap();
            writer.write_all(&reply(&greeting, &said)).await.unwrap();

            let start = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&start, &run_started_reply()))
                .await
                .unwrap();

            let new_page = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&reply(&new_page, &page_opened_reply()))
                .await
                .unwrap();

            let formats_line = lines.next_line().await.unwrap().unwrap();
            let formats_req: Value = serde_json::from_str(&formats_line).unwrap();
            assert_eq!(formats_req["method"], "page.formats");
            let formats_id = formats_req["id"].clone();
            let _ = received_tx.send(());

            let cancel_line = lines
                .next_line()
                .await
                .unwrap()
                .expect("expected $/cancel notification");
            let cancel_msg: Value = serde_json::from_str(&cancel_line).unwrap();

            finish_peer(&mut lines, &mut writer).await;
            (formats_id, cancel_msg)
        };

        let client = async {
            let (connection, _) = ClientConnection::open(
                ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                &network,
                &Endpoint::InMemory,
                hello(),
            )
            .await
            .unwrap();
            let run = connection.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            tokio::select! {
                res = page.formats(FormatsRequest {
                    passages: Some(Asked),
                    ..FormatsRequest::default()
                }) => panic!("peer holds page.formats open until cancel: {res:?}"),
                _ = received_rx => {}
            }
            connection.close().await.unwrap();
        };

        let ((), result) = tokio::join!(client, peer);
        result
    });

    assert_eq!(cancel_msg["method"], "$/cancel");
    assert_eq!(cancel_msg["params"]["id"], formats_id);
}
