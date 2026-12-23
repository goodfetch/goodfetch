#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive a real SQLite run file and in-memory engine outside production workers"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use goodfetch_sync::Mutex;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::{RunState, RunStateOptions};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, ConnectionWriter, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::foxhound::export::{
    Export, ExportCompression, ExportFormat, ExportId, ExportSelectionChangeReason, RUN_EXPORT,
    RunExportParams,
};
use goodfetch_test_support::{TestEnv, real_time_runtime};
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;

use super::{EncodeFailure, EncodeTarget, Part, capture_selection, discover_columns, encode};
use crate::encoding::ExportOptions;
use crate::pipeline::Pipeline;
use crate::records::Pages;

const TEST_TOKEN: &str = "export-unit-test-token";
const PRODUCT_VERSION: &str = env!("CARGO_PKG_VERSION");

struct AlwaysPick;

impl Succession for AlwaysPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

/// Populates a real run file at `<home>/<major>/runs/<run_id>/run.sqlite` with
/// the `books` Dataset and the given `(number, data_json, wall_json)` rows.
async fn create_run_file(
    home: &Path,
    run_id: &str,
    rows: &[(i64, String, Option<String>)],
) -> PathBuf {
    let major = ProductVersion::parse(PRODUCT_VERSION).unwrap().major();
    let folder = home.join(format!("{major}.0")).join("runs").join(run_id);
    std::fs::create_dir_all(&folder).unwrap();
    let run_file = folder.join("run.sqlite");
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let state = RunState::open(
        run_file.clone(),
        &RunStateOptions::default(),
        vec![crate::TABLES],
        1,
        &owner,
    )
    .await
    .unwrap();
    let run_id_owned = run_id.to_owned();
    let rows_owned = rows.to_vec();
    state
        .write(move |conn| {
            conn.execute(
                "INSERT INTO run (
                    run_id, kind, needs, caller, epoch, inputs, lifecycle,
                    started_at, ended_at, instance_id, live_epoch
                 ) VALUES (
                    ?1, 'crawl', '[]', 'test', 1, '{}', 'finished',
                    '2026-01-05T09:00:00Z', '2026-01-05T09:01:00Z', ?2, 1
                 )",
                rusqlite::params![run_id_owned, [7_u8; 16].as_slice()],
            )?;
            conn.execute(
                "INSERT INTO datasets (name, position, schema, schema_hash, key)
                 VALUES ('books', 0, NULL, NULL, '[]')",
                [],
            )?;
            let mut max_num = 0_i64;
            let mut insert = conn.prepare_cached(
                "INSERT INTO records VALUES (
                    'books', ?1, ?1, 'https://shop.test/',
                    '2026-01-05T09:00:00Z', ?2, NULL, ?3
                 )",
            )?;
            for (number, data, wall) in &rows_owned {
                max_num = max_num.max(*number);
                let provenance = match wall {
                    Some(marker) => format!(r#"{{"wall":{marker}}}"#),
                    None => "{}".to_owned(),
                };
                insert.execute(rusqlite::params![number, data, provenance])?;
            }
            conn.execute(
                "INSERT INTO dataset_sequences (dataset, last_record_number, last_rejected_number)
                 VALUES ('books', ?1, 0)",
                [max_num],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    drop(state);
    owner.stop().await;
    run_file
}

async fn send_json(writer: &mut ConnectionWriter, value: Value) {
    let line = format!("{value}\n");
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn run_export_client(
    dialer: &transport::InMemoryDialer,
    run_id: &str,
    format: ExportFormat,
    wall: Option<bool>,
) -> Value {
    let (reader, mut writer) = dialer.connect().await.unwrap().split();
    let mut lines = BufReader::new(reader).lines();
    let hello = json!({
        "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION,
        "surface": "rust",
        "needs": "foxhound",
        "product_version": PRODUCT_VERSION,
        "token": TEST_TOKEN,
    });
    send_json(
        &mut writer,
        json!({ "jsonrpc": "2.0", "id": "h", "method": HELLO, "params": hello }),
    )
    .await;
    let greeted: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(greeted.get("result").is_some(), "{greeted}");

    let mut params = json!({
        "run_id": run_id,
        "dataset": "books",
        "format": format,
    });
    if let Some(w) = wall {
        params["wall"] = json!(w);
    }
    send_json(
        &mut writer,
        json!({ "jsonrpc": "2.0", "id": "e", "method": "run.export", "params": params }),
    )
    .await;
    let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    send_json(
        &mut writer,
        json!({ "jsonrpc": "2.0", "id": "s", "method": "daemon.stop", "params": {} }),
    )
    .await;
    let stopped: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    assert!(stopped.get("error").is_none(), "{stopped}");
    drop(lines);
    drop(writer);
    reply
}

/// Runs `body` inside a real `CallContext` for `run.export` against a real
/// on-disk run file created by `create_run_file`, returning the raw JSON-RPC
/// reply to `run.export` so `CallError` refusals propagate through `rpc`.
fn with_export_context<F, Fut>(
    run_id: &str,
    format: ExportFormat,
    wall: Option<bool>,
    rows: Vec<(i64, String, Option<String>)>,
    body: F,
) -> Value
where
    F: FnOnce(RunExportParams, CallContext, PathBuf) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), CallError>> + Send + 'static,
{
    let env = TestEnv::new();
    let rt = real_time_runtime();
    let run_id_owned = run_id.to_owned();
    rt.block_on(async move {
        let run_file = create_run_file(env.home(), &run_id_owned, &rows).await;
        let slot = Arc::new(Mutex::new(Some(body)));
        let run_file_for_handler = run_file.clone();

        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                Contribution::new("export-unit-test")
                    .with_run_state_tables(crate::TABLES)
                    .with_handler(Handler::new(
                        &RUN_EXPORT,
                        move |params: RunExportParams, context: CallContext| {
                            let body = slot.lock().take().expect("test handler invoked once");
                            let run_file = run_file_for_handler.clone();
                            async move {
                                let run_id = params.run_id.clone();
                                let fmt = params.format;
                                body(params, context, run_file).await?;
                                Ok(Export {
                                    export_id: ExportId::of(&run_id, 1, &"0".repeat(64)),
                                    format: fmt,
                                    compression: ExportCompression::None,
                                    records: 0,
                                    last_number: 0,
                                    size: 0,
                                    sha256: "0".repeat(64),
                                    run_epoch: 1,
                                    personal_columns: Vec::new(),
                                })
                            }
                        },
                    )),
            );
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
            channel: Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition).unwrap();
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("export-unit-test.sock"))
            .unwrap();
        let dependencies = Dependencies {
            environment: BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(env.home().to_owned()),
            clock: Clock::system(),
            entropy: Entropy::from_os().unwrap(),
            blocking: BlockingPolicy::Threads,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let daemon_options = DaemonOptions {
            token: TEST_TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix("export-unit-test.sock".into()),
            pid: 4246,
            idle_timeout: Duration::from_secs(600),
            keep_alive: true,
            holds: Holds::new(),
            succession: Arc::new(AlwaysPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(30),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            live_view: None,
            accounts: None,
            http_listener: None,
        };

        let (served, reply) = tokio::join!(
            engine.run_daemon(listener, dependencies, daemon_options),
            run_export_client(&dialer, &run_id_owned, format, wall)
        );
        assert!(matches!(served, DaemonEnd::Stopped), "{served:?}");
        reply
    })
}

fn numbered_rows(count: i64) -> Vec<(i64, String, Option<String>)> {
    (1..=count)
        .map(|n| (n, format!(r#"{{"page":{n},"title":"Book {n}"}}"#), None))
        .collect()
}

fn extract_call_error(outcome: Result<(u64, u64), EncodeFailure>) -> CallError {
    let Err(EncodeFailure::Call(err)) = outcome else {
        panic!("expected export_selection_changed, got {outcome:?}");
    };
    err
}

fn assert_selection_changed(
    reply: &Value,
    expected_reason: ExportSelectionChangeReason,
    expected_through: u64,
) {
    let data = &reply["error"]["data"];
    assert_eq!(data["code"], json!("export_selection_changed"), "{reply}");
    assert_eq!(data["reason"], json!(expected_reason), "{reply}");
    assert_eq!(data["through"], json!(expected_through), "{reply}");
    assert_eq!(data["dataset"], json!("books"), "{reply}");
}

#[derive(Clone, Copy)]
enum HistoryMutation {
    AdvanceEpoch,
    SwapInstance,
    DeleteRunFile,
    MutateRecordContent,
}

/// Removing a selected Record mid-export during a single-pass JSONL Export
/// (whether an already-read row from Page 1 or an unread row in Page 4) fails
/// with `export_selection_changed` (`records_removed`) and never sends
/// `Part::End`.
///
/// Covers: `operation:run.export`, `error:export_selection_changed`
#[rstest]
#[case::already_read_page1(10)]
#[case::unread_page4(990)]
fn single_pass_export_fails_when_selected_row_removed_mid_export(#[case] delete_number: i64) {
    let reply = with_export_context(
        &format!("single-pass-del-{delete_number}"),
        ExportFormat::Jsonl,
        None,
        numbered_rows(1000),
        move |params, context, run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            assert_eq!(snapshot.through, 1000);
            assert_eq!(snapshot.bounds.count, 1000);

            let pipeline = Pipeline::new(
                ExportFormat::Jsonl,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), None);
            // Capacity 1 ensures after receiving Page 1, `encode` can at most
            // buffer Page 2 and block on Page 3 — it cannot read Page 4 yet.
            let (send, mut receiver) = mpsc::channel(1);

            let run_id = params.run_id.clone();
            let encode_fut = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: None,
                },
                pages,
                encoding,
                send,
            );
            let driver = async {
                let first = receiver.recv().await.expect("page 1 bytes");
                assert!(matches!(first, Part::Bytes(_)));
                let conn = Connection::open(&run_file).unwrap();
                let deleted = conn
                    .execute(
                        "DELETE FROM records WHERE dataset = 'books' AND number = ?1",
                        [delete_number],
                    )
                    .unwrap();
                assert_eq!(deleted, 1);
                drop(conn);

                let mut saw_end = false;
                while let Some(part) = receiver.recv().await {
                    if matches!(part, Part::End) {
                        saw_end = true;
                    }
                }
                assert!(!saw_end, "must never publish Part::End on selection change");
            };

            let (outcome, ()) = tokio::join!(encode_fut, driver);
            Err(extract_call_error(outcome))
        },
    );
    assert_selection_changed(&reply, ExportSelectionChangeReason::RecordsRemoved, 1000);
}

