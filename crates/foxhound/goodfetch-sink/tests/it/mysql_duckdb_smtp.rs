//! MySQL/MariaDB, DuckDB and SMTP in-binary Sink conformance tests (ADRs 0026,
//! 0043, 0067 and 0127; issue 1163):
//! - DuckDB: embedded file, `GuaranteeClass::Fenced`, `upsert`, `insert_only`,
//!   `history` and `replace`, schema evolution, epoch-1->epoch-2 takeover and
//!   zombie fencing, `Fault::AnswerLost` retry, Unicode byte-for-byte
//!   round-trip, Secret canary redaction, `map_failure()`.
//! - SMTP: loopback SMTP receiver, `GuaranteeClass::AtLeastOnce`,
//!   `X-Goodfetch-Delivery-Id` and `X-Goodfetch-Run-Epoch` headers, decoded
//!   MIME body Unicode byte-for-byte round-trip, non-vacuous Secret canary
//!   redaction, `map_failure()`.
//! - MySQL/MariaDB: pinned `mariadb:11-ubi9` container, `GuaranteeClass::Fenced`,
//!   `upsert`, `insert_only`, `history` and `replace`, schema evolution,
//!   epoch-1->epoch-2 takeover and zombie fencing, `Fault::AnswerLost` retry,
//!   Unicode byte-for-byte round-trip, non-vacuous Secret canary redaction,
//!   `map_failure()`.
#![expect(
    clippy::disallowed_methods,
    reason = "container test helper spawns podman/docker and polls loopback TCP on the real clock"
)]
#![expect(
    clippy::disallowed_types,
    reason = "loopback TCP readiness probe and in-process SMTP test receiver"
)]

#[cfg(target_os = "linux")]
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::mask::{Masks, Reach, Redaction};
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use goodfetch_sink::{
    Driver, DuckDbError, DuckDbSink, FailureKind, GuaranteeClass, MySqlSink, RunCopy, SmtpError,
    SmtpSink, Status, map_duckdb_error, map_smtp_error,
};
#[cfg(target_os = "linux")]
use goodfetch_sink::{MySqlError, map_mysql_error};
use goodfetch_test_support::{Canaries, Output, SecretKind};
#[cfg(target_os = "linux")]
use mysql_async::prelude::Queryable as _;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

#[cfg(target_os = "linux")]
use crate::containers::ContainerGuard;
use crate::containers::{unicode_value, url_with_credentials};
use crate::faults::{Fault, Faulty};
use crate::run_files::{commit, copy, items, run_file};

type ItemRow = (String, Option<f64>, Option<String>, Option<String>);

fn decode_quoted_printable(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn decode_base64_body(input: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace() && *b != b'=')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let a = val(chunk[0]).unwrap();
        let b = val(chunk[1]).unwrap();
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 {
            let c = val(chunk[2]).unwrap();
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 {
                let d = val(chunk[3]).unwrap();
                out.push((c << 6) | d);
            }
        }
    }
    out
}

