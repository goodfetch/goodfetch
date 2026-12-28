//! Public `Page::formats` (`tables.expand_grid`), `Page::locate_text`, and
//! `Page::suggest_related` async + blocking builders, typed error details
//! (`SnapshotStaleDetails`, `TextPatternInvalidDetails`,
//! `SuggestionExampleInvalidDetails`), and `$/cancel` cancellation over an
//! in-memory scripted peer (Spec #4756: #4861, #4862, #4863).

use std::num::NonZeroUsize;

use goodfetch_collie_client::blocking;
use goodfetch_collie_client::transport::Endpoint;
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_protocol::page::selectors::{
    AmbiguityReason, ExampleLocator, ExampleTarget, LocateTextLimits, LocateTextResult,
    MatchSelector, RelatedNode, RelatedSuggestion, SNAPSHOT_STALE, SUGGESTION_EXAMPLE_INVALID,
    SearchTruncation, SnapshotStaleDetails, SuggestRelatedLimits, SuggestRelatedResult,
    SuggestionAmbiguity, SuggestionExampleInvalidDetails, SuggestionExampleInvalidReason,
    TEXT_PATTERN_INVALID, TextLocationMatch, TextPatternInvalidDetails, TextQuery,
    UniqueSelectorFailureReason,
};
use goodfetch_protocol::page::tables::{
    GridOverflowPolicy, GridPosition, TableAnomaly, TableCellKind, TableCellScope,
    TableGridOutcome, TableGridRefusal, TableGridSlot, TableHeaderRef, TableSection,
    TableSectionKind, TableSourceCell, TablesFormat, TablesOptions,
};
use goodfetch_protocol::page::{FormatsRequest, Table};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;
use tokio_util::task::TaskTracker;

use crate::connection::{hello, reply, said, scripted};