/// Removing a selected Record between Pass 1 (column discovery) and Pass 2
/// (encoding) in a two-pass CSV Export fails with `export_selection_changed`
/// (`records_removed`) and never sends `Part::End`.
///
/// Covers: `operation:run.export`, `error:export_selection_changed`
#[test]
fn two_pass_export_fails_when_selected_row_removed_between_discovery_and_encoding() {
    let reply = with_export_context(
        "two-pass-del",
        ExportFormat::Csv,
        None,
        numbered_rows(5),
        |params, context, run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            let mut pipeline = Pipeline::new(
                ExportFormat::Csv,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let digest = discover_columns(&mut reader, &params, &context, snapshot, &mut pipeline)
                .await
                .unwrap();

            let conn = Connection::open(&run_file).unwrap();
            conn.execute(
                "DELETE FROM records WHERE dataset = 'books' AND number = 3",
                [],
            )
            .unwrap();
            drop(conn);

            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), None);
            let (send, mut receiver) = mpsc::channel(4);
            let outcome = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &params.run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: Some(digest),
                },
                pages,
                encoding,
                send,
            )
            .await;

            let err = extract_call_error(outcome);
            while let Some(part) = receiver.recv().await {
                assert!(!matches!(part, Part::End));
            }
            Err(err)
        },
    );
    assert_selection_changed(&reply, ExportSelectionChangeReason::RecordsRemoved, 5);
}