fn extract_smtp_jsonl_body(raw: &str) -> Vec<Value> {
    let (headers, body) = raw
        .split_once("\r\n\r\n")
        .or_else(|| raw.split_once("\n\n"))
        .expect("SMTP message must have header/body separator");
    let lower_headers = headers.to_ascii_lowercase();
    let decoded = if lower_headers.contains("content-transfer-encoding: base64") {
        String::from_utf8(decode_base64_body(body)).unwrap()
    } else if lower_headers.contains("content-transfer-encoding: quoted-printable") {
        String::from_utf8(decode_quoted_printable(body)).unwrap()
    } else {
        body.to_owned()
    };
    decoded
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// DuckDB Sink conformance: Fenced, `upsert` + `insert_only` + schema evolution +
/// `history` + `replace` + epoch-1->epoch-2 takeover + zombie fencing +
/// `Fault::AnswerLost` retry + Unicode byte-for-byte round-trip + Secret canary.
///
/// Covers: sink:duckdb
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end DuckDB conformance exercises all write modes, fault retry, fencing, Unicode, and canary checks"
)]
fn duckdb_sink_conformance_fenced_write_modes_and_unicode() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("sink.duckdb");
    let dsn = format!("duckdb://{}", db_path.display());

    let mut canaries = Canaries::new(11631);
    let canary_val = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join("duck_token", &SecretString::from(canary_val), Reach::Value);

    let unicode = unicode_value();
    let sink = DuckDbSink::open(
        &dsn,
        "products",
        WriteMode::Upsert,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let debug_str = format!("{sink:?}");
    let faulty = Faulty::new(sink, Fault::AnswerLost(1));
    let records = run_file(&[(
        "products",
        vec![
            json!({ "sku": "D1", "price": 10 }),
            json!({ "sku": "D1", "price": 14.5 }),
            json!({ "sku": "D2", "price": "free", "uni": unicode }),
        ],
    )]);
    let mut driver = Driver::new("duck", faulty, copy(1), vec!["products".to_owned()])
        .with_clock(Clock::system())
        .with_masks(masks.clone())
        .with_batch_records(2)
        .keyed(Some(vec!["sku".to_owned()]));
    assert!(matches!(
        driver.deliver(&records).unwrap(),
        Status::Behind { .. }
    ));
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
    drop(driver);

    // InsertOnly preserves first version.
    let io_sink = DuckDbSink::open(
        &dsn,
        "products_io",
        WriteMode::InsertOnly,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let io_recs = run_file(&[(
        "products",
        vec![
            json!({ "sku": "I1", "price": 10 }),
            json!({ "sku": "I1", "price": 99 }),
            json!({ "sku": "I2", "price": 20 }),
        ],
    )]);
    let mut io_driver = Driver::new(
        "duck_io",
        io_sink,
        RunCopy {
            run_id: "run-duck-io".into(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(io_driver.deliver(&io_recs).unwrap(), Status::Complete);
    drop(io_driver);

    // History closes previous version.
    let h_sink = DuckDbSink::open(
        &dsn,
        "products_hist",
        WriteMode::History,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let h_recs = run_file(&[("products", vec![json!({ "sku": "H1", "price": 10 })])]);
    let mut h_driver = Driver::new(
        "duck_hist",
        h_sink,
        RunCopy {
            run_id: "run-duck-hist".into(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["sku".to_owned()]));
    assert_eq!(h_driver.deliver(&h_recs).unwrap(), Status::Complete);
    commit(
        &h_recs,
        "products",
        2,
        &[json!({ "sku": "H1", "price": 25 })],
    );
    assert_eq!(h_driver.deliver(&h_recs).unwrap(), Status::Complete);
    drop(h_driver);

    // Replace swaps target atomically at finish, and Epoch 2 takes over from
    // Epoch 1 while fencing out zombie Epoch 1.
    let r_sink_e1 = DuckDbSink::open(
        &dsn,
        "products_rep",
        WriteMode::Replace,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let r_recs_e1 = run_file(&[("products", items("old-", 1))]);
    let mut r_driver_e1 = Driver::new(
        "duck_rep",
        r_sink_e1,
        RunCopy {
            run_id: "run-duck-rep".into(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["item".to_owned()]));
    assert_eq!(r_driver_e1.deliver(&r_recs_e1).unwrap(), Status::Complete);
    assert_eq!(r_driver_e1.delivered_count(), 0);
    assert_eq!(r_driver_e1.finish(), Status::Complete);
    assert_eq!(r_driver_e1.delivered_count(), 1);
    drop(r_driver_e1);

    let r_sink = DuckDbSink::open(
        &dsn,
        "products_rep",
        WriteMode::Replace,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let r_recs = run_file(&[("products", items("dr-", 2))]);
    let mut r_driver = Driver::new(
        "duck_rep",
        r_sink,
        RunCopy {
            run_id: "run-duck-rep".into(),
            run_epoch: 2,
        },
        vec!["products".to_owned()],
    )
    .keyed(Some(vec!["item".to_owned()]));
    assert_eq!(r_driver.deliver(&r_recs).unwrap(), Status::Complete);
    assert_eq!(r_driver.delivered_count(), 0);
    assert_eq!(r_driver.finish(), Status::Complete);
    assert_eq!(r_driver.delivered_count(), 2);
    drop(r_driver);

    let zombie = DuckDbSink::open(
        &dsn,
        "products_rep",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let mut z_driver = Driver::new(
        "duck_rep",
        zombie,
        RunCopy {
            run_id: "run-duck-rep".into(),
            run_epoch: 1,
        },
        vec!["products".to_owned()],
    );
    assert_eq!(
        z_driver.deliver(&r_recs).unwrap(),
        Status::Superseded { run_epoch: 2 }
    );
    drop(z_driver);

    let conn = duckdb::Connection::open(&db_path).unwrap();
    let mut stmt = conn
        .prepare("SELECT sku, price, price__v_text, uni FROM products ORDER BY sku")
        .unwrap();
    let rows: Vec<ItemRow> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "D1");
    assert!((rows[0].1.unwrap() - 14.5).abs() < f64::EPSILON);
    assert_eq!(rows[1].2.as_deref(), Some("free"));
    let decoded_uni: Value = serde_json::from_str(rows[1].3.as_deref().unwrap()).unwrap();
    assert_eq!(decoded_uni, unicode);

    let io_price: i64 = conn
        .query_row("SELECT price FROM products_io WHERE sku = 'I1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(io_price, 10);

    let mut h_stmt = conn
        .prepare("SELECT _goodfetch_valid_to FROM products_hist ORDER BY _goodfetch_record_number")
        .unwrap();
    let h_valid_to: Vec<Option<String>> = h_stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(h_valid_to.len(), 2);
    assert!(h_valid_to[0].is_some(), "v1 must be closed");
    assert!(h_valid_to[1].is_none(), "v2 must be current");

    let rep_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM products_rep", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rep_count, 2);

    assert!(
        canaries
            .leaks(&[Output::Bytes {
                name: "duck_debug",
                bytes: debug_str.as_bytes(),
            }])
            .unwrap()
            .is_empty(),
        "secret canary leaked into DuckDB Debug"
    );
    assert_eq!(
        map_duckdb_error(DuckDbError::RejectedRecord("bad".into())).kind(),
        FailureKind::RejectedRecords
    );
    assert_eq!(
        map_duckdb_error(DuckDbError::Config("empty".into())).kind(),
        FailureKind::Permanent
    );
}

/// DuckDB Sink Appender writes multi-hundred-record batches in `Append`,
/// `Upsert` (last-write-wins intra-batch deduplication + integer-to-float
/// widening), and `History` (intra-batch version chaining) modes
/// (spec #4663 / #4702).
///
/// Covers: sink:duckdb
#[test]
fn duckdb_sink_appender_handles_large_batches_dedup_and_intra_batch_history() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("appender.duckdb");
    let dsn = format!("duckdb://{}", db_path.display());

    let deliver_batch = |table: &str, mode: WriteMode, run_id: &str, key: Option<&str>, recs| {
        let sink = DuckDbSink::open(&dsn, table, mode, SchemaContract::Evolve, false).unwrap();
        let db = run_file(&[("items", recs)]);
        let mut drv = Driver::new(
            table,
            sink,
            RunCopy {
                run_id: run_id.into(),
                run_epoch: 1,
            },
            vec!["items".to_owned()],
        )
        .with_batch_records(256);
        if let Some(k) = key {
            drv = drv.keyed(Some(vec![k.to_owned()]));
        }
        assert_eq!(drv.deliver(&db).unwrap(), Status::Complete);
    };

    // 1. Append 250 records in one batch.
    deliver_batch(
        "append_items",
        WriteMode::Append,
        "run-append",
        None,
        (1..=250)
            .map(|n| json!({ "seq": n, "label": format!("row-{n}"), "flag": n % 2 == 0 }))
            .collect(),
    );

    // 2. Upsert with intra-batch duplicate keys + integer-to-float widening.
    deliver_batch(
        "upsert_items",
        WriteMode::Upsert,
        "run-upsert",
        Some("sku"),
        vec![
            json!({ "sku": "K1", "price": 10 }),
            json!({ "sku": "K2", "price": 20 }),
            json!({ "sku": "K1", "price": 12.75 }),
            json!({ "sku": "K2", "price": 25 }),
            json!({ "sku": "K3", "price": 30 }),
        ],
    );

    // 3. History with intra-batch duplicate keys chains `_goodfetch_valid_to`.
    deliver_batch(
        "hist_items",
        WriteMode::History,
        "run-hist-batch",
        Some("sku"),
        vec![
            json!({ "sku": "H1", "ver": 1 }),
            json!({ "sku": "H1", "ver": 2 }),
            json!({ "sku": "H1", "ver": 3 }),
        ],
    );

    let conn = duckdb::Connection::open(&db_path).unwrap();
    let append_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM append_items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(append_count, 250);

    let mut u_stmt = conn
        .prepare("SELECT sku, price FROM upsert_items ORDER BY sku")
        .unwrap();
    let u_rows: Vec<(String, f64)> = u_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(u_rows.len(), 3);
    assert_eq!(u_rows[0].0, "K1");
    assert!((u_rows[0].1 - 12.75).abs() < f64::EPSILON);
    assert_eq!(u_rows[1].0, "K2");
    assert!((u_rows[1].1 - 25.0).abs() < f64::EPSILON);
    assert_eq!(u_rows[2].0, "K3");
    assert!((u_rows[2].1 - 30.0).abs() < f64::EPSILON);

    let mut h_stmt = conn
        .prepare("SELECT ver, _goodfetch_valid_to FROM hist_items ORDER BY ver")
        .unwrap();
    let h_rows: Vec<(i64, Option<String>)> = h_stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(h_rows.len(), 3);
    assert!(h_rows[0].1.is_some(), "v1 must be closed");
    assert!(h_rows[1].1.is_some(), "v2 must be closed");
    assert!(h_rows[2].1.is_none(), "v3 must remain open");
}

/// Minimal loopback SMTP server capturing every received DATA message.
async fn start_loopback_smtp() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let messages = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = Arc::clone(&messages);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let captured = Arc::clone(&captured);
            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                let _ = write_half.write_all(b"220 localhost ESMTP ready\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let upper = line.trim().to_ascii_uppercase();
                    if upper.starts_with("EHLO") {
                        let _ = write_half
                            .write_all(b"250-localhost\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n")
                            .await;
                    } else if upper.starts_with("AUTH") {
                        let _ = write_half
                            .write_all(b"235 Authentication successful\r\n")
                            .await;
                    } else if upper.starts_with("MAIL FROM:") || upper.starts_with("RCPT TO:") {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    } else if upper == "DATA" {
                        let _ = write_half
                            .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                            .await;
                        let mut data = String::new();
                        loop {
                            let mut dline = String::new();
                            if reader.read_line(&mut dline).await.unwrap_or(0) == 0 {
                                break;
                            }
                            if dline == ".\r\n" || dline == ".\n" {
                                break;
                            }
                            data.push_str(&dline);
                        }
                        captured.lock().unwrap().push(data);
                        let _ = write_half.write_all(b"250 Queued\r\n").await;
                    } else if upper == "QUIT" {
                        let _ = write_half.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = write_half.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });
    (port, messages)
}

/// SMTP Sink conformance: proves `GuaranteeClass::AtLeastOnce` with
/// `X-Goodfetch-Delivery-Id` and `X-Goodfetch-Run-Epoch` headers so a receiver
/// can deduplicate, decodes the MIME body to assert byte-for-byte Unicode
/// round-trip, and masks Secret canaries in credentials and `Debug` output.
///
/// Covers: sink:smtp
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smtp_sink_proves_at_least_once_with_delivery_id_headers() {
    let (port, captured) = start_loopback_smtp().await;
    let mut canaries = Canaries::new(1163);
    let smtp_secret = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let url = url_with_credentials(
        &format!(
            "smtp://127.0.0.1:{port}?from=crawler@example.test&to=inbox@example.test&allow_insecure=true"
        ),
        "mailer",
        &smtp_secret,
    );

    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join("smtp_pass", &SecretString::from(smtp_secret), Reach::Value);

    let unicode = unicode_value();
    let expected_unicode = unicode.clone();
    let url_clone = url.clone();
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let endpoint = goodfetch_engine::notification_endpoint::NotificationEndpoint::of(
        &resolved,
        Clock::system(),
        goodfetch_engine::tasks::TaskOwner::root(goodfetch_engine::tasks::BlockingPolicy::Inline)
            .blocking_threads(),
    );
    let (class, debug_str) = tokio::task::spawn_blocking(move || {
        let sink = SmtpSink::from_url("mail_sink", &url_clone, None, endpoint).unwrap();
        let debug_str = format!("{sink:?}");
        let records = run_file(&[("alerts", vec![json!({ "msg": "hello" }), unicode])]);
        let mut driver = Driver::new("mail_sink", sink, copy(3), vec!["alerts".to_owned()])
            .with_clock(Clock::system())
            .with_masks(masks);
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        (driver.class(), debug_str)
    })
    .await
    .unwrap();
    assert_eq!(class, Some(GuaranteeClass::AtLeastOnce));

    let msgs = captured.lock().unwrap().clone();
    assert_eq!(msgs.len(), 1);
    let raw = &msgs[0];
    assert!(
        raw.contains("X-Goodfetch-Delivery-Id: run-1/mail_sink/alerts/1-2"),
        "missing delivery ID header: {raw}"
    );
    assert!(
        raw.contains("X-Goodfetch-Run-Epoch: 3"),
        "missing run epoch header: {raw}"
    );
    let decoded_records = extract_smtp_jsonl_body(raw);
    assert_eq!(decoded_records.len(), 2);
    assert_eq!(decoded_records[0], json!({ "msg": "hello" }));
    assert_eq!(decoded_records[1], expected_unicode);
    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "smtp_message",
                    bytes: raw.as_bytes(),
                },
                Output::Bytes {
                    name: "smtp_debug",
                    bytes: debug_str.as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into SMTP message or Debug"
    );
    assert_eq!(
        map_smtp_error(SmtpError::Config("bad".into())).kind(),
        FailureKind::Permanent
    );
}

#[cfg(target_os = "linux")]
struct MariaDbContainer {
    _guard: ContainerGuard,
    dsn: String,
}

#[cfg(target_os = "linux")]
impl MariaDbContainer {
    const IMAGE_FILE: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/mariadb/image.toml"
    ));

    async fn start(password: &str) -> Self {
        let pass_env = format!("MARIADB_PASSWORD={password}");
        let guard = ContainerGuard::spawn(
            Self::IMAGE_FILE,
            &[
                "-p",
                "127.0.0.1::3306",
                "-e",
                "MARIADB_ROOT_PASSWORD=rootpass",
                "-e",
                "MARIADB_DATABASE=goodfetch",
                "-e",
                "MARIADB_USER=goodfetch",
                "-e",
                &pass_env,
            ],
            &[],
        );
        let port = guard.published_port("3306/tcp");
        let host_port = format!("127.0.0.1:{port}");
        let dsn = url_with_credentials(
            &format!("mysql://{host_port}/goodfetch"),
            "goodfetch",
            password,
        );

        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            if TcpStream::connect(&host_port).is_ok()
                && let Ok(opts) = mysql_async::Opts::from_url(&dsn)
            {
                let pool = mysql_async::Pool::new(opts);
                let ok = pool.get_conn().await.is_ok();
                let _ = pool.disconnect().await;
                if ok {
                    return Self { _guard: guard, dsn };
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        panic!("mariadb container did not accept connections at {host_port} within 45s");
    }
}

/// MySQL/MariaDB Sink conformance against pinned `mariadb:11-ubi9`:
/// proves `GuaranteeClass::Fenced`, `upsert` + `insert_only` + schema evolution +
/// `history` + `replace` + epoch-1->epoch-2 takeover + zombie fencing +
/// `Fault::AnswerLost` retry + Unicode byte-for-byte round-trip + non-vacuous
/// Secret canary redaction + ADR 0127 `map_failure()`.
///
/// Covers: sink:mysql
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end MariaDB conformance exercises all write modes, fault retry, fencing, Unicode, and canary checks"
)]
async fn mysql_mariadb_sink_conformance_against_mariadb_container() {
    let mut canaries = Canaries::new(11632);
    let my_pass = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let db = MariaDbContainer::start(&my_pass).await;
    let dsn = db.dsn.clone();
    let unicode = unicode_value();
    let unicode_expected = unicode.clone();

    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join("mysql_pass", &SecretString::from(my_pass), Reach::Value);

    let dsn_clone = dsn.clone();
    let debug_str = tokio::task::spawn_blocking(move || {
        let sink = MySqlSink::new(
            &dsn_clone,
            "products_my",
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let debug_str = format!("{sink:?}");
        let faulty = Faulty::new(sink, Fault::AnswerLost(1));
        let records = run_file(&[(
            "products",
            vec![
                json!({ "sku": "M1", "price": 10 }),
                json!({ "sku": "M1", "price": 19.5 }),
                json!({ "sku": "M2", "price": "free", "uni": unicode }),
            ],
        )]);
        let mut driver = Driver::new("my_sink", faulty, copy(1), vec!["products".to_owned()])
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .with_batch_records(2)
            .keyed(Some(vec!["sku".to_owned()]));
        assert!(matches!(
            driver.deliver(&records).unwrap(),
            Status::Behind { .. }
        ));
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));

        // InsertOnly preserves first value.
        let io_sink = MySqlSink::new(
            &dsn_clone,
            "products_io",
            WriteMode::InsertOnly,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let io_recs = run_file(&[(
            "products",
            vec![
                json!({ "sku": "I1", "price": 10 }),
                json!({ "sku": "I1", "price": 99 }),
                json!({ "sku": "I2", "price": 20 }),
            ],
        )]);
        let mut io_driver = Driver::new(
            "my_io",
            io_sink,
            RunCopy {
                run_id: "run-my-io".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(io_driver.deliver(&io_recs).unwrap(), Status::Complete);

        // History mode closes earlier version.
        let h_sink = MySqlSink::new(
            &dsn_clone,
            "products_hist",
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let h_recs = run_file(&[("products", items("h", 1))]);
        let mut h_driver = Driver::new(
            "my_hist",
            h_sink,
            RunCopy {
                run_id: "run-my-hist".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["item".to_owned()]));
        assert_eq!(h_driver.deliver(&h_recs).unwrap(), Status::Complete);
        commit(&h_recs, "products", 2, &[json!({ "item": "h1" })]);
        assert_eq!(h_driver.deliver(&h_recs).unwrap(), Status::Complete);

        // Replace mode swaps staged rows at finish, and Epoch 2 takes over
        // from Epoch 1 while fencing out zombie Epoch 1.
        let r_sink_e1 = MySqlSink::new(
            &dsn_clone,
            "products_rep",
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let r_recs_e1 = run_file(&[("products", items("old-", 1))]);
        let mut r_driver_e1 = Driver::new(
            "my_rep",
            r_sink_e1,
            RunCopy {
                run_id: "run-my-rep".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .with_masks(masks.clone())
        .keyed(Some(vec!["item".to_owned()]));
        assert_eq!(r_driver_e1.deliver(&r_recs_e1).unwrap(), Status::Complete);
        assert_eq!(r_driver_e1.delivered_count(), 0);
        assert_eq!(r_driver_e1.finish(), Status::Complete);
        assert_eq!(r_driver_e1.delivered_count(), 1);

        let r_sink = MySqlSink::new(
            &dsn_clone,
            "products_rep",
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let r_recs = run_file(&[("products", items("mr-", 2))]);
        let mut r_driver = Driver::new(
            "my_rep",
            r_sink,
            RunCopy {
                run_id: "run-my-rep".into(),
                run_epoch: 2,
            },
            vec!["products".to_owned()],
        )
        .with_masks(masks)
        .keyed(Some(vec!["item".to_owned()]));
        assert_eq!(r_driver.deliver(&r_recs).unwrap(), Status::Complete);
        assert_eq!(r_driver.delivered_count(), 0);
        assert_eq!(r_driver.finish(), Status::Complete);
        assert_eq!(r_driver.delivered_count(), 2);

        let zombie = MySqlSink::new(
            &dsn_clone,
            "products_rep",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let mut z_driver = Driver::new(
            "my_rep",
            zombie,
            RunCopy {
                run_id: "run-my-rep".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        );
        assert_eq!(
            z_driver.deliver(&r_recs).unwrap(),
            Status::Superseded { run_epoch: 2 }
        );

        debug_str
    })
    .await
    .unwrap();

    let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(&dsn).unwrap());
    let mut conn = pool.get_conn().await.unwrap();
    let rows: Vec<ItemRow> = conn
        .query("SELECT `sku`, `price`, `price__v_text`, `uni` FROM `products_my` ORDER BY `sku`")
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert!((rows[0].1.unwrap() - 19.5).abs() < f64::EPSILON);
    assert_eq!(rows[1].2.as_deref(), Some("free"));
    let decoded_uni: Value = serde_json::from_str(rows[1].3.as_deref().unwrap()).unwrap();
    assert_eq!(decoded_uni, unicode_expected);

    let io_rows: Vec<(String, i64)> = conn
        .query("SELECT `sku`, `price` FROM `products_io` ORDER BY `sku`")
        .await
        .unwrap();
    assert_eq!(io_rows, vec![("I1".to_owned(), 10), ("I2".to_owned(), 20)]);

    let hist_rows: Vec<Option<String>> = conn
        .query(
            "SELECT `_goodfetch_valid_to` FROM `products_hist` ORDER BY `_goodfetch_record_number`",
        )
        .await
        .unwrap();
    assert_eq!(hist_rows.len(), 2);
    assert!(hist_rows[0].is_some(), "v1 must be closed");
    assert!(hist_rows[1].is_none(), "v2 must be current");

    let rep_rows: Vec<String> = conn
        .query("SELECT `item` FROM `products_rep` ORDER BY `item`")
        .await
        .unwrap();
    assert_eq!(rep_rows, vec!["mr-1", "mr-2"]);

    drop(conn);
    let _ = pool.disconnect().await;

    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "mysql_debug",
                    bytes: debug_str.as_bytes(),
                },
                Output::Bytes {
                    name: "mysql_rep_rows",
                    bytes: rep_rows.join("\n").as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into MySQL Debug or rows"
    );
    assert_eq!(
        map_mysql_error(MySqlError::RejectedRecord("bad".into())).kind(),
        FailureKind::RejectedRecords
    );
    assert_eq!(
        map_mysql_error(MySqlError::Config("empty".into())).kind(),
        FailureKind::Permanent
    );
}

#[cfg(target_os = "linux")]
struct MariaDbParityBackend {
    dsn: String,
    rt: tokio::runtime::Handle,
    pool: mysql_async::Pool,
}

#[cfg(target_os = "linux")]
impl crate::write_modes::row_store_parity::RowStoreParityBackend for MariaDbParityBackend {
    type Sink = MySqlSink;

    fn expected_class(&self) -> GuaranteeClass {
        GuaranteeClass::Fenced
    }

    fn open_sink(&self, target: &str, mode: WriteMode, _key: Option<Vec<String>>) -> Self::Sink {
        MySqlSink::new(&self.dsn, target, mode, SchemaContract::Evolve, false).unwrap()
    }

    fn seed_closed_only_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        sku: &str,
        v: i64,
        valid_from: &str,
        valid_to: &str,
    ) {
        let key_json = format!(r#"["{sku}"]"#);
        let key_hash =
            goodfetch_sink::conflict_key_digest(WriteMode::History, "", "products", &key_json);
        let sql = format!(
            "INSERT INTO `{target}` (
                `_goodfetch_delivery_id`, `_goodfetch_dataset`, `_goodfetch_record_number`,
                `_goodfetch_run_id`, `_goodfetch_run_epoch`, `_goodfetch_committed_at`,
                `_goodfetch_meta`, `_goodfetch_key`, `_goodfetch_deleted`,
                `_goodfetch_valid_from`, `_goodfetch_valid_to`, `_goodfetch_key_hash`, `sku`, `v`
            ) VALUES (
                ?, 'products', 1, ?, 1, ?, NULL, ?, 0, ?, ?, ?, ?, ?
            )"
        );
        self.rt.block_on(async {
            let mut conn = self.pool.get_conn().await.unwrap();
            conn.exec_drop(
                sql,
                (
                    delivery_id,
                    run_id,
                    valid_from,
                    key_json,
                    valid_from,
                    valid_to,
                    key_hash.as_slice(),
                    sku,
                    v,
                ),
            )
            .await
            .unwrap();
        });
    }

    fn seed_open_tombstone_history_row(
        &self,
        target: &str,
        delivery_id: &str,
        run_id: &str,
        run_epoch: u64,
        record_number: u64,
        sku: &str,
        v: i64,
        at: &str,
    ) {
        let key_json = format!(r#"["{sku}"]"#);
        let key_hash =
            goodfetch_sink::conflict_key_digest(WriteMode::History, "", "products", &key_json);
        let close_sql = format!(
            "UPDATE `{target}` SET `_goodfetch_valid_to` = ?
             WHERE `_goodfetch_key_hash` = ?
               AND `_goodfetch_dataset` = 'products'
               AND `_goodfetch_key` = ?
               AND `_goodfetch_valid_to` IS NULL"
        );
        let insert_sql = format!(
            "INSERT INTO `{target}` (
                `_goodfetch_delivery_id`, `_goodfetch_dataset`, `_goodfetch_record_number`,
                `_goodfetch_run_id`, `_goodfetch_run_epoch`, `_goodfetch_committed_at`,
                `_goodfetch_meta`, `_goodfetch_key`, `_goodfetch_deleted`,
                `_goodfetch_valid_from`, `_goodfetch_valid_to`, `_goodfetch_key_hash`, `sku`, `v`
            ) VALUES (
                ?, 'products', ?, ?, ?, ?, NULL, ?, 1, ?, NULL, ?, ?, ?
            )"
        );
        self.rt.block_on(async {
            let mut conn = self.pool.get_conn().await.unwrap();
            conn.exec_drop(close_sql, (at, key_hash.as_slice(), &key_json))
                .await
                .unwrap();
            conn.exec_drop(
                insert_sql,
                (
                    delivery_id,
                    i64::try_from(record_number).unwrap(),
                    run_id,
                    i64::try_from(run_epoch).unwrap(),
                    at,
                    &key_json,
                    at,
                    key_hash.as_slice(),
                    sku,
                    v,
                ),
            )
            .await
            .unwrap();
        });
    }

    fn read_history_rows(
        &self,
        target: &str,
    ) -> Vec<crate::write_modes::row_store_parity::HistoryRow> {
        let sql = format!(
            "SELECT `sku`, `v`, `_goodfetch_deleted`, `_goodfetch_valid_to`
             FROM `{target}`
             ORDER BY `sku`, `v`"
        );
        self.rt.block_on(async {
            let mut conn = self.pool.get_conn().await.unwrap();
            let rows: Vec<(String, i64, i8, Option<String>)> = conn.query(sql).await.unwrap();
            rows.into_iter()
                .map(|(sku, v, deleted, valid_to)| {
                    crate::write_modes::row_store_parity::HistoryRow {
                        sku,
                        v,
                        deleted: deleted != 0,
                        valid_to,
                    }
                })
                .collect()
        })
    }

    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)> {
        let sql = format!("SELECT `sku`, `owner` FROM `{target}` ORDER BY `sku`");
        self.rt.block_on(async {
            let mut conn = self.pool.get_conn().await.unwrap();
            conn.query(sql).await.unwrap()
        })
    }

    fn count_empty_run_deliveries(&self, target: &str) -> u64 {
        self.rt.block_on(async {
            let mut conn = self.pool.get_conn().await.unwrap();
            let exists: Option<i64> = conn
                .exec_first(
                    "SELECT 1 FROM INFORMATION_SCHEMA.TABLES
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = '_goodfetch_deliveries'
                     LIMIT 1",
                    (),
                )
                .await
                .unwrap();
            if exists.is_none() {
                return 0;
            }
            let count: i64 = conn
                .exec_first(
                    "SELECT COUNT(*) FROM `_goodfetch_deliveries` WHERE `target` = ? AND `run_id` = ''",
                    (target,),
                )
                .await
                .unwrap()
                .unwrap_or(0);
            u64::try_from(count).unwrap()
        })
    }
}

/// MariaDB/MySQL row-store parity and DDL-fencing against pinned
/// `mariadb:11-ubi9`: verifies canonical 11-column / 3-metadata-table schema,
/// scoped `history` takeover reopening, concurrent multi-Run `replace` staging
/// isolation plus superseded `finish`, read-only ad-hoc `probe`, 0-Record
/// Run-scoped `probe` fencing, zombie-DDL refusal BEFORE implicit-commit
/// `ALTER TABLE` on BOTH `write` and `finish`, and zero repeated `CREATE TABLE`
/// statements per steady-state batch via `Com_create_table`
/// (ADRs 0026 and 0129; issues #5164 and #5166).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mariadb_row_store_parity_history_replace_probe_and_ddl_fencing() {
    use goodfetch_sink::ProbeOutcome;

    use crate::run_files::commit_at;
    use crate::write_modes::row_store_parity::{
        T1, T2, assert_canonical_sql_schema, copy as run_copy, run_full_row_store_parity,
    };

    let db = MariaDbContainer::start("parity-maria-pass").await;
    let dsn = db.dsn.clone();
    let pool = mysql_async::Pool::new(mysql_async::Opts::from_url(&dsn).unwrap());
    let pool_cleanup = pool.clone();
    let rt = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let backend = MariaDbParityBackend {
            dsn: dsn.clone(),
            rt: rt.clone(),
            pool: pool.clone(),
        };
        run_full_row_store_parity(&backend, "my_parity");

        // 1. Canonical 11 system columns and 3 metadata tables.
        let cols_of = |table: &str| -> Vec<String> {
            rt.block_on(async {
                let mut conn = pool.get_conn().await.unwrap();
                conn.exec(
                    "SELECT COLUMN_NAME
                     FROM INFORMATION_SCHEMA.COLUMNS
                     WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?
                     ORDER BY ORDINAL_POSITION",
                    (table,),
                )
                .await
                .unwrap()
            })
        };
        let history_cols = cols_of("my_parity_history");
        assert_canonical_sql_schema(
            "mariadb",
            &history_cols,
            &cols_of("_goodfetch_deliveries"),
            &cols_of("_goodfetch_delivery_log"),
            &cols_of("_goodfetch_swaps"),
        );
        assert_eq!(
            history_cols.get(11).map(String::as_str),
            Some("_goodfetch_key_hash"),
            "MariaDB/MySQL must place dialect-internal _goodfetch_key_hash strictly as the 12th column: {history_cols:?}"
        );

        let column_types = |table: &str| -> std::collections::BTreeMap<String, String> {
            rt.block_on(async {
                let mut conn = pool.get_conn().await.unwrap();
                let rows: Vec<(String, String)> = conn
                    .exec(
                        "SELECT COLUMN_NAME, DATA_TYPE
                         FROM INFORMATION_SCHEMA.COLUMNS
                         WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?",
                        (table,),
                    )
                    .await
                    .unwrap();
                rows.into_iter()
                    .map(|(k, v)| (k, v.to_ascii_lowercase()))
                    .collect()
            })
        };
        let hist_types = column_types("my_parity_history");
        assert_eq!(
            hist_types.get("_goodfetch_dataset").map(String::as_str),
            Some("longtext")
        );
        assert_eq!(
            hist_types.get("_goodfetch_key").map(String::as_str),
            Some("longtext")
        );
        assert_eq!(
            hist_types.get("_goodfetch_key_hash").map(String::as_str),
            Some("binary")
        );
        let key_hash_col_type: String = rt.block_on(async {
            let mut conn = pool.get_conn().await.unwrap();
            conn.exec_first(
                "SELECT COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS
                 WHERE TABLE_SCHEMA = DATABASE()
                   AND TABLE_NAME = 'my_parity_history'
                   AND COLUMN_NAME = '_goodfetch_key_hash'",
                (),
            )
            .await
            .unwrap()
            .unwrap()
        });
        assert_eq!(key_hash_col_type.to_ascii_lowercase(), "binary(32)");
        let log_types = column_types("_goodfetch_delivery_log");
        assert_eq!(
            log_types.get("dataset").map(String::as_str),
            Some("longtext")
        );

        // Append mode stores NULL in `_goodfetch_key_hash` while keeping it 12th.
        let append_null_hashes: i64 = rt.block_on(async {
            let mut conn = pool.get_conn().await.unwrap();
            conn.query_first(
                "SELECT COUNT(*) FROM `my_parity_probe` WHERE `_goodfetch_key_hash` IS NOT NULL",
            )
            .await
            .unwrap()
            .unwrap()
        });
        assert_eq!(
            append_null_hashes, 0,
            "Append mode must leave _goodfetch_key_hash NULL"
        );

        // 2. Zombie-DDL refusal BEFORE implicit-commit `ALTER TABLE` on `write`
        //    (both ADD COLUMN and MODIFY COLUMN widening).
        let r_write = run_file(&[]);
        commit_at(
            &r_write,
            "products",
            1,
            &[json!({ "sku": "a", "qty": 1 })],
            T1,
        );
        let mut zombie_write = Driver::new(
            "my_ddl_w",
            MySqlSink::new(
                &dsn,
                "ddl_fence_write",
                WriteMode::Append,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-ddl-w", 1),
            vec!["products".to_owned()],
        );
        assert_eq!(zombie_write.deliver(&r_write).unwrap(), Status::Complete);

        let mut taker_write = Driver::new(
            "my_ddl_w",
            MySqlSink::new(
                &dsn,
                "ddl_fence_write",
                WriteMode::Append,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-ddl-w", 2),
            vec!["products".to_owned()],
        );
        assert_eq!(
            taker_write.probe().unwrap(),
            ProbeOutcome::Ready(GuaranteeClass::Fenced)
        );

        // Zombie epoch 1 attempts to write a new column AND widen `qty` to float.
        commit_at(
            &r_write,
            "products",
            2,
            &[json!({ "sku": "b", "qty": 1.5, "zombie_write_col": "leaked" })],
            T2,
        );
        assert_eq!(
            zombie_write.deliver(&r_write).unwrap(),
            Status::Superseded { run_epoch: 2 }
        );
        let write_cols = column_types("ddl_fence_write");
        assert!(
            !write_cols.contains_key("zombie_write_col"),
            "superseded zombie write must not ADD COLUMN via implicit-commit ALTER TABLE"
        );
        assert_eq!(
            write_cols.get("qty").map(String::as_str),
            Some("bigint"),
            "superseded zombie write must not MODIFY COLUMN via implicit-commit ALTER TABLE"
        );

        // 3. Zombie-DDL refusal BEFORE implicit-commit `ALTER TABLE` on `finish`
        //    (when staging diverges from target via new or widened columns).
        let r_fin = run_file(&[]);
        commit_at(
            &r_fin,
            "products",
            1,
            &[json!({ "sku": "a", "qty": 1 })],
            T1,
        );
        let mut zombie_fin = Driver::new(
            "my_ddl_f",
            MySqlSink::new(
                &dsn,
                "ddl_fence_finish",
                WriteMode::Replace,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-ddl-f", 1),
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(zombie_fin.deliver(&r_fin).unwrap(), Status::Complete);

        let mut taker_fin = Driver::new(
            "my_ddl_f",
            MySqlSink::new(
                &dsn,
                "ddl_fence_finish",
                WriteMode::Replace,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-ddl-f", 2),
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(
            taker_fin.probe().unwrap(),
            ProbeOutcome::Ready(GuaranteeClass::Fenced)
        );

        // Simulate a column addition and widening present in staging but not target.
        rt.block_on(async {
            let mut conn = pool.get_conn().await.unwrap();
            conn.query_drop(
                "ALTER TABLE `ddl_fence_finish__goodfetch_staging`
                 ADD COLUMN `zombie_finish_col` BIGINT,
                 MODIFY COLUMN `qty` DOUBLE",
            )
            .await
            .unwrap();
        });

        assert_eq!(zombie_fin.finish(), Status::Superseded { run_epoch: 2 });
        let finish_cols = column_types("ddl_fence_finish");
        assert!(
            !finish_cols.contains_key("zombie_finish_col"),
            "superseded zombie finish must not ADD COLUMN on live target table"
        );
        assert_eq!(
            finish_cols.get("qty").map(String::as_str),
            Some("bigint"),
            "superseded zombie finish must not MODIFY COLUMN on live target table"
        );

        // 4. Zero repeated `CREATE TABLE` per steady-state long-key batch via `Com_create_table`.
        let com_create_table = || -> u64 {
            rt.block_on(async {
                let mut conn = pool.get_conn().await.unwrap();
                let row: Option<(String, String)> = conn
                    .query_first("SHOW GLOBAL STATUS LIKE 'Com_create_table'")
                    .await
                    .unwrap();
                row.expect("Com_create_table status row")
                    .1
                    .parse::<u64>()
                    .unwrap()
            })
        };
        let long_prefix = "steady_".repeat(80); // 560 chars (> 512)
        let r_steady = run_file(&[]);
        commit_at(
            &r_steady,
            "products",
            1,
            &[json!({ "sku": format!("{long_prefix}-warm"), "n": 1 })],
            T1,
        );
        let mut steady = Driver::new(
            "my_steady",
            MySqlSink::new(
                &dsn,
                "steady_create_check",
                WriteMode::Upsert,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-steady", 1),
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(steady.deliver(&r_steady).unwrap(), Status::Complete);
        let before_create_tables = com_create_table();
        for seq in 2_i64..=4 {
            commit_at(
                &r_steady,
                "products",
                seq,
                &[json!({ "sku": format!("{long_prefix}-item-{seq}"), "n": seq })],
                T2,
            );
            assert_eq!(steady.deliver(&r_steady).unwrap(), Status::Complete);
        }
        let after_create_tables = com_create_table();
        assert_eq!(
            after_create_tables, before_create_tables,
            "steady-state long-key MySQL/MariaDB batches must execute 0 CREATE TABLE statements (before={before_create_tables}, after={after_create_tables})"
        );

        // 5. >191-character Dataset names persist without truncation in both
        //    `_goodfetch_delivery_log` and the target table, and probe watermarks
        //    return the exact untruncated Dataset name.
        let long_dataset = format!("dataset_{}", "d".repeat(220));
        assert!(long_dataset.len() > 191);
        let r_long_ds = run_file(&[]);
        commit_at(
            &r_long_ds,
            &long_dataset,
            1,
            &[json!({ "sku": format!("{long_prefix}-ds"), "n": 7 })],
            T1,
        );
        let mut long_ds_drv = Driver::new(
            "my_long_ds",
            MySqlSink::new(
                &dsn,
                "long_dataset_target",
                WriteMode::Upsert,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-long-ds", 1),
            vec![long_dataset.clone()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(long_ds_drv.deliver(&r_long_ds).unwrap(), Status::Complete);
        let (target_ds, log_ds): (String, String) = rt.block_on(async {
            let mut conn = pool.get_conn().await.unwrap();
            let t_ds: String = conn
                .query_first("SELECT `_goodfetch_dataset` FROM `long_dataset_target` LIMIT 1")
                .await
                .unwrap()
                .unwrap();
            let l_ds: String = conn
                .exec_first(
                    "SELECT `dataset` FROM `_goodfetch_delivery_log`
                     WHERE `target` = 'long_dataset_target' AND `run_id` = 'run-long-ds'",
                    (),
                )
                .await
                .unwrap()
                .unwrap();
            (t_ds, l_ds)
        });
        assert_eq!(target_ds, long_dataset);
        assert_eq!(log_ds, long_dataset);
        let probed = {
            use goodfetch_sink::Primitives as _;
            let mut probe_sink = MySqlSink::new(
                &dsn,
                "long_dataset_target",
                WriteMode::Upsert,
                SchemaContract::Evolve,
                false,
            )
            .unwrap();
            probe_sink.probe(&run_copy("run-long-ds", 1)).unwrap()
        };
        assert_eq!(probed.delivered.get(&long_dataset), Some(&1));

        // 6. >512-character `delivery_id` is explicitly rejected with
        //    `FailureKind::RejectedRecords` and isolated as a dead letter
        //    without writing truncated rows into `_goodfetch_delivery_log` or
        //    the target table.
        let huge_dataset = format!("oversized_{}", "x".repeat(510));
        let r_huge_id = run_file(&[]);
        commit_at(
            &r_huge_id,
            &huge_dataset,
            1,
            &[json!({ "sku": "bad-id", "n": 1 })],
            T1,
        );
        let mut huge_id_drv = Driver::new(
            "my_huge_id",
            MySqlSink::new(
                &dsn,
                "huge_delivery_id_target",
                WriteMode::Upsert,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            run_copy("run-huge-id", 1),
            vec![huge_dataset.clone()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(
            huge_id_drv.deliver(&r_huge_id).unwrap(),
            Status::CompleteWithRejections
        );
        let dead = huge_id_drv.drain_side_effects().dead_letters;
        assert_eq!(
            dead.len(),
            1,
            "oversized >512-char delivery_id must isolate as a single dead letter"
        );
        assert_eq!(dead[0].dataset, huge_dataset);
        assert!(
            dead[0].reason.contains("512"),
            "dead-letter reason must explain the 512-char limit: {}",
            dead[0].reason
        );
        let (target_rows, log_rows): (i64, i64) = rt.block_on(async {
            let mut conn = pool.get_conn().await.unwrap();
            let t_cnt: i64 = conn
                .query_first("SELECT COUNT(*) FROM `huge_delivery_id_target`")
                .await
                .unwrap()
                .unwrap();
            let l_cnt: i64 = conn
                .query_first(
                    "SELECT COUNT(*) FROM `_goodfetch_delivery_log`
                     WHERE `target` = 'huge_delivery_id_target'",
                )
                .await
                .unwrap()
                .unwrap();
            (t_cnt, l_cnt)
        });
        assert_eq!(target_rows, 0, "rejected delivery_id must write 0 target rows");
        assert_eq!(log_rows, 0, "rejected delivery_id must write 0 log rows");
    })
    .await
    .unwrap();
    let _ = pool_cleanup.disconnect().await;
}

/// Live check against a real MySQL/MariaDB server (disabled until owner
/// approves a real account; ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real MySQL account (ADRs 0064, 0076)"]
fn live_mysql_sink_check() {
    let dsn = std::env::var("GOODFETCH_LIVE_MYSQL_URL")
        .expect("set GOODFETCH_LIVE_MYSQL_URL when running live MySQL check");
    let sink = MySqlSink::new(
        &dsn,
        "goodfetch_live_check",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver = Driver::new("mysql_live", sink, copy(1), vec!["live_check".to_owned()])
        .with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
}

/// Live check against a real SMTP relay (disabled until owner approves a real
/// account; ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real SMTP account (ADRs 0064, 0076)"]
fn live_smtp_sink_check() {
    let url = std::env::var("GOODFETCH_LIVE_SMTP_URL")
        .expect("set GOODFETCH_LIVE_SMTP_URL when running live SMTP check");
    let resolved = goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers::default(),
        goodfetch_protocol::catalog::Product::Foxhound,
        goodfetch_protocol::catalog::Product::Foxhound,
    )
    .unwrap();
    let endpoint = goodfetch_engine::notification_endpoint::NotificationEndpoint::of(
        &resolved,
        Clock::system(),
        goodfetch_engine::tasks::TaskOwner::root(goodfetch_engine::tasks::BlockingPolicy::Inline)
            .blocking_threads(),
    );
    let sink = SmtpSink::from_url("smtp_live", &url, None, endpoint).unwrap();
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver = Driver::new("smtp_live", sink, copy(1), vec!["live_check".to_owned()])
        .with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::AtLeastOnce));
}