fn run_started_reply() -> Value {
    json!({
        "run_id": "run-4756",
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
        "run_id": "run-4756",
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

async fn accept_to_page(
    incoming: crate::connection::Incoming,
    said: &Value,
) -> (
    tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    tokio::io::WriteHalf<tokio::io::DuplexStream>,
) {
    let (mut lines, mut writer) = incoming.accept().await;
    let greeting = lines.next_line().await.unwrap().unwrap();
    writer.write_all(&reply(&greeting, said)).await.unwrap();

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

    (lines, writer)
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

fn sample_expanded_table() -> Table {
    Table {
        caption: Some("European Prices".to_owned()),
        header_rows: vec![vec!["Country".to_owned(), "Price".to_owned()]],
        body_rows: vec![vec!["France".to_owned(), "100 EUR".to_owned()]],
        table_index: Some(0),
        parent_table_index: None,
        grid: Some(TableGridOutcome::Expanded {
            grid: goodfetch_protocol::page::tables::TableGrid {
                row_count: 2,
                col_count: 2,
                sections: vec![
                    TableSection {
                        kind: TableSectionKind::Head,
                        start_row: 0,
                        row_count: 1,
                    },
                    TableSection {
                        kind: TableSectionKind::Body,
                        start_row: 1,
                        row_count: 1,
                    },
                ],
                cells: vec![
                    TableSourceCell {
                        id: 0,
                        section: TableSectionKind::Head,
                        section_row_index: 0,
                        source_row_index: 0,
                        source_cell_index: 0,
                        kind: TableCellKind::Header,
                        text: "Country".to_owned(),
                        colspan: 1,
                        rowspan: 1,
                        scope: Some(TableCellScope::Col),
                        html_id: None,
                        headers_attr: Vec::new(),
                        origin: Some(GridPosition { row: 0, col: 0 }),
                        nested_table_indices: Vec::new(),
                    },
                    TableSourceCell {
                        id: 1,
                        section: TableSectionKind::Head,
                        section_row_index: 0,
                        source_row_index: 0,
                        source_cell_index: 1,
                        kind: TableCellKind::Header,
                        text: "Price".to_owned(),
                        colspan: 1,
                        rowspan: 1,
                        scope: Some(TableCellScope::Col),
                        html_id: None,
                        headers_attr: Vec::new(),
                        origin: Some(GridPosition { row: 0, col: 1 }),
                        nested_table_indices: Vec::new(),
                    },
                    TableSourceCell {
                        id: 2,
                        section: TableSectionKind::Body,
                        section_row_index: 0,
                        source_row_index: 1,
                        source_cell_index: 0,
                        kind: TableCellKind::Header,
                        text: "France".to_owned(),
                        colspan: 1,
                        rowspan: 1,
                        scope: Some(TableCellScope::Row),
                        html_id: None,
                        headers_attr: Vec::new(),
                        origin: Some(GridPosition { row: 1, col: 0 }),
                        nested_table_indices: Vec::new(),
                    },
                    TableSourceCell {
                        id: 3,
                        section: TableSectionKind::Body,
                        section_row_index: 0,
                        source_row_index: 1,
                        source_cell_index: 1,
                        kind: TableCellKind::Data,
                        text: "100 EUR".to_owned(),
                        colspan: 1,
                        rowspan: 1,
                        scope: None,
                        html_id: None,
                        headers_attr: Vec::new(),
                        origin: Some(GridPosition { row: 1, col: 1 }),
                        nested_table_indices: Vec::new(),
                    },
                ],
                rows: vec![
                    vec![
                        TableGridSlot::Occupied {
                            cell_id: 0,
                            is_origin: true,
                            row_offset: 0,
                            col_offset: 0,
                            overlapping_cells: Vec::new(),
                            headers: Vec::new(),
                            column_headers: Vec::new(),
                            row_headers: Vec::new(),
                            explicit_headers: Vec::new(),
                        },
                        TableGridSlot::Occupied {
                            cell_id: 1,
                            is_origin: true,
                            row_offset: 0,
                            col_offset: 0,
                            overlapping_cells: Vec::new(),
                            headers: Vec::new(),
                            column_headers: Vec::new(),
                            row_headers: Vec::new(),
                            explicit_headers: Vec::new(),
                        },
                    ],
                    vec![
                        TableGridSlot::Occupied {
                            cell_id: 2,
                            is_origin: true,
                            row_offset: 0,
                            col_offset: 0,
                            overlapping_cells: Vec::new(),
                            headers: vec![TableHeaderRef {
                                cell_id: 0,
                                text: "Country".to_owned(),
                            }],
                            column_headers: vec![TableHeaderRef {
                                cell_id: 0,
                                text: "Country".to_owned(),
                            }],
                            row_headers: Vec::new(),
                            explicit_headers: Vec::new(),
                        },
                        TableGridSlot::Occupied {
                            cell_id: 3,
                            is_origin: true,
                            row_offset: 0,
                            col_offset: 0,
                            overlapping_cells: Vec::new(),
                            headers: vec![
                                TableHeaderRef {
                                    cell_id: 1,
                                    text: "Price".to_owned(),
                                },
                                TableHeaderRef {
                                    cell_id: 2,
                                    text: "France".to_owned(),
                                },
                            ],
                            column_headers: vec![TableHeaderRef {
                                cell_id: 1,
                                text: "Price".to_owned(),
                            }],
                            row_headers: vec![TableHeaderRef {
                                cell_id: 2,
                                text: "France".to_owned(),
                            }],
                            explicit_headers: Vec::new(),
                        },
                    ],
                ],
                anomalies: vec![TableAnomaly::Hole { row: 1, col: 2 }],
                truncated: None,
            },
        }),
    }
}

fn sample_refused_table() -> Table {
    Table {
        caption: Some("Huge Grid".to_owned()),
        header_rows: Vec::new(),
        body_rows: Vec::new(),
        table_index: Some(1),
        parent_table_index: None,
        grid: Some(TableGridOutcome::Refused {
            refusal: TableGridRefusal::ExcessiveArea {
                required_rows: 1000,
                required_cols: 50,
                required_area: Some(50_000),
                max_rows: 500,
                max_cols: 64,
                max_area: 1024,
            },
        }),
    }
}

fn sample_locate_result() -> LocateTextResult {
    LocateTextResult {
        revision: "rev-1".to_owned(),
        matches: vec![
            TextLocationMatch {
                element_index: 7,
                tag: "span".to_owned(),
                text: "$19.99".to_owned(),
                matched_text: "$19.99".to_owned(),
                selector: MatchSelector::Unique {
                    selector: "#catalog > article:nth-of-type(1) > span.price".to_owned(),
                },
            },
            TextLocationMatch {
                element_index: 12,
                tag: "span".to_owned(),
                text: "$29.50".to_owned(),
                matched_text: "$29.50".to_owned(),
                selector: MatchSelector::NotUnique {
                    reason: UniqueSelectorFailureReason::AmbiguousWithinBounds,
                    smallest_match_count: Some(2),
                    candidates_tried: 4,
                },
            },
        ],
        nodes_visited: 42,
        truncation: Some(SearchTruncation::MaxMatches { limit: 2 }),
        limits: LocateTextLimits {
            max_nodes_visited: 20_000,
            max_depth: 64,
            max_matches: 2,
            max_node_text_bytes: 16_384,
            max_selector_depth: 8,
            max_selector_candidates: 32,
            allow_positional_selectors: false,
        },
    }
}

fn sample_suggest_result() -> SuggestRelatedResult {
    SuggestRelatedResult {
        revision: "rev-1".to_owned(),
        example: RelatedNode {
            element_index: 7,
            tag: "span".to_owned(),
            text: "$19.99".to_owned(),
            is_example: true,
        },
        suggestions: vec![RelatedSuggestion {
            selector: "#catalog > article.card > span.price".to_owned(),
            total_matched: 3,
            members: vec![
                RelatedNode {
                    element_index: 7,
                    tag: "span".to_owned(),
                    text: "$19.99".to_owned(),
                    is_example: true,
                },
                RelatedNode {
                    element_index: 11,
                    tag: "span".to_owned(),
                    text: "$29.50".to_owned(),
                    is_example: false,
                },
            ],
            members_truncated: true,
            heterogeneous_parents: false,
            container_signatures: vec!["article.card".to_owned()],
        }],
        ambiguity: SuggestionAmbiguity {
            is_ambiguous: true,
            distinct_group_count: 2,
            reasons: vec![AmbiguityReason::MultipleCandidateGroups {
                distinct_group_count: 2,
            }],
        },
        candidates_evaluated: 9,
        omitted_unreproducible: 1,
        truncation: None,
        limits: SuggestRelatedLimits {
            max_nodes_visited: 20_000,
            max_suggestions: 3,
            max_members_per_suggestion: 2,
            max_candidates_evaluated: 64,
            max_ancestor_depth: 8,
            max_node_text_bytes: 16_384,
            include_singleton: false,
        },
    }
}

/// Async `Page::formats` (`tables.expand_grid`), `Page::locate_text`, and
/// `Page::suggest_related` builders frame every optional bound on the wire and
/// decode expanded/refused table grids and verified selector reports (#4861–#4863).
#[test]
fn async_builders_frame_table_grid_locate_text_and_suggest_related_and_decode_answers() {
    let (network, incoming) = scripted();
    let said = said();
    let expected_tables = vec![sample_expanded_table(), sample_refused_table()];
    let expected_locate = sample_locate_result();
    let expected_suggest = sample_suggest_result();

    let formats_wire = json!({
        "url": "https://example.test/catalog",
        "base_url": "https://example.test/catalog",
        "tables": expected_tables,
    });
    let locate_wire = serde_json::to_value(&expected_locate).unwrap();
    let suggest_wire = serde_json::to_value(&expected_suggest).unwrap();

    let runtime = goodfetch_test_support::runtime();
    let (formats_ans, locate_ans, suggest_ans) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = accept_to_page(incoming, &said).await;

            // 1. page.formats with tables.expand_grid options
            let formats_line = lines.next_line().await.unwrap().unwrap();
            let formats_req: Value = serde_json::from_str(&formats_line).unwrap();
            assert_eq!(formats_req["method"], "page.formats");
            assert_eq!(
                formats_req["params"],
                json!({
                    "page_id": "page-1",
                    "formats": {
                        "tables": {
                            "expand_grid": true,
                            "max_rows": 64,
                            "max_cols": 16,
                            "max_area": 1024,
                            "max_header_refs": 256,
                            "max_overlaps": 32,
                            "overflow_policy": "truncate",
                        }
                    }
                })
            );
            writer
                .write_all(&reply(&formats_line, &formats_wire))
                .await
                .unwrap();

            // 2. page.locate_text with regex + scope + bounds
            let locate_line = lines.next_line().await.unwrap().unwrap();
            let locate_req: Value = serde_json::from_str(&locate_line).unwrap();
            assert_eq!(locate_req["method"], "page.locate_text");
            assert_eq!(
                locate_req["params"],
                json!({
                    "page_id": "page-1",
                    "query": { "kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}" },
                    "scope": "#catalog",
                    "expected_revision": "rev-1",
                    "max_matches": 2,
                    "allow_positional_selectors": false,
                })
            );
            writer
                .write_all(&reply(&locate_line, &locate_wire))
                .await
                .unwrap();

            // 3. page.suggest_related with pinned selector + subtree_scope + bounds
            let suggest_line = lines.next_line().await.unwrap().unwrap();
            let suggest_req: Value = serde_json::from_str(&suggest_line).unwrap();
            assert_eq!(suggest_req["method"], "page.suggest_related");
            assert_eq!(
                suggest_req["params"],
                json!({
                    "page_id": "page-1",
                    "example": {
                        "revision": "rev-1",
                        "locator": {
                            "kind": "selector",
                            "selector": "#catalog > article:nth-of-type(1) > span.price",
                        }
                    },
                    "subtree_scope": "#catalog",
                    "max_suggestions": 3,
                    "max_members_per_suggestion": 2,
                    "include_singleton": false,
                })
            );
            writer
                .write_all(&reply(&suggest_line, &suggest_wire))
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

            let formats_ans = page
                .formats(FormatsRequest {
                    tables: Some(TablesFormat::Options(TablesOptions {
                        expand_grid: true,
                        max_rows: Some(64),
                        max_cols: Some(16),
                        max_area: Some(1024),
                        max_header_refs: Some(256),
                        max_overlaps: Some(32),
                        overflow_policy: Some(GridOverflowPolicy::Truncate),
                    })),
                    ..FormatsRequest::default()
                })
                .await
                .unwrap();

            let locate_ans = page
                .locate_text(TextQuery::Regex {
                    pattern: r"\$[0-9]+\.[0-9]{2}".to_owned(),
                })
                .scope("#catalog")
                .expected_revision("rev-1")
                .max_matches(2)
                .allow_positional_selectors(false)
                .await
                .unwrap();

            let suggest_ans = page
                .suggest_related(ExampleTarget {
                    revision: "rev-1".to_owned(),
                    locator: ExampleLocator::Selector {
                        selector: "#catalog > article:nth-of-type(1) > span.price".to_owned(),
                    },
                })
                .subtree_scope("#catalog")
                .max_suggestions(3)
                .max_members_per_suggestion(2)
                .include_singleton(false)
                .await
                .unwrap();

            connection.close().await.unwrap();
            (formats_ans, locate_ans, suggest_ans)
        };

        let (answers, ()) = tokio::join!(client, peer);
        answers
    });

    assert_eq!(formats_ans.tables.as_ref(), Some(&expected_tables));
    assert_eq!(*locate_ans, expected_locate);
    assert_eq!(*suggest_ans, expected_suggest);
}

/// Blocking `blocking::Page` builders (`formats`, `locate_text`,
/// `suggest_related`, exercising `blocking::Query::edit`) frame every optional
/// setter on the wire and return the decoded results.
#[test]
fn blocking_builders_frame_and_decode_table_grid_locate_text_and_suggest_related() {
    let (network, incoming) = scripted();
    let said = said();
    let expected_tables = vec![sample_expanded_table()];
    let expected_locate = sample_locate_result();
    let expected_suggest = sample_suggest_result();

    let formats_wire = json!({
        "url": "https://example.test/catalog",
        "base_url": "https://example.test/catalog",
        "tables": expected_tables,
    });
    let locate_wire = serde_json::to_value(&expected_locate).unwrap();
    let suggest_wire = serde_json::to_value(&expected_suggest).unwrap();

    let one = NonZeroUsize::MIN;
    let peer_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let tasks = TaskTracker::new();
    let peer_task = tasks.spawn_on(
        async move {
            let (mut lines, mut writer) = accept_to_page(incoming, &said).await;

            let formats_line = lines.next_line().await.unwrap().unwrap();
            let formats_req: Value = serde_json::from_str(&formats_line).unwrap();
            assert_eq!(formats_req["method"], "page.formats");
            assert_eq!(
                formats_req["params"]["formats"]["tables"]["expand_grid"],
                true
            );
            writer
                .write_all(&reply(&formats_line, &formats_wire))
                .await
                .unwrap();

            let locate_line = lines.next_line().await.unwrap().unwrap();
            let locate_req: Value = serde_json::from_str(&locate_line).unwrap();
            assert_eq!(locate_req["method"], "page.locate_text");
            assert_eq!(locate_req["params"]["scope"], "#catalog");
            assert_eq!(locate_req["params"]["max_matches"], 2);
            writer
                .write_all(&reply(&locate_line, &locate_wire))
                .await
                .unwrap();

            let suggest_line = lines.next_line().await.unwrap().unwrap();
            let suggest_req: Value = serde_json::from_str(&suggest_line).unwrap();
            assert_eq!(suggest_req["method"], "page.suggest_related");
            assert_eq!(suggest_req["params"]["subtree_scope"], "#catalog");
            assert_eq!(suggest_req["params"]["max_suggestions"], 3);
            writer
                .write_all(&reply(&suggest_line, &suggest_wire))
                .await
                .unwrap();

            finish_peer(&mut lines, &mut writer).await;
        },
        peer_rt.handle(),
    );
    tasks.close();

    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (opened, _) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &network,
            &Endpoint::InMemory,
            hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);
    let run = connection.start().send().unwrap();
    let page = run.new_page().send().unwrap();

    let formats_ans = page
        .formats(FormatsRequest {
            tables: Some(TablesFormat::Options(TablesOptions {
                expand_grid: true,
                ..TablesOptions::default()
            })),
            ..FormatsRequest::default()
        })
        .send()
        .unwrap();
    let locate_ans = page
        .locate_text(TextQuery::Literal {
            needle: "$19.99".to_owned(),
            case_sensitive: true,
        })
        .scope("#catalog")
        .max_matches(2)
        .send()
        .unwrap();
    let suggest_ans = page
        .suggest_related(ExampleTarget {
            revision: "rev-1".to_owned(),
            locator: ExampleLocator::Element { element_index: 7 },
        })
        .subtree_scope("#catalog")
        .max_suggestions(3)
        .send()
        .unwrap();

    connection.close().unwrap();
    peer_rt.block_on(peer_task).unwrap();
    peer_rt.block_on(tasks.wait());

    assert_eq!(formats_ans.tables.as_ref(), Some(&expected_tables));
    assert_eq!(*locate_ans, expected_locate);
    assert_eq!(*suggest_ans, expected_suggest);
}