/// Replacing the Run's source history (advancing epoch, swapping `instance_id`,
/// removing the run file, or mutating a Record's content between passes) fails
/// with `export_selection_changed` (`history_replaced`) and never sends
/// `Part::End`.
///
/// Covers: `operation:run.export`, `error:export_selection_changed`
#[rstest]
#[case::epoch("epoch", HistoryMutation::AdvanceEpoch)]
#[case::instance("instance", HistoryMutation::SwapInstance)]
#[case::deleted("deleted", HistoryMutation::DeleteRunFile)]
#[case::content("content", HistoryMutation::MutateRecordContent)]
fn export_fails_with_history_replaced_when_source_history_changes(
    #[case] name: &str,
    #[case] mutation: HistoryMutation,
) {
    let reply = with_export_context(
        &format!("history-{name}"),
        ExportFormat::Csv,
        None,
        numbered_rows(5),
        move |params, context, run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            let mut pipeline = Pipeline::new(
                ExportFormat::Csv,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let digest = discover_columns(&mut reader, &params, &context, snapshot, &mut pipeline)
                .await
                .unwrap();

            match mutation {
                HistoryMutation::AdvanceEpoch => {
                    let conn = Connection::open(&run_file).unwrap();
                    conn.execute("UPDATE run SET epoch = 2", []).unwrap();
                }
                HistoryMutation::SwapInstance => {
                    let conn = Connection::open(&run_file).unwrap();
                    conn.execute("UPDATE run SET instance_id = ?1", [[9_u8; 16].as_slice()])
                        .unwrap();
                }
                HistoryMutation::DeleteRunFile => {
                    std::fs::remove_file(&run_file).unwrap();
                }
                HistoryMutation::MutateRecordContent => {
                    let conn = Connection::open(&run_file).unwrap();
                    conn.execute(
                        "UPDATE records SET data = '{\"page\":2,\"title\":\"Tampered\"}' WHERE dataset = 'books' AND number = 2",
                        [],
                    )
                    .unwrap();
                }
            }

            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), None);
            let (send, mut receiver) = mpsc::channel(4);
            let outcome = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &params.run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: Some(digest),
                },
                pages,
                encoding,
                send,
            )
            .await;

            let err = extract_call_error(outcome);
            while let Some(part) = receiver.recv().await {
                assert!(!matches!(part, Part::End));
            }
            Err(err)
        },
    );
    assert_selection_changed(&reply, ExportSelectionChangeReason::HistoryReplaced, 5);
}

