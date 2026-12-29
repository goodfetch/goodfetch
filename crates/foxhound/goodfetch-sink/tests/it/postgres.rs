//! PostgreSQL and Supabase in-binary Sink conformance tests (ADRs 0026, 0043,
//! 0067 and 0127; issue 1162): runs against the pinned `postgres:17-alpine`
//! container, verifying `append`, `upsert`, `insert_only`, `replace`, and
//! `history` write modes, schema evolution, transactional epoch fencing
//! (`GuaranteeClass::Fenced`) including epoch-1->epoch-2 takeover, `Fault::AnswerLost`
//! retry, `SinkType::Supabase` routing, Unicode byte-for-byte round-trip,
//! non-vacuous Secret canary checks, `map_failure()` translation, and disabled
//! Live checks.
#![expect(
    clippy::disallowed_methods,
    reason = "container test helper spawns podman/docker and polls loopback TCP on the real clock, and live checks read env vars"
)]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::disallowed_types,
        reason = "loopback TCP readiness probe for Postgres container"
    )
)]

#[cfg(target_os = "linux")]
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
#[cfg(target_os = "linux")]
use goodfetch_engine::mask::{Masks, Reach, Redaction};
#[cfg(target_os = "linux")]
use goodfetch_protocol::foxhound::sink::SinkType;
use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
use goodfetch_sink::{Driver, GuaranteeClass, PostgresSink, Status};
#[cfg(target_os = "linux")]
use goodfetch_sink::{FailureKind, PostgresError, Primitives as _, RunCopy, map_postgres_error};
#[cfg(target_os = "linux")]
use goodfetch_test_support::{Canaries, Output, SecretKind};
#[cfg(target_os = "linux")]
use secrecy::SecretString;
#[cfg(target_os = "linux")]
use serde_json::Value;
use serde_json::json;
#[cfg(target_os = "linux")]
use tokio_postgres::NoTls;

#[cfg(target_os = "linux")]
use crate::containers::{ContainerGuard, unicode_value, url_with_credentials};
#[cfg(target_os = "linux")]
use crate::faults::{Fault, Faulty};
#[cfg(target_os = "linux")]
use crate::run_files::{commit, items};
use crate::run_files::{copy, run_file};

const SINK: &str = "pg_sink";

#[cfg(target_os = "linux")]
struct PostgresContainer {
    _guard: ContainerGuard,
    dsn: String,
}

#[cfg(target_os = "linux")]
impl PostgresContainer {
    const IMAGE_FILE: &'static str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../ci/postgres/image.toml"
    ));

    async fn start(password: &str) -> Self {
        let pass_env = format!("POSTGRES_PASSWORD={password}");
        let guard = ContainerGuard::spawn(
            Self::IMAGE_FILE,
            &[
                "-p",
                "127.0.0.1::5432",
                "-e",
                "POSTGRES_USER=goodfetch",
                "-e",
                &pass_env,
                "-e",
                "POSTGRES_DB=goodfetch",
            ],
            &[],
        );
        let port = guard.published_port("5432/tcp");
        let host_port = format!("127.0.0.1:{port}");
        let dsn = url_with_credentials(
            &format!("postgres://{host_port}/goodfetch"),
            "goodfetch",
            password,
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if TcpStream::connect(&host_port).is_ok()
                && tokio_postgres::connect(&dsn, NoTls).await.is_ok()
            {
                return Self { _guard: guard, dsn };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("postgres container did not accept connections at {host_port} within 30s");
    }
}

#[cfg(target_os = "linux")]
async fn connect_pg(dsn: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(dsn, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    client
}

#[cfg(target_os = "linux")]
async fn check_upsert_insert_only_and_schema(dsn: &str, client: &tokio_postgres::Client) -> String {
    let dsn_upsert = dsn.to_owned();
    let unicode = unicode_value();
    let unicode_expected = unicode.clone();
    let debug_str = tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_upsert,
            "products_upsert",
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
                json!({ "sku": "A1", "price": 10, "meta": { "tag": "v1" } }),
                json!({ "sku": "A2", "price": 12.5, "meta": { "tag": "v1" } }),
                json!({ "sku": "A1", "price": 15.0, "meta": { "tag": "v2" } }),
                json!({ "sku": "A3", "price": "free", "uni": unicode }),
            ],
        )]);
        let mut driver = Driver::new(SINK, faulty, copy(1), vec!["products".to_owned()])
            .with_clock(Clock::system())
            .with_batch_records(2)
            .keyed(Some(vec!["sku".to_owned()]));
        assert!(matches!(
            driver.deliver(&records).unwrap(),
            Status::Behind { .. }
        ));
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));

        // InsertOnly keeps the first version on key conflict.
        let io_sink = PostgresSink::new(
            &dsn_upsert,
            "products_insert_only",
            WriteMode::InsertOnly,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let io_records = run_file(&[(
            "products",
            vec![
                json!({ "sku": "I1", "price": 10 }),
                json!({ "sku": "I1", "price": 99 }),
                json!({ "sku": "I2", "price": 20 }),
            ],
        )]);
        let mut io_driver = Driver::new(
            "pg_insert_only",
            io_sink,
            RunCopy {
                run_id: "run-io".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .with_clock(Clock::system())
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(io_driver.deliver(&io_records).unwrap(), Status::Complete);
        debug_str
    })
    .await
    .unwrap();

    let rows = client
        .query(
            "SELECT sku, price, price__v_text, meta, uni FROM products_upsert ORDER BY sku",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(rows.len(), 3, "A1 upserted in place");
    let a1_price: f64 = rows[0].get(1);
    let a1_meta: Value = rows[0].get(3);
    assert!((a1_price - 15.0).abs() < f64::EPSILON);
    assert_eq!(a1_meta, json!({ "tag": "v2" }));
    let a3_variant: String = rows[2].get(2);
    let a3_uni: Value = rows[2].get(4);
    assert_eq!(a3_variant, "free");
    assert_eq!(a3_uni, unicode_expected);

    let io_rows = client
        .query(
            "SELECT sku, price FROM products_insert_only ORDER BY sku",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(io_rows.len(), 2);
    let i1_price: i64 = io_rows[0].get(1);
    let i2_price: i64 = io_rows[1].get(1);
    assert_eq!(i1_price, 10, "insert_only must preserve first value");
    assert_eq!(i2_price, 20);
    debug_str
}

#[cfg(target_os = "linux")]
async fn check_history(dsn: &str, client: &tokio_postgres::Client) {
    let dsn_hist = dsn.to_owned();
    tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_hist,
            "products_history",
            WriteMode::History,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let records = run_file(&[("products", vec![json!({ "sku": "H1", "price": 10 })])]);
        let mut driver = Driver::new(
            "pg_history",
            sink,
            RunCopy {
                run_id: "run-history".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .with_clock(Clock::system())
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);

        commit(
            &records,
            "products",
            2,
            &[json!({ "sku": "H1", "price": 20 })],
        );
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    })
    .await
    .unwrap();

    let hist_rows = client
        .query(
            "SELECT price, _goodfetch_valid_from, _goodfetch_valid_to
             FROM products_history ORDER BY _goodfetch_record_number",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(hist_rows.len(), 2);
    let v1_to: Option<String> = hist_rows[0].get(2);
    let v2_to: Option<String> = hist_rows[1].get(2);
    assert!(v1_to.is_some(), "v1 must be closed");
    assert!(v2_to.is_none(), "v2 must be current");
}

#[cfg(target_os = "linux")]
async fn check_replace_and_fencing(
    dsn: &str,
    client: &tokio_postgres::Client,
    masks: Masks,
) -> String {
    let dsn_rep = dsn.to_owned();
    tokio::task::spawn_blocking(move || {
        // Epoch 1 delivers first, then Epoch 2 takes over cleanly, then zombie Epoch 1 is fenced.
        let sink_e1 = PostgresSink::new(
            &dsn_rep,
            "products_replace",
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let records_e1 = run_file(&[("products", items("old-", 2))]);
        let mut driver_e1 = Driver::new(
            "pg_replace",
            sink_e1,
            RunCopy {
                run_id: "run-replace".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        )
        .with_clock(Clock::system())
        .with_masks(masks.clone())
        .keyed(Some(vec!["item".to_owned()]));
        assert_eq!(driver_e1.deliver(&records_e1).unwrap(), Status::Complete);
        assert_eq!(driver_e1.delivered_count(), 0);
        assert_eq!(driver_e1.finish(), Status::Complete);
        assert_eq!(driver_e1.delivered_count(), 2);

        // Epoch 2 takes over the same (target, run_id) and replaces table contents.
        let sink_e2 = PostgresSink::new(
            &dsn_rep,
            "products_replace",
            WriteMode::Replace,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let records_e2 = run_file(&[("products", items("r", 3))]);
        let mut driver_e2 = Driver::new(
            "pg_replace",
            sink_e2,
            RunCopy {
                run_id: "run-replace".into(),
                run_epoch: 2,
            },
            vec!["products".to_owned()],
        )
        .with_clock(Clock::system())
        .with_masks(masks)
        .keyed(Some(vec!["item".to_owned()]));
        assert_eq!(driver_e2.deliver(&records_e2).unwrap(), Status::Complete);
        assert_eq!(driver_e2.delivered_count(), 0);
        assert_eq!(driver_e2.finish(), Status::Complete);
        assert_eq!(driver_e2.delivered_count(), 3);

        // Zombie Epoch 1 is fenced out.
        let zombie = PostgresSink::new(
            &dsn_rep,
            "products_replace",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let mut z_driver = Driver::new(
            "pg_replace",
            zombie,
            RunCopy {
                run_id: "run-replace".into(),
                run_epoch: 1,
            },
            vec!["products".to_owned()],
        );
        assert_eq!(
            z_driver.deliver(&records_e2).unwrap(),
            Status::Superseded { run_epoch: 2 }
        );
    })
    .await
    .unwrap();

    let rep_rows = client
        .query("SELECT item FROM products_replace ORDER BY item", &[])
        .await
        .unwrap();
    let rep_items: Vec<String> = rep_rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(rep_items, vec!["r1", "r2", "r3"]);
    rep_items.join("\n")
}

/// PostgreSQL & Supabase conformance against pinned `postgres:17-alpine`:
/// verifies `GuaranteeClass::Fenced`, native `ON CONFLICT` upsert and
/// `insert_only`, `history` versioning, `replace` atomic swap, schema
/// evolution (widening + variant column + JSONB), epoch-1->epoch-2 takeover
/// and zombie fencing, `Fault::AnswerLost` retry, `SinkType::Supabase`
/// routing, Unicode byte-for-byte round-trip, and non-vacuous Secret canary
/// redaction.
///
/// Covers: sink:postgres, sink:supabase
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_and_supabase_conformance_against_postgres_container() {
    let mut canaries = Canaries::new(1162);
    let pg_pass = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let pg = PostgresContainer::start(&pg_pass).await;
    let client = connect_pg(&pg.dsn).await;

    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    run_mask.join(
        "pg_password",
        &SecretString::from(pg_pass.clone()),
        Reach::Value,
    );

    let debug_str = check_upsert_insert_only_and_schema(&pg.dsn, &client).await;
    check_history(&pg.dsn, &client).await;
    let joined_rows = check_replace_and_fencing(&pg.dsn, &client, masks.clone()).await;

    // Verify SinkType::Supabase is a distinct protocol Sink type backed by PostgresSink.
    assert_ne!(SinkType::Supabase, SinkType::Postgres);
    let dsn_supa = pg.dsn.clone();
    tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_supa,
            "supabase_items",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let records = run_file(&[("items", vec![json!({ "id": "sb-1" })])]);
        let mut driver = Driver::new("supabase_sink", sink, copy(1), vec!["items".to_owned()])
            .with_clock(Clock::system())
            .with_masks(masks);
        assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
        assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
    })
    .await
    .unwrap();

    // Error translation (ADR 0127): auth & permanent & rejected.
    let bad_dsn = {
        let mut u = url::Url::parse(&pg.dsn).unwrap();
        u.set_password(Some("wrongpass")).unwrap();
        u.to_string()
    };
    let auth_err = tokio::task::spawn_blocking(move || {
        let mut bad = PostgresSink::new(
            &bad_dsn,
            "products_upsert",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let err = bad.probe(&RunCopy {
            run_id: "r".into(),
            run_epoch: 1,
        });
        bad.map_failure(err.unwrap_err())
    })
    .await
    .unwrap();
    assert_eq!(auth_err.kind(), FailureKind::Auth);
    assert_eq!(
        map_postgres_error(PostgresError::RejectedRecord("bad".into())).kind(),
        FailureKind::RejectedRecords
    );
    assert_eq!(
        map_postgres_error(PostgresError::Config("empty".into())).kind(),
        FailureKind::Permanent
    );

    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "pg_rows",
                    bytes: joined_rows.as_bytes(),
                },
                Output::Bytes {
                    name: "pg_debug",
                    bytes: debug_str.as_bytes(),
                },
                Output::Bytes {
                    name: "pg_auth_err",
                    bytes: format!("{auth_err:?}").as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into PostgreSQL output, Debug, or error"
    );
}

/// Counts PostgreSQL wire-protocol frontend statement executions (`Execute` `'E'`
/// or simple `Query` `'Q'`) flowing through a loopback TCP proxy so tests
/// prove SQL round-trip bounds independently of in-process counters.
#[cfg(target_os = "linux")]
struct CountingPgProxy {
    local_port: u16,
    statements: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _task: tokio::task::JoinHandle<()>,
}

#[cfg(target_os = "linux")]
impl CountingPgProxy {
    async fn start(upstream_addr: String) -> Self {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = listener.local_addr().unwrap().port();
        let statements = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&statements);
        let task = tokio::spawn(async move {
            while let Ok((client_stream, _)) = listener.accept().await {
                let upstream_addr = upstream_addr.clone();
                let counter = std::sync::Arc::clone(&counter);
                tokio::spawn(async move {
                    let Ok(server_stream) = tokio::net::TcpStream::connect(&upstream_addr).await
                    else {
                        return;
                    };
                    let (mut c_read, mut c_write) = client_stream.into_split();
                    let (mut s_read, mut s_write) = server_stream.into_split();
                    let s2c = tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut s_read, &mut c_write).await;
                    });
                    let mut buf = Vec::new();
                    let mut tmp = [0_u8; 8192];
                    let mut startup_done = false;
                    while let Ok(n) = c_read.read(&mut tmp).await {
                        if n == 0 {
                            break;
                        }
                        if s_write.write_all(&tmp[..n]).await.is_err() {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        loop {
                            if startup_done {
                                if buf.len() < 5 {
                                    break;
                                }
                                let tag = buf[0];
                                let len =
                                    u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
                                if buf.len() < 1 + len {
                                    break;
                                }
                                // Count every Extended Query Execute ('E') or Simple Query ('Q'),
                                // excluding transaction framing (BEGIN / START TRANSACTION / COMMIT / ROLLBACK).
                                if tag == b'E' {
                                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                } else if tag == b'Q' {
                                    let body = std::str::from_utf8(&buf[5..=len])
                                        .unwrap_or("")
                                        .trim_end_matches('\0')
                                        .trim()
                                        .to_ascii_uppercase();
                                    if !matches!(
                                        body.as_str(),
                                        "BEGIN" | "START TRANSACTION" | "COMMIT" | "ROLLBACK"
                                    ) {
                                        counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                                    }
                                }
                                buf.drain(..=len);
                            } else {
                                if buf.len() < 4 {
                                    break;
                                }
                                let len =
                                    u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
                                if buf.len() < len {
                                    break;
                                }
                                // SSLRequest is 8 bytes (code 80877103); StartupMessage follows.
                                let is_ssl_req = len == 8
                                    && u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]])
                                        == 80_877_103;
                                buf.drain(..len);
                                if !is_ssl_req {
                                    startup_done = true;
                                }
                            }
                        }
                    }
                    s2c.abort();
                });
            }
        });
        Self {
            local_port,
            statements,
            _task: task,
        }
    }

    fn reset(&self) {
        self.statements
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    fn count(&self) -> usize {
        self.statements.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(target_os = "linux")]
async fn check_duplicate_key_upsert_batch(proxied_dsn: &str, direct_dsn: &str) {
    let dsn_dup = proxied_dsn.to_owned();
    tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_dup,
            "upsert_dup_keys",
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let db = run_file(&[(
            "items",
            vec![
                json!({ "sku": "DUP1", "price": 10, "note": "first" }),
                json!({ "sku": "UNIQUE", "price": 5, "note": "only" }),
                json!({ "sku": "DUP1", "price": 20, "note": "second" }),
                json!({ "sku": "DUP2", "price": 100, "note": "a" }),
                json!({ "sku": "DUP1", "price": 30, "note": "last-wins" }),
                json!({ "sku": "DUP2", "price": 200, "note": "b-wins" }),
            ],
        )]);
        let mut driver = Driver::new("pg_dup", sink, copy(1), vec!["items".to_owned()])
            .with_clock(Clock::system())
            .with_batch_records(256)
            .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    })
    .await
    .unwrap();

    let client = connect_pg(direct_dsn).await;
    let rows = client
        .query(
            "SELECT sku, price, note FROM upsert_dup_keys ORDER BY sku",
            &[],
        )
        .await
        .unwrap();
    let actual: Vec<(String, i64, String)> = rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        actual,
        vec![
            ("DUP1".to_owned(), 30, "last-wins".to_owned()),
            ("DUP2".to_owned(), 200, "b-wins".to_owned()),
            ("UNIQUE".to_owned(), 5, "only".to_owned()),
        ]
    );
    let total_count: i64 = client
        .query_one("SELECT COUNT(*) FROM batched_round_trips", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(total_count, 102);
}