/// Typed `SnapshotStaleDetails`, `TextPatternInvalidDetails`, and
/// `SuggestionExampleInvalidDetails` decode via `Error::details::<D>()` even
/// when the engine populates common error fields (`operation`) alongside them.
#[test]
fn selector_errors_map_to_typed_details_with_engine_common_fields() {
    let (network, incoming) = scripted();
    let said = said();

    let runtime = goodfetch_test_support::runtime();
    let (stale_err, pattern_err, example_err) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = accept_to_page(incoming, &said).await;

            // 1. snapshot_stale
            let req1_line = lines.next_line().await.unwrap().unwrap();
            let req1: Value = serde_json::from_str(&req1_line).unwrap();
            assert_eq!(req1["method"], "page.locate_text");
            let mut err1 = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req1["id"],
                "error": {
                    "code": SNAPSHOT_STALE.group.json_rpc_class(),
                    "message": "page.locate_text: snapshot revision changed",
                    "data": {
                        "code": SNAPSHOT_STALE.name,
                        "retryable": SNAPSHOT_STALE.retryable,
                        "operation": "page.locate_text",
                        "expected": "rev-old",
                        "actual": "rev-new",
                        "fix": "Re-run page.locate_text to obtain the current revision.",
                    },
                },
            }))
            .unwrap();
            err1.push(b'\n');
            writer.write_all(&err1).await.unwrap();

            // 2. text_pattern_invalid
            let req2_line = lines.next_line().await.unwrap().unwrap();
            let req2: Value = serde_json::from_str(&req2_line).unwrap();
            assert_eq!(req2["method"], "page.locate_text");
            let mut err2 = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req2["id"],
                "error": {
                    "code": TEXT_PATTERN_INVALID.group.json_rpc_class(),
                    "message": "page.locate_text: invalid regular expression",
                    "data": {
                        "code": TEXT_PATTERN_INVALID.name,
                        "retryable": TEXT_PATTERN_INVALID.retryable,
                        "operation": "page.locate_text",
                        "pattern": "[unterminated",
                        "reason": "unclosed character class",
                        "fix": "Supply a valid Rust regex pattern.",
                    },
                },
            }))
            .unwrap();
            err2.push(b'\n');
            writer.write_all(&err2).await.unwrap();

            // 3. suggestion_example_invalid
            let req3_line = lines.next_line().await.unwrap().unwrap();
            let req3: Value = serde_json::from_str(&req3_line).unwrap();
            assert_eq!(req3["method"], "page.suggest_related");
            let mut err3 = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req3["id"],
                "error": {
                    "code": SUGGESTION_EXAMPLE_INVALID.group.json_rpc_class(),
                    "message": "page.suggest_related: example selector matched 4 elements",
                    "data": {
                        "code": SUGGESTION_EXAMPLE_INVALID.name,
                        "retryable": SUGGESTION_EXAMPLE_INVALID.retryable,
                        "operation": "page.suggest_related",
                        "reason": "ambiguous_example",
                        "selector": "span.price",
                        "scope": "#catalog",
                        "match_count": 4,
                        "fix": "Pin a unique example selector or element_index from page.locate_text.",
                    },
                },
            }))
            .unwrap();
            err3.push(b'\n');
            writer.write_all(&err3).await.unwrap();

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

            let stale_err = page
                .locate_text(TextQuery::Literal {
                    needle: "Alpha".to_owned(),
                    case_sensitive: false,
                })
                .expected_revision("rev-old")
                .await
                .unwrap_err();

            let pattern_err = page
                .locate_text(TextQuery::Regex {
                    pattern: "[unterminated".to_owned(),
                })
                .await
                .unwrap_err();

            let example_err = page
                .suggest_related(ExampleTarget {
                    revision: "rev-new".to_owned(),
                    locator: ExampleLocator::Selector {
                        selector: "span.price".to_owned(),
                    },
                })
                .subtree_scope("#catalog")
                .await
                .unwrap_err();

            connection.close().await.unwrap();
            (stale_err, pattern_err, example_err)
        };

        let (errors, ()) = tokio::join!(client, peer);
        errors
    });

    assert_eq!(stale_err.code(), ErrorCode::SNAPSHOT_STALE);
    assert!(stale_err.retryable());
    let stale_details: SnapshotStaleDetails = stale_err.details().expect("SnapshotStaleDetails");
    assert_eq!(stale_details.expected, "rev-old");
    assert_eq!(stale_details.actual, "rev-new");
    assert_eq!(
        stale_err.fix(),
        Some("Re-run page.locate_text to obtain the current revision.")
    );

    assert_eq!(pattern_err.code(), ErrorCode::TEXT_PATTERN_INVALID);
    assert!(!pattern_err.retryable());
    let pattern_details: TextPatternInvalidDetails =
        pattern_err.details().expect("TextPatternInvalidDetails");
    assert_eq!(pattern_details.pattern, "[unterminated");
    assert_eq!(pattern_details.reason, "unclosed character class");

    assert_eq!(example_err.code(), ErrorCode::SUGGESTION_EXAMPLE_INVALID);
    assert!(!example_err.retryable());
    let example_details: SuggestionExampleInvalidDetails = example_err
        .details()
        .expect("SuggestionExampleInvalidDetails");
    assert_eq!(
        example_details.reason,
        SuggestionExampleInvalidReason::AmbiguousExample
    );
    assert_eq!(example_details.selector.as_deref(), Some("span.price"));
    assert_eq!(example_details.scope.as_deref(), Some("#catalog"));
    assert_eq!(example_details.match_count, Some(4));
}

