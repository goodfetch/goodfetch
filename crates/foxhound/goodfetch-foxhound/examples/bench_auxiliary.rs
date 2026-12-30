//! On-demand Foxhound auxiliary subsystem benchmarks strictly outside fast PR
//! merge gates (Spec #4663 / Ticket #4707):
//! 1. WARC 1.1 gzip ablation (`E5`): write & readback with `gzip = false` vs
//!    `gzip = true` through `goodfetch_engine::warc::{Writer, read}`.
//! 2. SQL-tab sandbox query execution: read-only DuckDB `Sandbox` (`SELECT`,
//!    `GROUP BY`, `WITH` CTE) over a populated WAL run file.
//! 3. Session-pool escalation: real `SessionPool` with a multi-rung proxy
//!    `Ladder` (`Datacenter -> Isp -> Residential`), exercising `draw`,
//!    `settle(Effect::Success)`, `settle(Effect::Blocked(BlockCause::IpBlock))`,
//!    escalation, rotation, and change persistence.
//!
//! Run smoke check:
//!   `cargo run -p goodfetch-foxhound --example bench_auxiliary -- --smoke`
//! Run full workload:
//!   `cargo run --release -p goodfetch-foxhound --example bench_auxiliary`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant and sets SQLite WAL pragmas (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_dataset::{Committing, Datasets, TABLES as DATASET_TABLES, commit};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::mask::Masks;
use goodfetch_engine::warc::{
    RequestRecord, ResponseRecord, WRITER_VERSION, WarcInfo, Writer as WarcWriter,
    read as read_warc,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::dataset::{DatasetDeclaration, RecordData};
use goodfetch_protocol::foxhound::provenance::RecordProvenance;
use goodfetch_protocol::page::proxy::ProxyKind;
use goodfetch_protocol::point_in_time;
use goodfetch_session_pool::{
    Affinity, Effect, Growth, Ladder, LadderRung, PoolKey, PoolSettings, SendsFrom, SessionPool,
    SettleOutcome, TABLES as SESSION_TABLES, Wanted,
};
use goodfetch_sql_tab::{Limits as SqlLimits, OpenRun, Sandbox};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn bench_warc_gzip_ablation(entries: usize) -> Value {
    let date: jiff::Timestamp = "2026-12-13T00:00:00Z".parse().expect("invariant: ts");
    let body = format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body><h1>WARC Record</h1>{}</body></html>",
        "<p>Repeated realistic HTML paragraph content for gzip ablation.</p>".repeat(32)
    )
    .into_bytes();

    let run_mode = |gzip: bool| -> (usize, f64, f64) {
        let t_write = Instant::now();
        let mut writer = WarcWriter::new(Vec::new(), gzip);
        writer
            .write_warcinfo(&WarcInfo {
                record_id: "urn:uuid:00000000-0000-4000-8000-000000000001".to_owned(),
                date,
                filename: Some(if gzip { "bench.warc.gz" } else { "bench.warc" }.to_owned()),
                software: "Foxhound 1.4.0".to_owned(),
                run_id: Some("warc-ablation".to_owned()),
                mode: Some("record".to_owned()),
                recorded_from: Some(date),
                recorded_to: Some(date),
                writer_version: WRITER_VERSION.to_owned(),
            })
            .expect("invariant: warcinfo");

        for i in 0..entries {
            let request_urn = format!("urn:uuid:00000000-0000-4000-8001-{i:012}");
            let response_urn = format!("urn:uuid:00000000-0000-4000-8002-{i:012}");
            let uri = format!("https://archive.bench.test/articles/{i}");
            writer
                .write_request(&RequestRecord {
                    record_id: &request_urn,
                    concurrent_to: Some(&response_urn),
                    target_uri: &uri,
                    date,
                    method: "GET",
                    headers: &[("accept".to_owned(), "text/html".to_owned())],
                    body: b"",
                })
                .expect("invariant: write request");
            writer
                .write_response(&ResponseRecord {
                    record_id: &response_urn,
                    concurrent_to: Some(&request_urn),
                    target_uri: &uri,
                    date,
                    status: 200,
                    headers: &[(
                        "content-type".to_owned(),
                        "text/html; charset=utf-8".to_owned(),
                    )],
                    body: &body,
                    truncated: None,
                })
                .expect("invariant: write response");
        }
        let bytes = writer.into_inner();
        let write_ms = t_write.elapsed().as_secs_f64() * 1_000.0;

        let t_read = Instant::now();
        let parsed = read_warc(&Bytes::from(bytes.clone()), 100).expect("invariant: warc reads");
        let read_ms = t_read.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(
            parsed.len(),
            1 + entries * 2,
            "WARC reader must recover warcinfo + all request/response pairs"
        );
        (bytes.len(), write_ms, read_ms)
    };

    let (plain_bytes, plain_write_ms, plain_read_ms) = run_mode(false);
    let (gzip_bytes, gzip_write_ms, gzip_read_ms) = run_mode(true);
    assert!(
        gzip_bytes < plain_bytes,
        "WARC gzip must reduce archive size ({gzip_bytes} vs {plain_bytes})"
    );
    let compression_ratio = f64::from(u32::try_from(plain_bytes).unwrap_or(u32::MAX))
        / f64::from(u32::try_from(gzip_bytes).unwrap_or(1));

    json!({
        "entries": entries,
        "plain": { "bytes": plain_bytes, "write_ms": plain_write_ms, "read_ms": plain_read_ms },
        "gzip": { "bytes": gzip_bytes, "write_ms": gzip_write_ms, "read_ms": gzip_read_ms },
        "compression_ratio": compression_ratio,
    })
}