#[cfg(target_os = "linux")]
async fn check_sparse_column_upsert_invariance(proxied_dsn: &str, direct_dsn: &str) {
    let dsn_sparse = proxied_dsn.to_owned();
    tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_sparse,
            "upsert_sparse_cols",
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let db = run_file(&[(
            "items",
            vec![
                json!({ "sku": "K1", "price": 10, "note": "old1" }),
                json!({ "sku": "K2", "price": 10, "note": "old2" }),
            ],
        )]);
        let mut driver = Driver::new("pg_sparse", sink, copy(1), vec!["items".to_owned()])
            .with_clock(Clock::system())
            .with_batch_records(256)
            .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);

        // Deliver K1 omitting `note` alone in a 1-record batch.
        commit(&db, "items", 3, &[json!({ "sku": "K1", "price": 20 })]);
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);

        // Deliver K2 omitting `note` alongside K3 carrying `note` in a 2-record batch.
        commit(
            &db,
            "items",
            4,
            &[
                json!({ "sku": "K2", "price": 20 }),
                json!({ "sku": "K3", "price": 30, "note": "present" }),
            ],
        );
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
    })
    .await
    .unwrap();

    let client = connect_pg(direct_dsn).await;
    let rows = client
        .query(
            "SELECT sku, price, note FROM upsert_sparse_cols ORDER BY sku",
            &[],
        )
        .await
        .unwrap();
    let actual: Vec<(String, i64, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(
        actual,
        vec![
            ("K1".to_owned(), 20, None),
            ("K2".to_owned(), 20, None),
            ("K3".to_owned(), 30, Some("present".to_owned())),
        ],
        "Upsert omitting an optional field must be batch-boundary-invariant (K1 alone == K2 alongside K3)"
    );
}

/// PostgreSQL & Supabase batched writes execute in `<= 3` SQL round trips per
/// batch regardless of batch size (batch size 100 == batch size 1), and
/// `WriteMode::Upsert` deduplicates intra-batch duplicate conflict keys
/// (last-write-wins) with zero PostgreSQL `ERROR 21000` (spec #4663 / #4703).
///
/// Covers: sink:postgres, sink:supabase
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_batched_writes_bounded_round_trips_and_upsert_dedup() {
    let pg = PostgresContainer::start("batch-test-pass").await;
    let parsed = url::Url::parse(&pg.dsn).unwrap();
    let upstream = format!(
        "{}:{}",
        parsed.host_str().unwrap(),
        parsed.port().unwrap_or(5432)
    );
    let proxy = CountingPgProxy::start(upstream).await;
    let mut proxied_url = parsed.clone();
    proxied_url.set_port(Some(proxy.local_port)).unwrap();
    let proxied_dsn = proxied_url.to_string();

    // 1. Verify batch size 1 and batch size 100 execute the exact same `<= 3`
    // SQL statements per batch in steady state (after table/schema init).
    let proxy_counter = std::sync::Arc::clone(&proxy.statements);
    let dsn_rt = proxied_dsn.clone();
    let (rt_1, rt_100) = tokio::task::spawn_blocking(move || {
        let sink = PostgresSink::new(
            &dsn_rt,
            "batched_round_trips",
            WriteMode::Append,
            SchemaContract::Evolve,
            false,
        )
        .unwrap();
        let db = run_file(&[("items", vec![json!({ "sku": "warm", "qty": 0 })])]);
        let mut driver = Driver::new(SINK, sink, copy(1), vec!["items".to_owned()])
            .with_clock(Clock::system())
            .with_batch_records(256);
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);

        commit(&db, "items", 2, &[json!({ "sku": "one", "qty": 1 })]);
        proxy_counter.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
        let rt_1 = proxy_counter.load(std::sync::atomic::Ordering::SeqCst);

        let hundred: Vec<Value> = (1..=100)
            .map(|n| json!({ "sku": format!("item-{n}"), "qty": n }))
            .collect();
        commit(&db, "items", 3, &hundred);
        proxy_counter.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(driver.deliver(&db).unwrap(), Status::Complete);
        let rt_100 = proxy_counter.load(std::sync::atomic::Ordering::SeqCst);
        let sink_rt_100 = driver.into_sink().last_batch_round_trips();
        assert_eq!(sink_rt_100, rt_1 as u64);
        (rt_1, rt_100)
    })
    .await
    .unwrap();

    assert!(
        rt_1 <= 3,
        "batch size 1 must execute <= 3 SQL round trips, got {rt_1}"
    );
    assert!(
        rt_100 <= 3,
        "batch size 100 must execute <= 3 SQL round trips, got {rt_100}"
    );
    assert_eq!(
        rt_100, rt_1,
        "batch size 100 ({rt_100}) must match batch size 1 ({rt_1}) SQL round trips"
    );

    // 2. Single-batch WriteMode::Upsert with duplicate conflict keys must not
    // fail with PostgreSQL ERROR 21000 and must persist exact last-write-wins.
    proxy.reset();
    check_duplicate_key_upsert_batch(&proxied_dsn, &pg.dsn).await;
    assert!(proxy.count() > 0);

    // 3. Sparse optional columns on WriteMode::Upsert must produce identical
    // full-row semantics whether delivered alone or alongside a record carrying
    // the optional column (spec #4663 / F2).
    check_sparse_column_upsert_invariance(&proxied_dsn, &pg.dsn).await;
}