/// Dropping in-flight `page.locate_text` and `page.suggest_related` queries
/// emits `$/cancel` naming each cancelled request ID.
#[test]
fn dropping_in_flight_locate_text_and_suggest_related_sends_cancel_notification() {
    let (network, incoming) = scripted();
    let said = said();
    let (locate_seen_tx, locate_seen_rx) = oneshot::channel::<()>();
    let (suggest_seen_tx, suggest_seen_rx) = oneshot::channel::<()>();

    let runtime = goodfetch_test_support::runtime();
    let (locate_id, locate_cancel, suggest_id, suggest_cancel) = runtime.block_on(async {
        let peer = async {
            let (mut lines, mut writer) = accept_to_page(incoming, &said).await;

            // 1. Hold page.locate_text open until cancelled
            let locate_line = lines.next_line().await.unwrap().unwrap();
            let locate_req: Value = serde_json::from_str(&locate_line).unwrap();
            assert_eq!(locate_req["method"], "page.locate_text");
            let locate_id = locate_req["id"].clone();
            let _ = locate_seen_tx.send(());

            let locate_cancel_line = lines
                .next_line()
                .await
                .unwrap()
                .expect("expected $/cancel for page.locate_text");
            let locate_cancel: Value = serde_json::from_str(&locate_cancel_line).unwrap();

            // 2. Hold page.suggest_related open until cancelled
            let suggest_line = lines.next_line().await.unwrap().unwrap();
            let suggest_req: Value = serde_json::from_str(&suggest_line).unwrap();
            assert_eq!(suggest_req["method"], "page.suggest_related");
            let suggest_id = suggest_req["id"].clone();
            let _ = suggest_seen_tx.send(());

            let suggest_cancel_line = lines
                .next_line()
                .await
                .unwrap()
                .expect("expected $/cancel for page.suggest_related");
            let suggest_cancel: Value = serde_json::from_str(&suggest_cancel_line).unwrap();

            finish_peer(&mut lines, &mut writer).await;
            (locate_id, locate_cancel, suggest_id, suggest_cancel)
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
                res = page.locate_text(TextQuery::Literal {
                    needle: "Alpha".to_owned(),
                    case_sensitive: false,
                }) => panic!("peer holds page.locate_text open until cancel: {res:?}"),
                _ = locate_seen_rx => {}
            }

            tokio::select! {
                res = page.suggest_related(ExampleTarget {
                    revision: "rev-1".to_owned(),
                    locator: ExampleLocator::Element { element_index: 7 },
                }) => panic!("peer holds page.suggest_related open until cancel: {res:?}"),
                _ = suggest_seen_rx => {}
            }

            connection.close().await.unwrap();
        };

        let ((), result) = tokio::join!(client, peer);
        result
    });

    assert_eq!(locate_cancel["method"], "$/cancel");
    assert_eq!(locate_cancel["params"]["id"], locate_id);
    assert_eq!(suggest_cancel["method"], "$/cancel");
    assert_eq!(suggest_cancel["params"]["id"], suggest_id);
}