fn seed_sql_tab_run(db_path: &std::path::Path, record_count: usize) {
    let conn = Connection::open(db_path).expect("invariant: open run db");
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
        .expect("invariant: WAL");
    for stmt in DATASET_TABLES.statements {
        conn.execute_batch(stmt).expect("invariant: dataset tables");
    }
    let datasets = Datasets::declare(&[DatasetDeclaration {
        name: "items".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .expect("invariant: declare dataset");
    datasets
        .record(&conn)
        .expect("invariant: record declaration");

    let work = CountedWork::default();
    let masks = Masks::new();
    let at = point_in_time::from_rfc3339("2026-12-13T00:00:00Z").expect("invariant: ts");
    let categories = ["books", "electronics", "home", "garden"];
    let raw: Vec<RecordData> = (0..record_count)
        .map(|i| {
            RecordData::of(&json!({
                "sku": format!("sku-{i}"),
                "category": categories[i % categories.len()],
                "price": 10 + (i % 200),
            }))
            .expect("invariant: record json")
        })
        .collect();
    let checked = datasets
        .check_pushed("items", raw, &work)
        .expect("invariant: check pushed");
    let provenance = RecordProvenance {
        request_id: "req-sql".to_owned(),
        tier: None,
        encoding: None,
        origin: None,
        clean_up_rules: None,
        wall: None,
        payment: None,
        certificate_exception: None,
        robots_txt: None,
        purpose: None,
        site_preferences: None,
        value_transforms: Vec::new(),
        unread_fields: Vec::new(),
    };
    let tx = conn.unchecked_transaction().expect("invariant: tx");
    commit(
        &tx,
        Committing {
            request_id: "req-sql",
            url: "https://shop.bench.test/items",
            at: &at,
            provenance: &provenance,
            masks: &masks,
            work: &work,
            index: false,
        },
        &checked,
    )
    .expect("invariant: commit records");
    tx.commit().expect("invariant: tx commit");
}

fn bench_sql_tab_sandbox(record_count: usize) -> Value {
    let dir = tempfile::tempdir().expect("invariant: sql-tab tempdir");
    let db_path = dir.path().join("run.sqlite");
    seed_sql_tab_run(&db_path, record_count);

    let opener_path = db_path.clone();
    let opener: OpenRun = Arc::new(move || {
        Connection::open_with_flags(&opener_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map(Some)
    });
    let sandbox = Sandbox::open(
        [("bench-run".to_owned(), opener)],
        SqlLimits {
            memory: 64 * 1024 * 1024,
            rows: 10_000,
        },
    )
    .expect("invariant: sql-tab sandbox opens");

    let t_agg = Instant::now();
    let agg = sandbox
        .query(
            "WITH parsed AS (
                SELECT json_extract_string(value, '$.category') AS category,
                       CAST(json_extract(value, '$.price') AS DOUBLE) AS price
                FROM records('bench-run')
                WHERE dataset = 'items'
             )
             SELECT category, COUNT(*) AS n, AVG(price) AS avg_price
             FROM parsed
             GROUP BY category
             ORDER BY category",
            Some(100),
        )
        .expect("invariant: CTE aggregation query succeeds");
    let agg_ms = t_agg.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(agg.rows.len(), 4, "SQL-tab must return all 4 categories");

    let t_scan = Instant::now();
    let scan = sandbox
        .query(
            "SELECT number, json_extract_string(value, '$.sku') AS sku
             FROM records('bench-run')
             WHERE dataset = 'items'
               AND CAST(json_extract(value, '$.price') AS INTEGER) >= 150
             ORDER BY number",
            Some(500),
        )
        .expect("invariant: filtered scan succeeds");
    let scan_ms = t_scan.elapsed().as_secs_f64() * 1_000.0;
    assert!(scan.total > 0, "filtered scan must match records");

    json!({
        "records": record_count,
        "cte_group_by": { "groups": agg.rows.len(), "ms": agg_ms },
        "filtered_scan": { "total_matched": scan.total, "returned": scan.rows.len(), "ms": scan_ms },
    })
}

fn bench_session_pool_escalation(domains: usize, rounds: usize) -> Value {
    let conn = Connection::open_in_memory().expect("invariant: in-memory sqlite");
    for stmt in SESSION_TABLES.statements {
        conn.execute_batch(stmt)
            .expect("invariant: session-pool tables");
    }
    let ladder = Ladder::build(
        &[
            LadderRung {
                kind: ProxyKind::Datacenter,
                rotatable: true,
            },
            LadderRung {
                kind: ProxyKind::Isp,
                rotatable: true,
            },
            LadderRung {
                kind: ProxyKind::Residential,
                rotatable: true,
            },
        ],
        Some(ProxyKind::Datacenter),
        None,
    );
    let mut pool = SessionPool::open(&conn, Entropy::seeded(77))
        .expect("invariant: session pool opens")
        .with_ladder(ladder);
    let settings = PoolSettings {
        max_size: 16,
        max_uses: 100,
        max_age: Duration::from_secs(3_600),
        max_error_score: 3,
        growth: Growth::OnDemand,
        session_concurrency: Some(4),
        affinity: Affinity::Host,
        trial_interval: Some(Duration::from_secs(60)),
    };
    let domain_keys: Vec<String> = (0..domains)
        .map(|d| format!("site-{d}.pool.test"))
        .collect();
    let base: SystemTime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    let started = Instant::now();
    let mut draws = 0_usize;
    let mut escalations = 0_usize;
    let mut rotations = 0_usize;
    for step in 0..rounds {
        let domain = &domain_keys[step % domains];
        let now = base + Duration::from_millis(u64::try_from(step).unwrap_or(0) * 50);
        let wanted = Wanted {
            domain_key: domain,
            host: domain,
            sends_from: SendsFrom::Transport,
        };
        let session = pool
            .draw(&PoolKey::Run, &wanted, &settings, now, || true)
            .expect("invariant: pool draws session");
        draws += 1;
        // Inject periodic IP blocks to force ladder climb + top-rung rotation.
        let effect = if step.is_multiple_of(7) {
            Effect::Blocked(BlockCause::IpBlock)
        } else {
            Effect::Success
        };
        match pool.settle(&session, domain, effect, &settings, now) {
            SettleOutcome::Escalated { .. } => escalations += 1,
            SettleOutcome::Rotated { .. } => rotations += 1,
            _ => {}
        }
    }
    let changes = pool.changes();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(draws, rounds);
    assert!(
        escalations > 0,
        "IP blocks must trigger real proxy ladder escalations"
    );
    assert!(
        rotations > 0,
        "continued IP blocks at top rung must trigger within-kind rotations"
    );

    json!({
        "domains": domains,
        "rounds": rounds,
        "draws": draws,
        "escalations": escalations,
        "rotations": rotations,
        "dirty_changes_empty": changes.is_empty(),
        "ms": elapsed_ms,
    })
}

fn main() {
    let smoke = std::env::args().skip(1).any(|arg| arg == "--smoke");
    let (warc_entries, sql_records, pool_domains, pool_rounds) = if smoke {
        (100, 1_000, 8, 250)
    } else {
        (1_000, 10_000, 32, 4_000)
    };

    let warc = bench_warc_gzip_ablation(warc_entries);
    let sql_tab = bench_sql_tab_sandbox(sql_records);
    let session_pool = bench_session_pool_escalation(pool_domains, pool_rounds);

    println!(
        "{}",
        json!({
            "suite": "goodfetch-foxhound-auxiliary",
            "warc_gzip_ablation": warc,
            "sql_tab_sandbox": sql_tab,
            "session_pool_escalation": session_pool,
        })
    );
}