#[cfg(target_os = "linux")]
struct PostgresParityBackend {
    dsn: String,
    rt: tokio::runtime::Handle,
    client: tokio_postgres::Client,
}

#[cfg(target_os = "linux")]
impl crate::write_modes::row_store_parity::RowStoreParityBackend for PostgresParityBackend {
    type Sink = PostgresSink;

    fn expected_class(&self) -> GuaranteeClass {
        GuaranteeClass::Fenced
    }

    fn open_sink(&self, target: &str, mode: WriteMode, _key: Option<Vec<String>>) -> Self::Sink {
        PostgresSink::new(&self.dsn, target, mode, SchemaContract::Evolve, false).unwrap()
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
        let sql = format!(
            "INSERT INTO \"{target}\" (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                $1, 'products', 1, $2, 1, $3, NULL, $4, FALSE, $3, $5, $6, $7
            )"
        );
        self.rt.block_on(async {
            self.client
                .execute(
                    &sql,
                    &[
                        &delivery_id,
                        &run_id,
                        &valid_from,
                        &key_json,
                        &valid_to,
                        &sku,
                        &v,
                    ],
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
        let rec_i64 = i64::try_from(record_number).unwrap();
        let epoch_i64 = i64::try_from(run_epoch).unwrap();
        let close_sql = format!(
            "UPDATE \"{target}\" SET _goodfetch_valid_to = $1
             WHERE _goodfetch_dataset = 'products' AND _goodfetch_key = $2 AND _goodfetch_valid_to IS NULL"
        );
        let insert_sql = format!(
            "INSERT INTO \"{target}\" (
                _goodfetch_delivery_id, _goodfetch_dataset, _goodfetch_record_number,
                _goodfetch_run_id, _goodfetch_run_epoch, _goodfetch_committed_at,
                _goodfetch_meta, _goodfetch_key, _goodfetch_deleted,
                _goodfetch_valid_from, _goodfetch_valid_to, sku, v
            ) VALUES (
                $1, 'products', $2, $3, $4, $5, NULL, $6, TRUE, $5, NULL, $7, $8
            )"
        );
        self.rt.block_on(async {
            self.client
                .execute(&close_sql, &[&at, &key_json])
                .await
                .unwrap();
            self.client
                .execute(
                    &insert_sql,
                    &[
                        &delivery_id,
                        &rec_i64,
                        &run_id,
                        &epoch_i64,
                        &at,
                        &key_json,
                        &sku,
                        &v,
                    ],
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
            "SELECT sku, v, _goodfetch_deleted, _goodfetch_valid_to
             FROM \"{target}\"
             ORDER BY sku, v"
        );
        self.rt.block_on(async {
            self.client
                .query(&sql, &[])
                .await
                .unwrap()
                .into_iter()
                .map(|r| crate::write_modes::row_store_parity::HistoryRow {
                    sku: r.get(0),
                    v: r.get(1),
                    deleted: r.get(2),
                    valid_to: r.get(3),
                })
                .collect()
        })
    }

    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)> {
        let sql = format!("SELECT sku, owner FROM \"{target}\" ORDER BY sku");
        self.rt.block_on(async {
            self.client
                .query(&sql, &[])
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect()
        })
    }

    fn count_empty_run_deliveries(&self, target: &str) -> u64 {
        self.rt.block_on(async {
            let exists: bool = self
                .client
                .query_one(
                    "SELECT EXISTS (
                        SELECT 1 FROM information_schema.tables
                        WHERE table_schema = current_schema() AND table_name = '_goodfetch_deliveries'
                    )",
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            if !exists {
                return 0;
            }
            let count: i64 = self
                .client
                .query_one(
                    "SELECT COUNT(*) FROM _goodfetch_deliveries WHERE target = $1 AND run_id = ''",
                    &[&target],
                )
                .await
                .unwrap()
                .get(0);
            u64::try_from(count).unwrap()
        })
    }
}

/// PostgreSQL row-store parity against pinned `postgres:17-alpine`: verifies
/// canonical 11-column / 3-metadata-table schema, scoped `history` takeover
/// reopening (prior Run, untouched keys, concurrent rewrites, open tombstones),
/// concurrent multi-Run `replace` staging isolation plus superseded `finish`,
/// strictly read-only ad-hoc `probe`, and 0-Record Run-scoped `probe` fencing
/// (ADRs 0026 and 0129; issues #5164 and #5166).
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_row_store_parity_history_replace_and_probe_fencing() {
    use crate::write_modes::row_store_parity::{
        RowStoreParityBackend as _, assert_canonical_sql_schema, run_full_row_store_parity,
    };

    let pg = PostgresContainer::start("parity-pg-pass").await;
    let client = connect_pg(&pg.dsn).await;
    let dsn = pg.dsn.clone();
    let rt = tokio::runtime::Handle::current();

    tokio::task::spawn_blocking(move || {
        let backend = PostgresParityBackend { dsn, rt, client };
        run_full_row_store_parity(&backend, "pg_parity");

        // Verify PostgreSQL canonical 11 system columns and 3 metadata tables.
        let cols_of = |table: &str| -> Vec<String> {
            backend.rt.block_on(async {
                backend
                    .client
                    .query(
                        "SELECT column_name
                         FROM information_schema.columns
                         WHERE table_schema = current_schema() AND table_name = $1
                         ORDER BY ordinal_position",
                        &[&table],
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|r| r.get(0))
                    .collect()
            })
        };
        let pg_history_cols = cols_of("pg_parity_history");
        assert_canonical_sql_schema(
            "postgres",
            &pg_history_cols,
            &cols_of("_goodfetch_deliveries"),
            &cols_of("_goodfetch_delivery_log"),
            &cols_of("_goodfetch_swaps"),
        );
        assert!(
            !pg_history_cols.iter().any(|c| c == "_goodfetch_key_hash"),
            "PostgreSQL must retain 11-column schema without dialect-internal _goodfetch_key_hash"
        );

        // Verify PostgreSQL B-tree index limit (SQLSTATE 54000 / PROGRAM_LIMIT_EXCEEDED)
        // isolates oversized indexed keys immediately into dead letters while
        // delivering healthy siblings cleanly.
        let mut incompressible = String::with_capacity(4096);
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..512 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let _ = std::fmt::Write::write_fmt(&mut incompressible, format_args!("{state:016x}"));
        }
        let r_limit = run_file(&[]);
        crate::run_files::commit_at(
            &r_limit,
            "products",
            1,
            &[
                json!({ "sku": "ok-before", "owner": "good" }),
                json!({ "sku": incompressible, "owner": "oversized" }),
                json!({ "sku": "ok-after", "owner": "good" }),
            ],
            crate::write_modes::row_store_parity::T1,
        );
        let mut drv_limit = Driver::new(
            "pg_limit",
            PostgresSink::new(
                &backend.dsn,
                "pg_btree_limit",
                WriteMode::Upsert,
                SchemaContract::Evolve,
                false,
            )
            .unwrap(),
            crate::write_modes::row_store_parity::copy("run-pg-54000", 1),
            vec!["products".to_owned()],
        )
        .keyed(Some(vec!["sku".to_owned()]));
        assert_eq!(
            drv_limit.deliver(&r_limit).unwrap(),
            Status::CompleteWithRejections
        );
        let dead = drv_limit.drain_side_effects().dead_letters;
        assert_eq!(
            dead.len(),
            1,
            "SQLSTATE 54000 key exceeding B-tree tuple limit must isolate as 1 dead letter"
        );
        assert_eq!(dead[0].number, 2);
        assert_eq!(
            backend.read_replace_rows("pg_btree_limit"),
            vec![
                ("ok-after".into(), "good".into()),
                ("ok-before".into(), "good".into()),
            ]
        );
    })
    .await
    .unwrap();
}

/// Live check against a real PostgreSQL instance (disabled until owner approves;
/// ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real PostgreSQL account (ADRs 0064, 0076)"]
fn live_postgres_sink_check() {
    let dsn = std::env::var("GOODFETCH_LIVE_POSTGRES_URL")
        .expect("set GOODFETCH_LIVE_POSTGRES_URL when running live Postgres check");
    let sink = PostgresSink::new(
        &dsn,
        "goodfetch_live_check",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver =
        Driver::new(SINK, sink, copy(1), vec!["live_check".to_owned()]).with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
}

/// Live check against a real Supabase project (disabled until owner approves;
/// ADRs 0064 and 0076).
#[test]
#[ignore = "live check: disabled until owner approves real Supabase account (ADRs 0064, 0076)"]
fn live_supabase_sink_check() {
    let dsn = std::env::var("GOODFETCH_LIVE_SUPABASE_URL")
        .expect("set GOODFETCH_LIVE_SUPABASE_URL when running live Supabase check");
    let sink = PostgresSink::new(
        &dsn,
        "goodfetch_live_check",
        WriteMode::Append,
        SchemaContract::Evolve,
        false,
    )
    .unwrap();
    let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
    let mut driver = Driver::new(
        "supabase_sink",
        sink,
        copy(1),
        vec!["live_check".to_owned()],
    )
    .with_clock(Clock::system());
    assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
    assert_eq!(driver.class(), Some(GuaranteeClass::Fenced));
}

#[cfg(target_os = "linux")]
struct MongoContainer {
    _guard: ContainerGuard,
    uri: String,
    host_port: String,
}

#[cfg(target_os = "linux")]
impl MongoContainer {
    const IMAGE_FILE: &'static str = include_str!("mongodb-image.toml");

    async fn start(password: &str) -> Self {
        let pass_env = format!("MONGO_INITDB_ROOT_PASSWORD={password}");
        let guard = ContainerGuard::spawn(
            Self::IMAGE_FILE,
            &[
                "-p",
                "127.0.0.1::27017",
                "-e",
                "MONGO_INITDB_ROOT_USERNAME=goodfetch",
                "-e",
                &pass_env,
            ],
            &[],
        );
        let port = guard.published_port("27017/tcp");
        let host_port = format!("127.0.0.1:{port}");
        let uri = url_with_credentials(
            &format!("mongodb://{host_port}/goodfetch?authSource=admin"),
            "goodfetch",
            password,
        );

        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if TcpStream::connect(&host_port).is_ok()
                && let Ok(client) = mongodb::Client::with_uri_str(&uri).await
                && client
                    .database("goodfetch")
                    .run_command(mongodb::bson::doc! { "ping": 1 })
                    .await
                    .is_ok()
            {
                return Self {
                    _guard: guard,
                    uri,
                    host_port,
                };
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        panic!("mongo container did not accept connections at {host_port} within 30s");
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct MongoSinkHarness {
    owner: std::sync::Arc<goodfetch_engine::tasks::TaskOwner>,
    cached: goodfetch_sink::CachedSinkProcess,
    uri: String,
    masks: Masks,
}

#[cfg(target_os = "linux")]
impl MongoSinkHarness {
    async fn start(
        &self,
        name: &str,
        target: &str,
        mode: WriteMode,
        key: Option<Vec<String>>,
    ) -> goodfetch_sink::SinkProcessSink {
        self.start_with_uri(&self.uri, name, target, mode, key)
            .await
    }

    async fn start_with_uri(
        &self,
        uri: &str,
        name: &str,
        target: &str,
        mode: WriteMode,
        key: Option<Vec<String>>,
    ) -> goodfetch_sink::SinkProcessSink {
        goodfetch_sink::SinkProcessSink::start_async(
            &self.owner,
            goodfetch_sink::SinkProcessLaunch {
                name: name.to_owned(),
                binary: self.cached.clone(),
                destination: SecretString::from(uri.to_owned()),
                target: target.to_owned(),
                database: Some("goodfetch".to_owned()),
                mode,
                key,
                clock: Clock::system(),
                write_timeout: Duration::from_secs(30),
                layer: goodfetch_protocol::settings::SettingsLayer::Run,
                masks: self.masks.clone(),
                accounts: None,
                lease: None,
            },
        )
        .await
        .unwrap()
    }
}

#[cfg(target_os = "linux")]
async fn verify_mongo_append(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let sink = harness
        .start("mongo_append", "products_append", WriteMode::Append, None)
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let faulty = Faulty::new(sink, Fault::AnswerLost(1));
            let records = run_file(&[(
                "products",
                vec![
                    json!({ "sku": "AP1", "price": 1 }),
                    json!({ "sku": "AP2", "price": 2 }),
                    json!({ "sku": "AP3", "price": 3 }),
                ],
            )]);
            let mut driver = Driver::new(
                "mongo_append",
                faulty,
                RunCopy {
                    run_id: "run-mongo-append".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_batch_records(2)
            .with_masks(masks);
            assert!(matches!(
                driver.deliver(&records).unwrap(),
                Status::Behind { .. }
            ));
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            assert_eq!(driver.class(), Some(GuaranteeClass::RecordFenced));
        })
        .await;

    let docs: Vec<Document> = db
        .collection::<Document>("products_append")
        .find(doc! {})
        .sort(doc! { "sku": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        docs.len(),
        3,
        "Append with Fault::AnswerLost(1) retry must deliver 3 docs without duplicates: {docs:?}"
    );
    assert_eq!(docs[0].get_str("sku").unwrap(), "AP1");
    assert_eq!(docs[0].get_i64("price").unwrap(), 1);
    assert_eq!(docs[1].get_str("sku").unwrap(), "AP2");
    assert_eq!(docs[1].get_i64("price").unwrap(), 2);
    assert_eq!(docs[2].get_str("sku").unwrap(), "AP3");
    assert_eq!(docs[2].get_i64("price").unwrap(), 3);
}

#[cfg(target_os = "linux")]
async fn verify_mongo_upsert(
    harness: &MongoSinkHarness,
    db: &mongodb::Database,
    unicode_expected: &serde_json::Value,
) -> String {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let sink = harness
        .start(
            "mongo_upsert",
            "products_upsert",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    let unicode = unicode_expected.clone();
    let debug_str = harness
        .owner
        .blocking(move || {
            let debug_str = format!("{sink:?}");
            let faulty = Faulty::new(sink, Fault::AnswerLost(1));
            let records = run_file(&[(
                "products",
                vec![
                    json!({ "sku": "A1", "price": 10, "meta": { "tag": "v1" } }),
                    json!({ "sku": "A2", "price": 12.5, "meta": { "tag": "v1" } }),
                    json!({ "sku": "A1", "price": 15.0, "meta": { "tag": "v2" } }),
                    json!({ "sku": "A3", "price": "free", "uni": unicode }),
                ],
            )]);
            let mut driver =
                Driver::new("mongo_upsert", faulty, copy(1), vec!["products".to_owned()])
                    .with_clock(Clock::system())
                    .with_batch_records(2)
                    .with_masks(masks)
                    .keyed(Some(vec!["sku".to_owned()]));
            assert!(matches!(
                driver.deliver(&records).unwrap(),
                Status::Behind { .. }
            ));
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            assert_eq!(driver.class(), Some(GuaranteeClass::RecordFenced));
            debug_str
        })
        .await;

    let upsert_docs: Vec<Document> = db
        .collection::<Document>("products_upsert")
        .find(doc! {})
        .sort(doc! { "sku": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        upsert_docs.len(),
        3,
        "A1 upserted in place: {upsert_docs:?}"
    );
    assert_eq!(upsert_docs[0].get_str("sku").unwrap(), "A1");
    assert!((upsert_docs[0].get_f64("price").unwrap() - 15.0).abs() < f64::EPSILON);
    assert_eq!(
        upsert_docs[0]
            .get_document("meta")
            .unwrap()
            .get_str("tag")
            .unwrap(),
        "v2"
    );
    assert_eq!(upsert_docs[2].get_str("sku").unwrap(), "A3");
    let stored_uni_doc = upsert_docs[2].get_document("uni").unwrap();
    for (field, expected_val) in unicode_expected.as_object().unwrap() {
        let actual = stored_uni_doc.get_str(field).unwrap();
        let expected = expected_val.as_str().unwrap();
        assert_eq!(
            actual.as_bytes(),
            expected.as_bytes(),
            "Unicode field `{field}` must round-trip byte-for-byte"
        );
    }
    debug_str
}

#[cfg(target_os = "linux")]
async fn verify_mongo_insert_only(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let io_sink = harness
        .start(
            "mongo_insert_only",
            "products_insert_only",
            WriteMode::InsertOnly,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            // InsertOnly preserves the first document for a duplicate key.
            let io_records = run_file(&[(
                "products",
                vec![
                    json!({ "sku": "I1", "price": 10 }),
                    json!({ "sku": "I1", "price": 99 }),
                    json!({ "sku": "I2", "price": 20 }),
                ],
            )]);
            let mut io_driver = Driver::new(
                "mongo_insert_only",
                io_sink,
                RunCopy {
                    run_id: "run-mongo-io".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(io_driver.deliver(&io_records).unwrap(), Status::Complete);
        })
        .await;

    let io_docs: Vec<Document> = db
        .collection::<Document>("products_insert_only")
        .find(doc! {})
        .sort(doc! { "sku": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(io_docs.len(), 2);
    assert_eq!(io_docs[0].get_i64("price").unwrap(), 10);
    assert_eq!(io_docs[1].get_i64("price").unwrap(), 20);
}

#[cfg(target_os = "linux")]
async fn verify_mongo_history(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let hist_sink = harness
        .start(
            "mongo_history",
            "products_history",
            WriteMode::History,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let hist_records = run_file(&[("products", vec![json!({ "sku": "H1", "price": 10 })])]);
            let mut hist_driver = Driver::new(
                "mongo_history",
                hist_sink,
                RunCopy {
                    run_id: "run-mongo-history".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(
                hist_driver.deliver(&hist_records).unwrap(),
                Status::Complete
            );
            commit(
                &hist_records,
                "products",
                2,
                &[json!({ "sku": "H1", "price": 20 })],
            );
            assert_eq!(
                hist_driver.deliver(&hist_records).unwrap(),
                Status::Complete
            );
        })
        .await;

    let hist_docs: Vec<Document> = db
        .collection::<Document>("products_history")
        .find(doc! {})
        .sort(doc! { "_goodfetch_record_number": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(hist_docs.len(), 2);
    assert!(hist_docs[0].get_str("_goodfetch_valid_to").is_ok());
    assert!(matches!(
        hist_docs[1].get("_goodfetch_valid_to"),
        Some(mongodb::bson::Bson::Null)
    ));

    verify_mongo_history_fencing(harness, db).await;
}

#[cfg(target_os = "linux")]
async fn verify_mongo_history_fencing(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::Document;
    let index_names: Vec<String> = db
        .collection::<Document>("products_history")
        .list_indexes()
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|idx| idx.options.and_then(|o| o.name))
        .collect();
    assert!(
        index_names
            .iter()
            .any(|n| n == "goodfetch_history_open_unique"),
        "History must create partial unique open index: {index_names:?}"
    );

    // Epoch-2 takeover followed by stale epoch-1 write refuses without duplicating open version.
    let h_e1 = harness
        .start(
            "mongo_history",
            "products_history",
            WriteMode::History,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let h_e2 = harness
        .start(
            "mongo_history",
            "products_history",
            WriteMode::History,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let h_zombie = harness
        .start(
            "mongo_history",
            "products_history",
            WriteMode::History,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec_e1 = run_file(&[("products", vec![json!({ "sku": "HF1", "price": 10 })])]);
            let mut d1 = Driver::new(
                "mongo_history",
                h_e1,
                RunCopy {
                    run_id: "run-hist-fence".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d1.deliver(&rec_e1).unwrap(), Status::Complete);

            let rec_e2 = run_file(&[("products", vec![json!({ "sku": "HF1", "price": 20 })])]);
            let mut d2 = Driver::new(
                "mongo_history",
                h_e2,
                RunCopy {
                    run_id: "run-hist-fence".into(),
                    run_epoch: 2,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d2.deliver(&rec_e2).unwrap(), Status::Complete);

            let rec_z = run_file(&[("products", vec![json!({ "sku": "HF1", "price": 999 })])]);
            let mut dz = Driver::new(
                "mongo_history",
                h_zombie,
                RunCopy {
                    run_id: "run-hist-fence".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(
                dz.deliver(&rec_z).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await;

    assert_history_open_index_enforced(db).await;
}

#[cfg(target_os = "linux")]
async fn assert_history_open_index_enforced(db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let open_hf1: Vec<Document> = db
        .collection::<Document>("products_history")
        .find(doc! {
            "_goodfetch_dataset": "products",
            "_goodfetch_key": "[\"HF1\"]",
            "_goodfetch_valid_to": mongodb::bson::Bson::Null,
        })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(
        open_hf1.len(),
        1,
        "stale epoch must never duplicate open History row: {open_hf1:?}"
    );
    assert_eq!(open_hf1[0].get_i64("price").unwrap(), 20);
    assert_eq!(open_hf1[0].get_i64("_goodfetch_run_epoch").unwrap(), 2);

    // Directly inserting a second open document for the same key fails with E11000.
    let dup_open = db
        .collection::<Document>("products_history")
        .insert_one(doc! {
            "_goodfetch_dataset": "products",
            "_goodfetch_key": "[\"HF1\"]",
            "_goodfetch_open": true,
            "_goodfetch_valid_to": mongodb::bson::Bson::Null,
            "sku": "HF1",
        })
        .await;
    assert!(
        dup_open.is_err(),
        "partial unique open index must reject duplicate open History document"
    );
}

#[cfg(target_os = "linux")]
async fn verify_mongo_replace(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    // Replace mode: epoch 1 finishes, epoch 2 takes over & swaps, zombie epoch 1 is fenced.
    let rep_e1 = harness
        .start(
            "mongo_replace",
            "products_replace",
            WriteMode::Replace,
            Some(vec!["item".to_owned()]),
        )
        .await;
    let rep_e2 = harness
        .start(
            "mongo_replace",
            "products_replace",
            WriteMode::Replace,
            Some(vec!["item".to_owned()]),
        )
        .await;
    let zombie = harness
        .start("mongo_replace", "products_replace", WriteMode::Append, None)
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let records_e1 = run_file(&[("products", items("old-", 2))]);
            let mut driver_e1 = Driver::new(
                "mongo_replace",
                rep_e1,
                RunCopy {
                    run_id: "run-mongo-replace".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["item".to_owned()]));
            assert_eq!(driver_e1.deliver(&records_e1).unwrap(), Status::Complete);
            assert_eq!(driver_e1.delivered_count(), 0);
            assert_eq!(driver_e1.finish(), Status::Complete);
            assert_eq!(driver_e1.delivered_count(), 2);

            let records_e2 = run_file(&[("products", items("r", 3))]);
            let mut driver_e2 = Driver::new(
                "mongo_replace",
                rep_e2,
                RunCopy {
                    run_id: "run-mongo-replace".into(),
                    run_epoch: 2,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["item".to_owned()]));
            assert_eq!(driver_e2.deliver(&records_e2).unwrap(), Status::Complete);
            assert_eq!(driver_e2.delivered_count(), 0);
            assert_eq!(driver_e2.finish(), Status::Complete);
            assert_eq!(driver_e2.delivered_count(), 3);

            let mut z_driver = Driver::new(
                "mongo_replace",
                zombie,
                RunCopy {
                    run_id: "run-mongo-replace".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            );
            assert_eq!(
                z_driver.deliver(&records_e2).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await;

    let rep_docs: Vec<Document> = db
        .collection::<Document>("products_replace")
        .find(doc! {})
        .sort(doc! { "item": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let rep_items: Vec<String> = rep_docs
        .iter()
        .map(|d| d.get_str("item").unwrap().to_owned())
        .collect();
    assert_eq!(rep_items, vec!["r1", "r2", "r3"]);
}

#[cfg(target_os = "linux")]
async fn verify_mongo_cross_run(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use mongodb::bson::{Document, doc};

    // 1. Cross-run (`run-1` epoch 2 -> `run-2` epoch 1) must NEVER falsely supersede `run-2`.
    let cr_r1_e1 = harness
        .start(
            "mongo_cross_run",
            "products_cross_run",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let cr_r1_e2 = harness
        .start(
            "mongo_cross_run",
            "products_cross_run",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let cr_r2_e1 = harness
        .start(
            "mongo_cross_run",
            "products_cross_run",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec1 = run_file(&[("products", vec![json!({ "sku": "XR1", "price": 10 })])]);
            let mut d1 = Driver::new(
                "mongo_cross_run",
                cr_r1_e1,
                RunCopy {
                    run_id: "run-cross-1".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d1.deliver(&rec1).unwrap(), Status::Complete);

            let rec2 = run_file(&[("products", vec![json!({ "sku": "XR1", "price": 20 })])]);
            let mut d2 = Driver::new(
                "mongo_cross_run",
                cr_r1_e2,
                RunCopy {
                    run_id: "run-cross-1".into(),
                    run_epoch: 2,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d2.deliver(&rec2).unwrap(), Status::Complete);

            let rec3 = run_file(&[("products", vec![json!({ "sku": "XR1", "price": 30 })])]);
            let mut d3 = Driver::new(
                "mongo_cross_run",
                cr_r2_e1,
                RunCopy {
                    run_id: "run-cross-2".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(
                d3.deliver(&rec3).unwrap(),
                Status::Complete,
                "new Run at epoch 1 must overwrite key from previous Run at epoch 2"
            );
        })
        .await;
    let xr_doc = db
        .collection::<Document>("products_cross_run")
        .find_one(doc! { "sku": "XR1" })
        .await
        .unwrap()
        .expect("XR1 stored");
    assert_eq!(xr_doc.get_i64("price").unwrap(), 30);
    assert_eq!(xr_doc.get_str("_goodfetch_run_id").unwrap(), "run-cross-2");
    assert_eq!(xr_doc.get_i64("_goodfetch_run_epoch").unwrap(), 1);
}

#[cfg(target_os = "linux")]
async fn verify_mongo_takeover_crash(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    // 2. Standalone takeover crash (`cleanup_pending_before_epoch`): simulate crash
    //    between epoch bump and stale-doc purge, then verify epoch 2 retry purges
    //    stale epoch-1 docs before InsertOnly runs and clears the pending marker.
    let tc_e1 = harness
        .start(
            "mongo_takeover_crash",
            "products_takeover_crash",
            WriteMode::InsertOnly,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec = run_file(&[("products", vec![json!({ "sku": "TC1", "price": 10 })])]);
            let mut d1 = Driver::new(
                "mongo_takeover_crash",
                tc_e1,
                RunCopy {
                    run_id: "run-takeover-crash".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d1.deliver(&rec).unwrap(), Status::Complete);
        })
        .await;

    // Simulate crash right after epoch 2 advanced the fence before `delete_many`.
    db.collection::<Document>("_goodfetch_deliveries")
        .update_one(
            doc! { "target": "products_takeover_crash", "run_id": "run-takeover-crash" },
            doc! {
                "$set": {
                    "run_epoch": 2_i64,
                    "watermarks": Document::new(),
                    "cleanup_pending_before_epoch": 2_i64,
                }
            },
        )
        .await
        .unwrap();

    let tc_e2 = harness
        .start(
            "mongo_takeover_crash",
            "products_takeover_crash",
            WriteMode::InsertOnly,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec = run_file(&[("products", vec![json!({ "sku": "TC1", "price": 25 })])]);
            let mut d2 = Driver::new(
                "mongo_takeover_crash",
                tc_e2,
                RunCopy {
                    run_id: "run-takeover-crash".into(),
                    run_epoch: 2,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d2.deliver(&rec).unwrap(), Status::Complete);
        })
        .await;

    let tc_docs: Vec<Document> = db
        .collection::<Document>("products_takeover_crash")
        .find(doc! {})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(tc_docs.len(), 1);
    assert_eq!(tc_docs[0].get_i64("price").unwrap(), 25);
    assert_eq!(tc_docs[0].get_i64("_goodfetch_run_epoch").unwrap(), 2);
    let tc_fence = db
        .collection::<Document>("_goodfetch_deliveries")
        .find_one(doc! { "target": "products_takeover_crash", "run_id": "run-takeover-crash" })
        .await
        .unwrap()
        .expect("takeover fence doc");
    assert!(!tc_fence.contains_key("cleanup_pending_before_epoch"));
}

#[cfg(target_os = "linux")]
async fn verify_mongo_preexisting_docs(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use mongodb::bson::{Document, doc};

    // 4. Pre-existing non-Goodfetch documents (no `_goodfetch_delivery_id` / `_goodfetch_key`)
    //    must coexist cleanly with partial unique indexes.
    db.collection::<Document>("products_preexisting")
        .insert_many([doc! { "legacy": "one" }, doc! { "legacy": "two" }])
        .await
        .unwrap();
    let pre_sink = harness
        .start(
            "mongo_preexisting",
            "products_preexisting",
            WriteMode::Upsert,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec = run_file(&[(
                "products",
                vec![
                    json!({ "sku": "P1", "price": 5 }),
                    json!({ "sku": "P2", "price": 6 }),
                ],
            )]);
            let mut d = Driver::new(
                "mongo_preexisting",
                pre_sink,
                RunCopy {
                    run_id: "run-preexisting".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(d.deliver(&rec).unwrap(), Status::Complete);
        })
        .await;
    let pre_count = db
        .collection::<Document>("products_preexisting")
        .count_documents(doc! {})
        .await
        .unwrap();
    assert_eq!(
        pre_count, 4,
        "2 pre-existing legacy docs + 2 Goodfetch docs must coexist under partial unique indexes"
    );
}

#[cfg(target_os = "linux")]
async fn verify_mongo_replace_fence(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use goodfetch_sink::Written;
    use mongodb::bson::{Document, doc};

    // 3. Replace stale-epoch write/finish protection.
    let key = Some(vec!["item".to_owned()]);
    let rf_e1 = harness
        .start(
            "mongo_replace_fence",
            "products_replace_fence",
            WriteMode::Replace,
            key.clone(),
        )
        .await;
    let rf_e2 = harness
        .start(
            "mongo_replace_fence",
            "products_replace_fence",
            WriteMode::Replace,
            key.clone(),
        )
        .await;
    let mut rf_stale_finish = harness
        .start(
            "mongo_replace_fence",
            "products_replace_fence",
            WriteMode::Replace,
            key.clone(),
        )
        .await;
    let rf_stale_write = harness
        .start(
            "mongo_replace_fence",
            "products_replace_fence",
            WriteMode::Replace,
            key,
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let mk = |sink, epoch| {
                Driver::new(
                    "mongo_replace_fence",
                    sink,
                    RunCopy {
                        run_id: "run-rep-fence".into(),
                        run_epoch: epoch,
                    },
                    vec!["products".to_owned()],
                )
                .with_clock(Clock::system())
                .with_masks(masks.clone())
                .keyed(Some(vec!["item".to_owned()]))
            };
            let rec_e1 = run_file(&[("products", items("stale-", 2))]);
            let mut d1 = mk(rf_e1, 1);
            // Stage epoch 1 without finishing.
            assert_eq!(d1.deliver(&rec_e1).unwrap(), Status::Complete);

            let rec_e2 = run_file(&[("products", items("fresh-", 2))]);
            let mut d2 = mk(rf_e2, 2);
            assert_eq!(d2.deliver(&rec_e2).unwrap(), Status::Complete);
            assert_eq!(d2.finish(), Status::Complete);

            // Stale epoch 1 finish must return Superseded and NEVER wipe/overwrite target.
            assert_eq!(d1.finish(), Status::Superseded { run_epoch: 2 });
            assert_eq!(d1.delivered_count(), 0);
            assert_eq!(
                rf_stale_finish
                    .finish(&RunCopy {
                        run_id: "run-rep-fence".into(),
                        run_epoch: 1,
                    })
                    .unwrap(),
                Written::Superseded { run_epoch: 2 }
            );
            // Stale epoch 1 write in Replace mode must also return Superseded.
            let mut d_stale = mk(rf_stale_write, 1);
            assert_eq!(
                d_stale.deliver(&rec_e1).unwrap(),
                Status::Superseded { run_epoch: 2 }
            );
        })
        .await;
    let rf_docs: Vec<Document> = db
        .collection::<Document>("products_replace_fence")
        .find(doc! {})
        .sort(doc! { "item": 1 })
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    let rf_items: Vec<String> = rf_docs
        .iter()
        .map(|d| d.get_str("item").unwrap().to_owned())
        .collect();
    assert_eq!(
        rf_items,
        vec!["fresh-1", "fresh-2"],
        "stale epoch-1 write/finish must not wipe or overwrite epoch-2 target"
    );
}

#[cfg(target_os = "linux")]
async fn verify_mongo_replace_empty_staging_guard(
    harness: &MongoSinkHarness,
    db: &mongodb::Database,
) {
    use mongodb::bson::{Document, doc};

    // Empty-staging-after-delivered guard: if staging vanishes while watermarks > 0,
    // finish() must fail closed rather than deleting target documents.
    db.collection::<Document>("products_replace_empty_guard")
        .insert_one(doc! { "item": "keep-target" })
        .await
        .unwrap();
    let eg_stage = harness
        .start(
            "mongo_replace_empty_guard",
            "products_replace_empty_guard",
            WriteMode::Replace,
            Some(vec!["item".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let rec = run_file(&[("products", vec![json!({ "item": "staged-1" })])]);
            let mut d = Driver::new(
                "mongo_replace_empty_guard",
                eg_stage,
                RunCopy {
                    run_id: "run-empty-guard".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks)
            .keyed(Some(vec!["item".to_owned()]));
            assert_eq!(d.deliver(&rec).unwrap(), Status::Complete);
        })
        .await;
    let wiped = db
        .collection::<Document>("products_replace_empty_guard__goodfetch_staging")
        .delete_many(doc! {})
        .await
        .unwrap();
    assert_eq!(wiped.deleted_count, 1, "expected 1 staged doc to wipe");
    let mut eg_finish = harness
        .start(
            "mongo_replace_empty_guard",
            "products_replace_empty_guard",
            WriteMode::Replace,
            Some(vec!["item".to_owned()]),
        )
        .await;
    let eg_res = harness
        .owner
        .blocking(move || {
            eg_finish.finish(&RunCopy {
                run_id: "run-empty-guard".into(),
                run_epoch: 1,
            })
        })
        .await;
    assert!(
        eg_res.is_err(),
        "finish() with vanished staging after delivered watermarks must refuse to wipe target"
    );
    let kept = db
        .collection::<Document>("products_replace_empty_guard")
        .count_documents(doc! { "item": "keep-target" })
        .await
        .unwrap();
    assert_eq!(kept, 1, "target document must remain intact");
}

#[cfg(target_os = "linux")]
async fn verify_mongo_validation_dead_letters(harness: &MongoSinkHarness, db: &mongodb::Database) {
    use futures_util::TryStreamExt as _;
    use goodfetch_sink::dead_letters;
    use mongodb::bson::{Document, doc};

    // 5. InsertOnly JSON-Schema validation rejection (DocumentValidationFailure 121)
    //    must route the offending record to `sink_dead_letters` (never silently drop).
    db.run_command(doc! {
        "create": "products_validated",
        "validator": {
            "$jsonSchema": {
                "bsonType": "object",
                "required": ["price"],
                "properties": {
                    "price": { "bsonType": ["int", "long", "double"] }
                }
            }
        },
        "validationLevel": "strict",
        "validationAction": "error",
    })
    .await
    .unwrap();
    let val_sink = harness
        .start(
            "mongo_validated",
            "products_validated",
            WriteMode::InsertOnly,
            Some(vec!["sku".to_owned()]),
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let records = run_file(&[(
                "products",
                vec![
                    json!({ "sku": "V1", "price": 10 }),
                    json!({ "sku": "V2", "price": "not-a-number" }),
                ],
            )]);
            dead_letters::ensure_table(&records).unwrap();
            let mut driver = Driver::new(
                "mongo_validated",
                val_sink,
                RunCopy {
                    run_id: "run-validated".into(),
                    run_epoch: 1,
                },
                vec!["products".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks.clone())
            .keyed(Some(vec!["sku".to_owned()]));
            assert_eq!(
                driver.deliver(&records).unwrap(),
                Status::CompleteWithRejections
            );
            for entry in &driver.drain_side_effects().dead_letters {
                dead_letters::record(&records, entry, &masks).unwrap();
            }
            let dead = dead_letters::list(&records, "mongo_validated").unwrap();
            assert_eq!(
                dead.len(),
                1,
                "invalid InsertOnly record must land in sink_dead_letters: {dead:?}"
            );
            assert_eq!(dead[0].number, 2);
        })
        .await;
    let valid_docs: Vec<Document> = db
        .collection::<Document>("products_validated")
        .find(doc! {})
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    assert_eq!(valid_docs.len(), 1);
    assert_eq!(valid_docs[0].get_str("sku").unwrap(), "V1");
}

#[cfg(target_os = "linux")]
async fn verify_mongo_multi_dataset_watermarks(harness: &MongoSinkHarness) {
    // 6. Multi-dataset `$max` watermarks including a dotted dataset name (`eu.catalog.v1`).
    let mds_sink = harness
        .start(
            "mongo_multi_ds",
            "products_multi_ds",
            WriteMode::Append,
            None,
        )
        .await;
    let mut mds_probe = harness
        .start(
            "mongo_multi_ds",
            "products_multi_ds",
            WriteMode::Append,
            None,
        )
        .await;
    let masks = harness.masks.clone();
    harness
        .owner
        .blocking(move || {
            let run = RunCopy {
                run_id: "run-mongo-multi-ds".into(),
                run_epoch: 1,
            };
            let records = run_file(&[
                (
                    "products",
                    vec![json!({ "sku": "M1" }), json!({ "sku": "M2" })],
                ),
                (
                    "eu.catalog.v1",
                    vec![json!({ "sku": "E1" }), json!({ "sku": "E2" })],
                ),
            ]);
            let mut driver = Driver::new(
                "mongo_multi_ds",
                mds_sink,
                run.clone(),
                vec!["products".to_owned(), "eu.catalog.v1".to_owned()],
            )
            .with_clock(Clock::system())
            .with_masks(masks);
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);

            let first_probe = mds_probe.probe(&run).unwrap();
            assert_eq!(first_probe.delivered.get("products"), Some(&2));
            assert_eq!(first_probe.delivered.get("eu.catalog.v1"), Some(&2));

            // Advance only `products`; `eu.catalog.v1` watermark must remain 2.
            commit(&records, "products", 3, &[json!({ "sku": "M3" })]);
            assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
            let second_probe = mds_probe.probe(&run).unwrap();
            assert_eq!(second_probe.delivered.get("products"), Some(&3));
            assert_eq!(second_probe.delivered.get("eu.catalog.v1"), Some(&2));
        })
        .await;
}

#[cfg(target_os = "linux")]
async fn verify_mongo_auth_and_canaries(
    harness: &MongoSinkHarness,
    mongo: &MongoContainer,
    db: &mongodb::Database,
    canaries: &Canaries,
    debug_str: &str,
) {
    use std::fmt::Write as _;

    use futures_util::TryStreamExt as _;
    use mongodb::bson::{Document, doc};

    let bad_uri = url_with_credentials(
        &format!("mongodb://{}/goodfetch?authSource=admin", mongo.host_port),
        "goodfetch",
        "wrong-password-for-test",
    );
    let mut bad = harness
        .start_with_uri(
            &bad_uri,
            "mongo_auth_bad",
            "products_upsert",
            WriteMode::Append,
            None,
        )
        .await;
    let auth_failure = harness
        .owner
        .blocking(move || {
            let err = bad
                .probe(&RunCopy {
                    run_id: "r".into(),
                    run_epoch: 1,
                })
                .unwrap_err();
            bad.map_failure(err)
        })
        .await;
    assert_eq!(auth_failure.kind(), FailureKind::Auth);

    let mut all_stored = String::new();
    for col_name in [
        "products_append",
        "products_upsert",
        "products_insert_only",
        "products_history",
        "products_replace",
        "products_cross_run",
        "products_takeover_crash",
        "products_replace_fence",
        "products_replace_empty_guard",
        "products_preexisting",
        "products_validated",
        "products_multi_ds",
        "_goodfetch_deliveries",
    ] {
        let docs: Vec<Document> = db
            .collection::<Document>(col_name)
            .find(doc! {})
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        writeln!(&mut all_stored, "{docs:?}").unwrap();
    }
    assert!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "mongo_stored_docs",
                    bytes: all_stored.as_bytes(),
                },
                Output::Bytes {
                    name: "mongo_debug",
                    bytes: debug_str.as_bytes(),
                },
                Output::Bytes {
                    name: "mongo_auth_err",
                    bytes: format!("{auth_failure:?}").as_bytes(),
                },
            ])
            .unwrap()
            .is_empty(),
        "secret canary leaked into MongoDB stored documents, Debug, or error"
    );
}

/// First-party MongoDB Sink process conformance against pinned MongoDB 8
/// container: verifies digest-cached launch at engine version, dynamic probe
/// (`GuaranteeClass::RecordFenced` on standalone `mongod`), `append` with
/// `Fault::AnswerLost(1)` retry, `upsert` with `Fault::AnswerLost(1)` retry,
/// `insert_only` (plus JSON-Schema validation rejection routing to
/// `sink_dead_letters`), `history` versioning + partial unique open index +
/// stale-epoch refusal, `replace` atomic `$out` swap + epoch-1 -> epoch-2
/// takeover + stale write/finish fencing, cross-run epoch independence,
/// standalone takeover crash cleanup (`cleanup_pending_before_epoch`),
/// pre-existing non-Goodfetch documents, multi-dataset `$max` watermarks
/// (including dotted dataset names), Unicode byte-for-byte round-trip,
/// `map_failure()` (`Auth` + `Unrecognized`), and zero Secret canary leakage
/// across every stored document and error diagnostic (ADRs 0026, 0033, 0067,
/// 0127; issue 1176).
///
/// Covers: sink:mongodb
#[cfg(target_os = "linux")]
#[test]
fn mongodb_sink_process_conformance_against_mongodb_container() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_sink::{
        ENGINE_VERSION, Sha256Digest, SinkProcessCache, first_party_sink_process,
    };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut canaries = Canaries::new(1176);
        let mongo_pass = canaries
            .plant(SecretKind::SinkCredential)
            .value()
            .to_owned();
        let mongo = MongoContainer::start(&mongo_pass).await;
        let client = mongodb::Client::with_uri_str(&mongo.uri).await.unwrap();
        let db = client.database("goodfetch");

        let masks = Masks::new();
        let run_mask = masks.for_run(Redaction::On);
        run_mask.join(
            "mongo_password",
            &SecretString::from(mongo_pass.clone()),
            Reach::Value,
        );

        // Cache the built sink process binary by SHA-256 digest at ENGINE_VERSION.
        let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
        let binary_path = crate::containers::mongodb_sink_binary();
        let digest = Sha256Digest::of_file(&binary_path).unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = SinkProcessCache::new(cache_dir.path());
        let cached = cache
            .install_from_path(spec, ENGINE_VERSION, Some(&digest), &binary_path)
            .unwrap();

        let owner = std::sync::Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let harness = MongoSinkHarness {
            owner: std::sync::Arc::clone(&owner),
            cached,
            uri: mongo.uri.clone(),
            masks,
        };
        let unicode = unicode_value();

        verify_mongo_append(&harness, &db).await;
        let debug_str = verify_mongo_upsert(&harness, &db, &unicode).await;
        verify_mongo_insert_only(&harness, &db).await;
        verify_mongo_history(&harness, &db).await;
        verify_mongo_replace(&harness, &db).await;
        verify_mongo_cross_run(&harness, &db).await;
        verify_mongo_takeover_crash(&harness, &db).await;
        verify_mongo_preexisting_docs(&harness, &db).await;
        verify_mongo_replace_fence(&harness, &db).await;
        verify_mongo_replace_empty_staging_guard(&harness, &db).await;
        verify_mongo_validation_dead_letters(&harness, &db).await;
        verify_mongo_multi_dataset_watermarks(&harness).await;
        verify_mongo_auth_and_canaries(&harness, &mongo, &db, &canaries, &debug_str).await;

        owner.stop().await;
    });
}

#[cfg(target_os = "linux")]
struct MongoReplicaSetContainer {
    _guard: ContainerGuard,
    uri: String,
}

#[cfg(target_os = "linux")]
impl MongoReplicaSetContainer {
    const IMAGE_FILE: &'static str = include_str!("mongodb-image.toml");

    async fn start() -> Self {
        use crate::containers::allocate_ephemeral_port;

        let (guard, port) = ContainerGuard::spawn_with_bind_retry(Self::IMAGE_FILE, || {
            let port = allocate_ephemeral_port();
            let port_str = port.to_string();
            let publish = format!("127.0.0.1:{port_str}:{port_str}");
            (
                port,
                vec!["-p".to_owned(), publish],
                vec![
                    "mongod".to_owned(),
                    "--replSet".to_owned(),
                    "rs0".to_owned(),
                    "--bind_ip_all".to_owned(),
                    "--port".to_owned(),
                    port_str,
                ],
            )
        });
        let host_port = format!("127.0.0.1:{port}");
        let direct_uri = format!("mongodb://{host_port}/goodfetch?directConnection=true");

        let deadline = Instant::now() + Duration::from_secs(45);
        let mut initiated = false;
        while Instant::now() < deadline {
            if TcpStream::connect(&host_port).is_ok()
                && let Ok(client) = mongodb::Client::with_uri_str(&direct_uri).await
            {
                let admin = client.database("admin");
                if !initiated {
                    let init_res = admin
                        .run_command(mongodb::bson::doc! {
                            "replSetInitiate": {
                                "_id": "rs0",
                                "members": [{ "_id": 0, "host": &host_port }],
                            }
                        })
                        .await;
                    if init_res.is_ok() {
                        initiated = true;
                    }
                }
                if let Ok(hello) = admin.run_command(mongodb::bson::doc! { "hello": 1 }).await
                    && hello.get_bool("isWritablePrimary").unwrap_or(false)
                    && hello.get_str("setName").ok() == Some("rs0")
                {
                    let uri = format!("mongodb://{host_port}/goodfetch?replicaSet=rs0");
                    return Self { _guard: guard, uri };
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        panic!("mongo replica set rs0 did not become primary at {host_port} within 45s");
    }
}

#[cfg(target_os = "linux")]
struct MongoParityBackend {
    harness: MongoSinkHarness,
    db: mongodb::Database,
    rt: tokio::runtime::Handle,
    expected_class: GuaranteeClass,
}

#[cfg(target_os = "linux")]
impl crate::write_modes::row_store_parity::RowStoreParityBackend for MongoParityBackend {
    type Sink = goodfetch_sink::SinkProcessSink;

    fn expected_class(&self) -> GuaranteeClass {
        self.expected_class
    }

    fn open_sink(&self, target: &str, mode: WriteMode, key: Option<Vec<String>>) -> Self::Sink {
        self.rt
            .block_on(self.harness.start("warehouse", target, mode, key))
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
        use mongodb::bson::{Document, doc};

        let key_json = format!(r#"["{sku}"]"#);
        self.rt.block_on(async {
            self.db
                .collection::<Document>(target)
                .insert_one(doc! {
                    "_goodfetch_delivery_id": delivery_id,
                    "_goodfetch_dataset": "products",
                    "_goodfetch_record_number": 1_i64,
                    "_goodfetch_run_id": run_id,
                    "_goodfetch_run_epoch": 1_i64,
                    "_goodfetch_committed_at": valid_from,
                    "_goodfetch_key": key_json,
                    "_goodfetch_deleted": false,
                    "_goodfetch_valid_from": valid_from,
                    "_goodfetch_valid_to": valid_to,
                    "sku": sku,
                    "v": v,
                })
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
        use mongodb::bson::{Bson, Document, doc};

        let key_json = format!(r#"["{sku}"]"#);
        self.rt.block_on(async {
            let col = self.db.collection::<Document>(target);
            col.update_many(
                doc! {
                    "_goodfetch_dataset": "products",
                    "_goodfetch_key": &key_json,
                    "$or": [
                        { "_goodfetch_open": true },
                        { "_goodfetch_valid_to": Bson::Null },
                    ],
                },
                doc! {
                    "$set": { "_goodfetch_valid_to": at },
                    "$unset": { "_goodfetch_open": "" },
                },
            )
            .await
            .unwrap();
            col.insert_one(doc! {
                "_goodfetch_delivery_id": delivery_id,
                "_goodfetch_dataset": "products",
                "_goodfetch_record_number": i64::try_from(record_number).unwrap(),
                "_goodfetch_run_id": run_id,
                "_goodfetch_run_epoch": i64::try_from(run_epoch).unwrap(),
                "_goodfetch_committed_at": at,
                "_goodfetch_key": &key_json,
                "_goodfetch_deleted": true,
                "_goodfetch_valid_from": at,
                "_goodfetch_valid_to": Bson::Null,
                "_goodfetch_open": true,
                "sku": sku,
                "v": v,
            })
            .await
            .unwrap();
        });
    }

    fn read_history_rows(
        &self,
        target: &str,
    ) -> Vec<crate::write_modes::row_store_parity::HistoryRow> {
        use futures_util::TryStreamExt as _;
        use mongodb::bson::{Bson, Document, doc};

        self.rt.block_on(async {
            let docs: Vec<Document> = self
                .db
                .collection::<Document>(target)
                .find(doc! {})
                .sort(doc! { "sku": 1, "v": 1 })
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            docs.into_iter()
                .map(|d| {
                    let valid_to = match d.get("_goodfetch_valid_to") {
                        Some(Bson::String(s)) => Some(s.clone()),
                        Some(Bson::Null) | None => None,
                        other => panic!("unexpected _goodfetch_valid_to: {other:?}"),
                    };
                    crate::write_modes::row_store_parity::HistoryRow {
                        sku: d.get_str("sku").unwrap().to_owned(),
                        v: d.get_i64("v").unwrap(),
                        deleted: d.get_bool("_goodfetch_deleted").unwrap_or(false),
                        valid_to,
                    }
                })
                .collect()
        })
    }

    fn read_replace_rows(&self, target: &str) -> Vec<(String, String)> {
        use futures_util::TryStreamExt as _;
        use mongodb::bson::{Document, doc};

        self.rt.block_on(async {
            let docs: Vec<Document> = self
                .db
                .collection::<Document>(target)
                .find(doc! {})
                .sort(doc! { "sku": 1 })
                .await
                .unwrap()
                .try_collect()
                .await
                .unwrap();
            docs.into_iter()
                .map(|d| {
                    (
                        d.get_str("sku").unwrap().to_owned(),
                        d.get_str("owner").unwrap().to_owned(),
                    )
                })
                .collect()
        })
    }

    fn count_empty_run_deliveries(&self, target: &str) -> u64 {
        use mongodb::bson::{Document, doc};

        self.rt.block_on(async {
            self.db
                .collection::<Document>("_goodfetch_deliveries")
                .count_documents(doc! { "target": target, "run_id": "" })
                .await
                .unwrap()
        })
    }
}

#[cfg(target_os = "linux")]
fn build_cached_mongodb_sink() -> (tempfile::TempDir, goodfetch_sink::CachedSinkProcess) {
    use goodfetch_sink::{
        ENGINE_VERSION, Sha256Digest, SinkProcessCache, first_party_sink_process,
    };

    let spec = first_party_sink_process(SinkType::Mongodb).unwrap();
    let binary_path = crate::containers::mongodb_sink_binary();
    let digest = Sha256Digest::of_file(&binary_path).unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = SinkProcessCache::new(cache_dir.path());
    let cached = cache
        .install_from_path(spec, ENGINE_VERSION, Some(&digest), &binary_path)
        .unwrap();
    (cache_dir, cached)
}

/// MongoDB standalone (`GuaranteeClass::RecordFenced`) row-store parity and
/// mid-takeover crash recovery between `delete_many` and reopening
/// (ADRs 0026 and 0129; issues #5165 and #5166).
#[cfg(target_os = "linux")]
#[test]
fn mongodb_standalone_row_store_parity_and_history_crash_recovery() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_sink::ProbeOutcome;
    use mongodb::bson::{Document, doc};

    use crate::run_files::commit_at;
    use crate::write_modes::row_store_parity::{
        HistoryRow, RowStoreParityBackend as _, T1, T2, T3, T4, copy as run_copy,
        run_full_row_store_parity,
    };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mongo = MongoContainer::start("parity-mongo-sa-pass").await;
        let client = mongodb::Client::with_uri_str(&mongo.uri).await.unwrap();
        let db = client.database("goodfetch");
        let (_cache_dir, cached) = build_cached_mongodb_sink();
        let owner = std::sync::Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let harness = MongoSinkHarness {
            owner: std::sync::Arc::clone(&owner),
            cached,
            uri: mongo.uri.clone(),
            masks: Masks::new(),
        };

        // 1. Ad-hoc empty-Run probe on an untouched DB must NOT create `_goodfetch_deliveries`
        //    and must still enforce authentication on bad credentials.
        let adhoc_fresh = harness
            .start("warehouse", "fresh_adhoc", WriteMode::History, None)
            .await;
        owner
            .blocking(move || {
                let mut drv = Driver::new(
                    "warehouse",
                    adhoc_fresh,
                    run_copy("", 0),
                    vec!["products".to_owned()],
                );
                assert_eq!(
                    drv.probe().unwrap(),
                    ProbeOutcome::Ready(GuaranteeClass::RecordFenced)
                );
            })
            .await;
        let existing_cols: Vec<String> = db.list_collection_names().await.unwrap();
        assert!(
            !existing_cols.iter().any(|c| c == "_goodfetch_deliveries"),
            "ad-hoc empty-Run probe must not create _goodfetch_deliveries: {existing_cols:?}"
        );

        let bad_uri = url_with_credentials(
            &format!("mongodb://{}/goodfetch?authSource=admin", mongo.host_port),
            "goodfetch",
            "wrong-adhoc-pass",
        );
        let adhoc_bad = harness
            .start_with_uri(
                &bad_uri,
                "warehouse",
                "fresh_adhoc",
                WriteMode::Append,
                None,
            )
            .await;
        let bad_kind = owner
            .blocking(move || {
                let mut drv = Driver::new(
                    "warehouse",
                    adhoc_bad,
                    run_copy("", 0),
                    vec!["products".to_owned()],
                );
                drv.probe().unwrap_err().kind()
            })
            .await;
        assert_eq!(
            bad_kind,
            FailureKind::Auth,
            "ad-hoc empty-Run probe must still verify authentication"
        );

        // 2. Full shared cross-engine parity suite on standalone RecordFenced.
        let handle = tokio::runtime::Handle::current();
        let backend = MongoParityBackend {
            harness: harness.clone(),
            db: db.clone(),
            rt: handle.clone(),
            expected_class: GuaranteeClass::RecordFenced,
        };
        owner
            .blocking(move || {
                run_full_row_store_parity(&backend, "mongo_sa");

                // 3. Standalone Record-fenced crash recovery between `delete_many`
                //    and history reopening (including open tombstone & concurrent Run).
                let target = "mongo_sa_crash_reopen";
                let key = Some(vec!["sku".to_owned()]);
                let r0 = run_file(&[]);
                commit_at(&r0, "products", 1, &[json!({ "sku": "k1", "v": 1 })], T1);
                commit_at(&r0, "products", 2, &[json!({ "sku": "k1", "v": 2 })], T2);
                commit_at(
                    &r0,
                    "products",
                    3,
                    &[json!({ "sku": "k_tomb", "v": 10 })],
                    T1,
                );
                commit_at(
                    &r0,
                    "products",
                    4,
                    &[json!({ "sku": "k_concurrent", "v": 30 })],
                    T1,
                );
                commit_at(
                    &r0,
                    "products",
                    5,
                    &[json!({ "sku": "k_untouched", "v": 40 })],
                    T1,
                );
                {
                    let mut d0 = Driver::new(
                        "warehouse",
                        backend.open_sink(target, WriteMode::History, key.clone()),
                        run_copy("run-0", 1),
                        vec!["products".to_owned()],
                    )
                    .keyed(key.clone());
                    assert_eq!(d0.deliver(&r0).unwrap(), Status::Complete);
                }

                let r1_e1 = run_file(&[]);
                commit_at(&r1_e1, "products", 1, &[json!({ "sku": "k1", "v": 3 })], T3);
                commit_at(
                    &r1_e1,
                    "products",
                    2,
                    &[json!({ "sku": "k_concurrent", "v": 31 })],
                    T3,
                );
                {
                    let mut d1 = Driver::new(
                        "warehouse",
                        backend.open_sink(target, WriteMode::History, key.clone()),
                        run_copy("run-1", 1),
                        vec!["products".to_owned()],
                    )
                    .keyed(key.clone());
                    assert_eq!(d1.deliver(&r1_e1).unwrap(), Status::Complete);
                }
                backend.seed_open_tombstone_history_row(
                    target,
                    "run-1/warehouse/products/3",
                    "run-1",
                    1,
                    3,
                    "k_tomb",
                    10,
                    T3,
                );

                let r2 = run_file(&[]);
                commit_at(
                    &r2,
                    "products",
                    1,
                    &[json!({ "sku": "k_concurrent", "v": 32 })],
                    T4,
                );
                {
                    let mut d2 = Driver::new(
                        "warehouse",
                        backend.open_sink(target, WriteMode::History, key.clone()),
                        run_copy("run-2", 1),
                        vec!["products".to_owned()],
                    )
                    .keyed(key.clone());
                    assert_eq!(d2.deliver(&r2).unwrap(), Status::Complete);
                }

                // Simulate crash right after `$addToSet` into `history_reopen_pending`
                // and `delete_many` of epoch-1 docs, BEFORE any reopening ran!
                backend.rt.block_on(async {
                    backend
                        .db
                        .collection::<Document>("_goodfetch_deliveries")
                        .update_one(
                            doc! { "target": target, "run_id": "run-1" },
                            doc! {
                                "$set": {
                                    "run_epoch": 2_i64,
                                    "watermarks": Document::new(),
                                    "cleanup_pending_before_epoch": 2_i64,
                                    "history_reopen_pending": [
                                        { "dataset": "products", "key": "[\"k1\"]" },
                                        { "dataset": "products", "key": "[\"k_tomb\"]" },
                                        { "dataset": "products", "key": "[\"k_concurrent\"]" },
                                    ],
                                }
                            },
                        )
                        .await
                        .unwrap();
                    backend
                        .db
                        .collection::<Document>(target)
                        .delete_many(doc! {
                            "_goodfetch_run_id": "run-1",
                            "_goodfetch_run_epoch": { "$lt": 2_i64 },
                        })
                        .await
                        .unwrap();
                });

                // Confirm mid-crash state: `k1` and `k_tomb` currently have NO open doc!
                let crashed_rows = backend.read_history_rows(target);
                assert!(
                    crashed_rows
                        .iter()
                        .filter(|r| r.sku == "k1")
                        .all(|r| r.valid_to.is_some()),
                    "precondition: k1 must have no open doc right after simulated crash"
                );

                // Epoch 2 resumes via 0-Record probe -> must reopen `k1` v2 and `k_tomb` v10,
                // leave `k_concurrent` v32 intact, and clear BOTH pending markers!
                let mut d1_e2 = Driver::new(
                    "warehouse",
                    backend.open_sink(target, WriteMode::History, key.clone()),
                    run_copy("run-1", 2),
                    vec!["products".to_owned()],
                )
                .keyed(key);
                assert_eq!(
                    d1_e2.probe().unwrap(),
                    ProbeOutcome::Ready(GuaranteeClass::RecordFenced)
                );

                assert_eq!(
                    backend.read_history_rows(target),
                    vec![
                        HistoryRow {
                            sku: "k1".into(),
                            v: 1,
                            deleted: false,
                            valid_to: Some(T2.into()),
                        },
                        HistoryRow {
                            sku: "k1".into(),
                            v: 2,
                            deleted: false,
                            valid_to: None,
                        },
                        HistoryRow {
                            sku: "k_concurrent".into(),
                            v: 30,
                            deleted: false,
                            valid_to: Some(T3.into()),
                        },
                        HistoryRow {
                            sku: "k_concurrent".into(),
                            v: 32,
                            deleted: false,
                            valid_to: None,
                        },
                        HistoryRow {
                            sku: "k_tomb".into(),
                            v: 10,
                            deleted: false,
                            valid_to: None,
                        },
                        HistoryRow {
                            sku: "k_untouched".into(),
                            v: 40,
                            deleted: false,
                            valid_to: None,
                        },
                    ]
                );

                // Both crash-recovery markers must be cleared after reopening finishes.
                let fence_doc = backend.rt.block_on(async {
                    backend
                        .db
                        .collection::<Document>("_goodfetch_deliveries")
                        .find_one(doc! { "target": target, "run_id": "run-1" })
                        .await
                        .unwrap()
                        .expect("fence doc")
                });
                assert!(!fence_doc.contains_key("cleanup_pending_before_epoch"));
                assert!(!fence_doc.contains_key("history_reopen_pending"));
                // Verify reopened `k1` v2 also restored `_goodfetch_open: true`!
                let reopened_k1 = backend.rt.block_on(async {
                    backend
                        .db
                        .collection::<Document>(target)
                        .find_one(doc! { "sku": "k1", "v": 2_i64 })
                        .await
                        .unwrap()
                        .expect("reopened k1 v2")
                });
                assert_eq!(reopened_k1.get_bool("_goodfetch_open").ok(), Some(true));
            })
            .await;

        owner.stop().await;
    });
}

/// MongoDB replica-set (`--replSet rs0`, `GuaranteeClass::Fenced`) row-store
/// parity against pinned MongoDB 8 container: verifies multi-document ACID
/// transactional scoped `history` takeover reopening (prior Run, untouched
/// keys, concurrent rewrites, open tombstones), concurrent multi-Run `replace`
/// staging isolation + superseded `finish`, strictly read-only ad-hoc `probe`,
/// and 0-Record Run-scoped `probe` fencing with `superseded_run_epoch`
/// propagation through `SinkProcessSink` and `Driver::probe`
/// (ADRs 0026 and 0129; issues #5165 and #5166).
#[cfg(target_os = "linux")]
#[test]
fn mongodb_replica_set_fenced_row_store_parity_against_container() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use mongodb::bson::{Document, doc};

    use crate::write_modes::row_store_parity::run_full_row_store_parity;

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let mongo_rs = MongoReplicaSetContainer::start().await;
        let client = mongodb::Client::with_uri_str(&mongo_rs.uri).await.unwrap();
        let db = client.database("goodfetch");
        let (_cache_dir, cached) = build_cached_mongodb_sink();
        let owner = std::sync::Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let harness = MongoSinkHarness {
            owner: std::sync::Arc::clone(&owner),
            cached,
            uri: mongo_rs.uri.clone(),
            masks: Masks::new(),
        };

        let handle = tokio::runtime::Handle::current();
        let backend = MongoParityBackend {
            harness,
            db: db.clone(),
            rt: handle,
            expected_class: GuaranteeClass::Fenced,
        };
        owner
            .blocking(move || {
                run_full_row_store_parity(&backend, "mongo_rs");
            })
            .await;

        // Confirm replica-set ACID takeover left zero pending cleanup/reopen markers.
        let fence_doc = db
            .collection::<Document>("_goodfetch_deliveries")
            .find_one(doc! { "target": "mongo_rs_history", "run_id": "run-1" })
            .await
            .unwrap()
            .expect("replica-set history fence doc");
        assert!(!fence_doc.contains_key("cleanup_pending_before_epoch"));
        assert!(!fence_doc.contains_key("history_reopen_pending"));

        owner.stop().await;
    });
}

/// Live check against a real MongoDB Atlas free-tier cluster (disabled until
/// owner approves; ADRs 0064 and 0076; issue 1176).
#[test]
#[ignore = "live check: disabled until owner approves real MongoDB Atlas free-tier account (ADRs 0064, 0076)"]
fn live_mongodb_sink_check() {
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_sink::{
        ENGINE_VERSION, Sha256Digest, SinkProcessCache, SinkProcessLaunch, SinkProcessSink,
        first_party_sink_process,
    };

    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let uri = std::env::var("GOODFETCH_LIVE_MONGODB_URL")
            .expect("set GOODFETCH_LIVE_MONGODB_URL when running live MongoDB check");
        let spec = first_party_sink_process(goodfetch_protocol::foxhound::sink::SinkType::Mongodb)
            .expect("mongodb spec");
        let binary_path = crate::containers::mongodb_sink_binary();
        let digest = Sha256Digest::of_file(&binary_path).unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cached = SinkProcessCache::new(cache_dir.path())
            .install_from_path(spec, ENGINE_VERSION, Some(&digest), &binary_path)
            .unwrap();

        let owner = std::sync::Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        let sink = SinkProcessSink::start_async(
            &owner,
            SinkProcessLaunch {
                name: "mongo_live".to_owned(),
                binary: cached,
                destination: secrecy::SecretString::from(uri),
                target: "goodfetch_live_check".to_owned(),
                database: None,
                mode: WriteMode::Append,
                key: None,
                clock: Clock::system(),
                write_timeout: std::time::Duration::from_secs(30),
                layer: goodfetch_protocol::settings::SettingsLayer::Run,
                masks: goodfetch_engine::mask::Masks::new(),
                accounts: None,
                lease: None,
            },
        )
        .await
        .unwrap();
        owner
            .blocking(move || {
                let records = run_file(&[("live_check", vec![json!({ "ok": true })])]);
                let mut driver =
                    Driver::new("mongo_live", sink, copy(1), vec!["live_check".to_owned()])
                        .with_clock(Clock::system());
                assert_eq!(driver.deliver(&records).unwrap(), Status::Complete);
                assert!(matches!(
                    driver.class(),
                    Some(GuaranteeClass::Fenced | GuaranteeClass::RecordFenced)
                ));
            })
            .await;
        owner.stop().await;
    });
}