/// Mutating an integer field to a float between Pass 1 (column discovery) and
/// Pass 2 (encoding) in typed Exports (Avro of any size, and Parquet / Arrow IPC
/// across the 8,192-row batch flush boundary) fails cleanly with
/// `export_selection_changed` (`history_replaced`) instead of panicking.
///
/// Covers: `operation:run.export`, `error:export_selection_changed`
#[rstest]
#[case::avro("avro", ExportFormat::Avro, 5)]
#[case::parquet_over_batch("parquet", ExportFormat::Parquet, 8193)]
#[case::arrow_ipc_over_batch("arrow", ExportFormat::ArrowIpc, 8193)]
fn typed_export_pass2_content_type_drift_returns_history_replaced_without_panicking(
    #[case] tag: &str,
    #[case] format: ExportFormat,
    #[case] row_count: i64,
) {
    let expected_through = u64::try_from(row_count).unwrap();
    let reply = with_export_context(
        &format!("typed-drift-{tag}"),
        format,
        None,
        numbered_rows(row_count),
        move |params, context, run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            let mut pipeline =
                Pipeline::new(format, ExportOptions::of("books"), ExportCompression::None);
            let digest = discover_columns(&mut reader, &params, &context, snapshot, &mut pipeline)
                .await
                .unwrap();

            let conn = Connection::open(&run_file).unwrap();
            conn.execute(
                "UPDATE records SET data = '{\"page\":2.5,\"title\":\"Drifted\"}' WHERE dataset = 'books' AND number = 2",
                [],
            )
            .unwrap();
            drop(conn);

            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), None);
            let (send, mut receiver) = mpsc::channel(4);
            let run_id = params.run_id.clone();
            let encode_fut = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: Some(digest),
                },
                pages,
                encoding,
                send,
            );
            let drain = async {
                let mut saw_end = false;
                while let Some(part) = receiver.recv().await {
                    if matches!(part, Part::End) {
                        saw_end = true;
                    }
                }
                saw_end
            };

            let (outcome, saw_end) = tokio::join!(encode_fut, drain);
            assert!(!saw_end, "must never publish Part::End on pass-2 drift");
            Err(extract_call_error(outcome))
        },
    );
    assert_selection_changed(
        &reply,
        ExportSelectionChangeReason::HistoryReplaced,
        expected_through,
    );
}

/// Appending a new Record strictly above the start upper bound (`through`) is
/// harmless in both single-pass and two-pass Exports and never leaks the
/// appended Record or its new columns into the Export.
///
/// Covers: `operation:run.export`
#[test]
fn harmless_append_above_bound_succeeds_and_excludes_later_record() {
    let reply = with_export_context(
        "append-above-bound",
        ExportFormat::Csv,
        None,
        numbered_rows(1000),
        |params, context, run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            let mut pipeline = Pipeline::new(
                ExportFormat::Csv,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let digest = discover_columns(&mut reader, &params, &context, snapshot, &mut pipeline)
                .await
                .unwrap();

            // Append Record 1001 above `through = 1000` with a new field.
            let conn = Connection::open(&run_file).unwrap();
            conn.execute(
                "INSERT INTO records VALUES (
                    'books', 1001, '1001', 'https://shop.test/',
                    '2026-01-05T09:02:00Z',
                    '{\"page\":1001,\"title\":\"Beyond\",\"beyond_bound\":\"nope\"}',
                    NULL, '{}'
                 )",
                [],
            )
            .unwrap();
            conn.execute(
                "UPDATE dataset_sequences SET last_record_number = 1001 WHERE dataset = 'books'",
                [],
            )
            .unwrap();
            drop(conn);

            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), None);
            let (send, mut receiver) = mpsc::channel(1);
            let run_id = params.run_id.clone();

            let encode_fut = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: Some(digest),
                },
                pages,
                encoding,
                send,
            );
            let collector = async {
                let mut bytes = Vec::new();
                let mut saw_end = false;
                while let Some(part) = receiver.recv().await {
                    match part {
                        Part::Bytes(chunk) => bytes.extend_from_slice(&chunk),
                        Part::End => saw_end = true,
                    }
                }
                (bytes, saw_end)
            };

            let (outcome, (bytes, saw_end)) = tokio::join!(encode_fut, collector);
            let (records, last_number) = outcome.unwrap();
            assert_eq!((records, last_number, saw_end), (1000, 1000, true));
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains("beyond_bound"));
            assert!(!text.contains("Beyond"));
            assert_eq!(text.lines().count(), 1001); // 1 header + 1000 rows
            Ok(())
        },
    );
    assert!(reply.get("result").is_some(), "{reply}");
}

/// Selecting only Record 3 of 5 by Wall reports count 1 and `last_number` 3.
///
/// Covers: `operation:run.export`
#[test]
fn wall_selection_of_record_3_of_5_reports_count_1_and_last_number_3() {
    let mut five = numbered_rows(5);
    five[2].2 = Some(r#"{"kind":"paywall","vendor":"v"}"#.to_owned());

    let reply = with_export_context(
        "wall-3-of-5",
        ExportFormat::Jsonl,
        Some(true),
        five,
        |params, context, _run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            assert_eq!(
                (
                    snapshot.through,
                    snapshot.bounds.count,
                    snapshot.bounds.first_number,
                    snapshot.bounds.last_number
                ),
                (5, 1, 3, 3)
            );
            let pipeline = Pipeline::new(
                ExportFormat::Jsonl,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), Some(true));
            let (send, mut receiver) = mpsc::channel(4);
            let (records, last_number) = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &params.run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: None,
                },
                pages,
                encoding,
                send,
            )
            .await
            .unwrap();
            assert_eq!((records, last_number), (1, 3));
            let mut bytes = Vec::new();
            while let Some(Part::Bytes(chunk)) = receiver.recv().await {
                bytes.extend_from_slice(&chunk);
            }
            let row: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(row["page"], json!(3));
            assert_eq!(row["#wall"]["kind"], json!("paywall"));
            Ok(())
        },
    );
    assert!(reply.get("result").is_some(), "{reply}");
}

/// Selecting zero matching Records reports count 0 and `last_number` 0.
///
/// Covers: `operation:run.export`
#[test]
fn empty_wall_selection_reports_count_0_and_last_number_0() {
    let reply = with_export_context(
        "wall-empty",
        ExportFormat::Jsonl,
        Some(true),
        numbered_rows(3),
        |params, context, _run_file| async move {
            let mut reader = context.runs().reader(params.run_id.clone()).await.unwrap();
            let (snapshot, _) = capture_selection(&mut reader, &params, &context)
                .await
                .unwrap();
            assert_eq!(
                (
                    snapshot.through,
                    snapshot.bounds.count,
                    snapshot.bounds.first_number,
                    snapshot.bounds.last_number
                ),
                (3, 0, 0, 0)
            );
            let pipeline = Pipeline::new(
                ExportFormat::Jsonl,
                ExportOptions::of("books"),
                ExportCompression::None,
            );
            let encoding = pipeline.encoding("books").unwrap();
            let pages = Pages::new("books", 0, Some(snapshot.through), Some(true));
            let (send, mut receiver) = mpsc::channel(4);
            let (records, last_number) = encode(
                &mut reader,
                &context,
                EncodeTarget {
                    run_id: &params.run_id,
                    dataset: "books",
                    snapshot,
                    pass1_digest: None,
                },
                pages,
                encoding,
                send,
            )
            .await
            .unwrap();
            assert_eq!((records, last_number), (0, 0));
            let mut bytes = Vec::new();
            let mut saw_end = false;
            while let Some(part) = receiver.recv().await {
                match part {
                    Part::Bytes(chunk) => bytes.extend_from_slice(&chunk),
                    Part::End => saw_end = true,
                }
            }
            assert!(bytes.is_empty() && saw_end);
            Ok(())
        },
    );
    assert!(reply.get("result").is_some(), "{reply}");
}
