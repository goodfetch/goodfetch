//! Realistic on-demand Frontier benchmarks (Spec #4663 / Ticket #4706):
//! - Zipf host-distribution URL admission (`s = 1.0`) through `DomainQueues`
//!   and WAL SQLite `Invariants` + `admit`,
//! - Large XML sitemap parsing (plain and gzip) and entry admission via
//!   `goodfetch_frontier::sitemap::{read_file, admit_seed, read}`,
//! - Concurrent read-only SQLite readers querying committed snapshots while the
//!   writer admits batches into the WAL run file.
//!
//! Run smoke check:
//!   `cargo run -p goodfetch-frontier --example bench_frontier_realistic -- --smoke`
//! Run full workload:
//!   `cargo run --release -p goodfetch-frontier --example bench_frontier_realistic`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness reads wall-clock Instant and sets SQLite WAL pragmas (ADR 0071)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "on-demand benchmark harness coordinates concurrent reader threads via atomics outside loom scope (ADR 0060)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use flate2::Compression;
use flate2::write::GzEncoder;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::admission::{Ended, Gate, Placement, Waiting};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::response_limits::Limits as ResponseLimits;
use goodfetch_engine::run_state::PAGE_CACHE_KIB;
use goodfetch_frontier::sitemap::{self, ReadOptions};
use goodfetch_frontier::{
    BOUNDS_TABLES, Bounds, Candidate, Declared, DomainKeys, DomainQueues, Invariants, Narrowing,
    RULES_TABLES, SCOPE_TABLES, Scope, Url, VISITED_TABLES, admit,
};
use goodfetch_protocol::foxhound::frontier::{
    Enqueued, HttpMethod, LinkPattern, SitemapRule, SitemapSeed,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const QUEUE_BOUND: usize = 64;
const WRITE_BATCH: usize = 250;

struct Config {
    zipf_hosts: usize,
    zipf_urls: usize,
    sitemap_entries: usize,
    concurrent_readers: usize,
    concurrent_urls: usize,
}

impl Config {
    fn from_args() -> Self {
        let smoke = std::env::args().skip(1).any(|arg| arg == "--smoke");
        if smoke {
            Self {
                zipf_hosts: 256,
                zipf_urls: 4_000,
                sitemap_entries: 2_000,
                concurrent_readers: 4,
                concurrent_urls: 2_000,
            }
        } else {
            Self {
                zipf_hosts: 1_000,
                zipf_urls: 50_000,
                sitemap_entries: 25_000,
                concurrent_readers: 4,
                concurrent_urls: 20_000,
            }
        }
    }
}

fn create_frontier_tables(connection: &Connection) {
    connection
        .execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA cache_size = -{PAGE_CACHE_KIB};
             PRAGMA busy_timeout = 5000;"
        ))
        .expect("invariant: WAL pragmas succeed");
    for statement in VISITED_TABLES
        .statements
        .iter()
        .chain(SCOPE_TABLES.statements)
        .chain(BOUNDS_TABLES.statements)
        .chain(RULES_TABLES.statements)
        .chain(sitemap::TABLES.statements)
    {
        connection
            .execute_batch(statement)
            .expect("invariant: frontier table creation succeeds");
    }
}

/// Deterministic Zipf (`s = 1.0`) host rank sampler over `1..=hosts` using a
/// precomputed harmonic CDF and splitmix64 PRNG.
fn zipf_urls(hosts: usize, count: usize) -> Vec<String> {
    let mut cdf = Vec::with_capacity(hosts);
    let mut harmonic = 0.0_f64;
    for rank in 1..=hosts {
        let r = f64::from(u32::try_from(rank).unwrap_or(u32::MAX));
        harmonic += 1.0 / r;
        cdf.push(harmonic);
    }
    let mut state = 0x517C_C1B7_2722_0A95_u64;
    let mut urls = Vec::with_capacity(count);
    for idx in 0..count {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        // Convert top 53 bits into [0, 1).
        let unit = f64::from(u32::try_from(z >> 40).unwrap_or(0)) / f64::from(1_u32 << 24);
        let target = unit * harmonic;
        let rank = cdf.partition_point(|&c| c < target).min(hosts - 1) + 1;
        urls.push(format!("https://zipf-host-{rank}.test/items/{idx}"));
    }
    urls
}

fn bench_zipf_queues(urls: &[String]) -> f64 {
    let now = tokio::time::Instant::now();
    let started_queues = Instant::now();
    let mut queues = DomainQueues::new(DomainKeys::default(), QUEUE_BOUND, Entropy::seeded(7));
    let mut admitted_queue = 0_usize;
    let mut deferred = 0_usize;
    for (order, url) in urls.iter().enumerate() {
        let key = queues.key(url);
        let placement = queues.enqueue(Waiting {
            id: url.clone(),
            key,
            priority: i64::from(order % 5 == 0),
            order: i64::try_from(order).unwrap_or(i64::MAX),
            forefront: false,
            lane: 0,
        });
        if placement == Placement::Declined {
            deferred += 1;
        }
        while queues.waiting() >= QUEUE_BOUND {
            if let Some(req) = queues.admit(now) {
                queues.ended(&req.key, now, Ended::Done);
                admitted_queue += 1;
            } else {
                break;
            }
        }
    }
    while let Some(req) = queues.admit(now) {
        queues.ended(&req.key, now, Ended::Done);
        admitted_queue += 1;
    }
    let queues_ms = started_queues.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        admitted_queue + deferred,
        urls.len(),
        "every Zipf URL must either drain or be bounded by per-domain queue cap"
    );
    assert!(
        admitted_queue > QUEUE_BOUND,
        "Zipf hosts must span multiple distinct domain keys (admitted {admitted_queue})"
    );
    queues_ms
}

fn bench_zipf(hosts: usize, count: usize) -> Value {
    let urls = zipf_urls(hosts, count);
    let queues_ms = bench_zipf_queues(&urls);

    // 2. Exact WAL SQLite admission (first pass added, second pass duplicate).
    let dir = tempfile::tempdir().expect("invariant: tempdir");
    let db_path = dir.path().join("zipf.sqlite");
    let conn = Connection::open(&db_path).expect("invariant: open zipf db");
    create_frontier_tables(&conn);
    let invariants = Invariants::new(Scope::default(), Bounds::default())
        .expect("invariant: unbounded invariants");
    let policy = Policy::new(&["*"], &[] as &[&str]).expect("invariant: allow all");
    let get = HttpMethod::get();
    let declared = Declared {
        method: &get,
        body: None,
        key: None,
        keeps_fragment: false,
    };

    let started_first = Instant::now();
    let mut added = 0_usize;
    for chunk in urls.chunks(WRITE_BATCH) {
        let tx = conn.unchecked_transaction().expect("invariant: tx");
        for url in chunk {
            let answer = admit(
                &tx,
                &invariants,
                &policy,
                Candidate::Seed { url, declared },
                |_| {
                    added += 1;
                    Ok(added.to_string())
                },
            )
            .expect("invariant: admit zipf seed");
            assert!(
                matches!(answer, Enqueued::Added { .. }),
                "first pass Zipf URL must be Added: {answer:?}"
            );
        }
        tx.commit().expect("invariant: tx commit");
    }
    let first_pass_ms = started_first.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(added, count);

    let started_dup = Instant::now();
    let mut duplicates = 0_usize;
    for chunk in urls.chunks(WRITE_BATCH) {
        let tx = conn.unchecked_transaction().expect("invariant: dup tx");
        for url in chunk {
            let answer = admit(
                &tx,
                &invariants,
                &policy,
                Candidate::Seed { url, declared },
                |_| panic!("second pass must not add duplicate URL"),
            )
            .expect("invariant: admit duplicate");
            if matches!(answer, Enqueued::NotAdded { .. }) {
                duplicates += 1;
            }
        }
        tx.commit().expect("invariant: dup commit");
    }
    let duplicate_pass_ms = started_dup.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(duplicates, count);

    json!({
        "hosts": hosts,
        "urls": count,
        "domain_queues_ms": queues_ms,
        "first_pass_ms": first_pass_ms,
        "duplicate_pass_ms": duplicate_pass_ms,
    })
}

fn bench_large_sitemap(entries: usize) -> Value {
    let mut xml = String::with_capacity(entries * 160);
    xml.push_str(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
    );
    for idx in 0..entries {
        let _ = writeln!(
            xml,
            "  <url><loc>https://catalog.sitemap.test/products/{idx}</loc>\
             <lastmod>2026-12-01T12:00:00Z</lastmod><changefreq>daily</changefreq>\
             <priority>0.8</priority></url>"
        );
    }
    xml.push_str("</urlset>\n");

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(xml.as_bytes())
        .expect("invariant: gzip write");
    let gz_bytes = encoder.finish().expect("invariant: gzip finish");

    let sitemap_url = "https://catalog.sitemap.test/sitemap.xml";
    let limits = ResponseLimits::default();

    let t_plain = Instant::now();
    let plain_doc = sitemap::read_file(sitemap_url, xml.as_bytes(), limits)
        .expect("invariant: plain sitemap parses");
    let plain_parse_ms = t_plain.elapsed().as_secs_f64() * 1_000.0;

    let t_gz = Instant::now();
    let gz_doc = sitemap::read_file(
        "https://catalog.sitemap.test/sitemap.xml.gz",
        &gz_bytes,
        limits,
    )
    .expect("invariant: gzip sitemap parses");
    let gz_parse_ms = t_gz.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(plain_doc, gz_doc);

    let dir = tempfile::tempdir().expect("invariant: sitemap tempdir");
    let db_path = dir.path().join("sitemap.sqlite");
    let conn = Connection::open(&db_path).expect("invariant: open sitemap db");
    create_frontier_tables(&conn);
    let invariants = Invariants::new(Scope::default(), Bounds::default())
        .expect("invariant: unbounded invariants");
    let policy = Policy::new(&["*"], &[] as &[&str]).expect("invariant: allow all");

    let seed = SitemapSeed {
        sitemap: sitemap_url.to_owned(),
        rules: vec![SitemapRule {
            pattern: LinkPattern::glob("**/products/**"),
            label: "product".to_owned(),
        }],
    };
    let seeded = sitemap::admit_seed(&conn, &invariants, &policy, &seed, |_| {
        Ok("seed-1".to_owned())
    })
    .expect("invariant: seed sitemap");
    assert!(matches!(seeded, Enqueued::Added { .. }));

    let work = CountedWork::default();
    let mut next_id = 1_u64;
    let t_admit = Instant::now();
    let tx = conn.unchecked_transaction().expect("invariant: sitemap tx");
    let outcome = sitemap::read(
        &tx,
        &invariants,
        &policy,
        "seed-1",
        &plain_doc,
        ReadOptions::default(),
        &work,
        |_url, _adding| {
            next_id += 1;
            Ok(format!("entry-{next_id}"))
        },
    )
    .expect("invariant: sitemap read admits");
    tx.commit().expect("invariant: sitemap tx commit");
    let admit_ms = t_admit.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        usize::try_from(next_id - 1).unwrap_or(0),
        entries,
        "every sitemap entry must be admitted"
    );

    json!({
        "entries": entries,
        "xml_bytes": xml.len(),
        "gzip_bytes": gz_bytes.len(),
        "plain_parse_ms": plain_parse_ms,
        "gzip_parse_ms": gz_parse_ms,
        "admit_ms": admit_ms,
        "changed": outcome.changed,
    })
}

fn spawn_readonly_readers(
    db_path: &std::path::Path,
    reader_count: usize,
    done: &Arc<AtomicBool>,
    total_reads: &Arc<AtomicU64>,
    reader_errors: &Arc<AtomicU64>,
) -> Vec<std::thread::JoinHandle<i64>> {
    let mut handles = Vec::with_capacity(reader_count);
    for _ in 0..reader_count {
        let path = db_path.to_path_buf();
        let done_flag = Arc::clone(done);
        let reads = Arc::clone(total_reads);
        let errors = Arc::clone(reader_errors);
        handles.push(std::thread::spawn(move || {
            let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("invariant: read-only reader opens");
            conn.execute_batch("PRAGMA busy_timeout = 5000;")
                .expect("invariant: busy_timeout");
            let mut last_seen = 0_i64;
            while !done_flag.load(Ordering::Relaxed) {
                match conn.query_row("SELECT COUNT(*) FROM visited", [], |r| r.get::<_, i64>(0)) {
                    Ok(count) => {
                        assert!(
                            count >= last_seen,
                            "reader observed non-monotonic snapshot: {count} < {last_seen}"
                        );
                        last_seen = count;
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            last_seen
        }));
    }
    handles
}

fn bench_concurrent_readers(reader_count: usize, urls_count: usize) -> Value {
    let dir = tempfile::tempdir().expect("invariant: concurrent tempdir");
    let db_path = dir.path().join("concurrent.sqlite");
    let writer = Connection::open(&db_path).expect("invariant: open writer");
    create_frontier_tables(&writer);

    let invariants = Invariants::new(Scope::default(), Bounds::default())
        .expect("invariant: unbounded invariants");
    let policy = Policy::new(&["*"], &[] as &[&str]).expect("invariant: allow all");
    let get = HttpMethod::get();
    let declared = Declared {
        method: &get,
        body: None,
        key: None,
        keeps_fragment: false,
    };
    let base = Url::parse("https://reader-proof.test/").expect("invariant: base url");
    let seeded = admit(
        &writer,
        &invariants,
        &policy,
        Candidate::Seed {
            url: base.as_str(),
            declared,
        },
        |_| Ok("seed-0".to_owned()),
    )
    .expect("invariant: seed base");
    assert!(matches!(seeded, Enqueued::Added { .. }));

    let done = Arc::new(AtomicBool::new(false));
    let total_reads = Arc::new(AtomicU64::new(0));
    let reader_errors = Arc::new(AtomicU64::new(0));
    let handles =
        spawn_readonly_readers(&db_path, reader_count, &done, &total_reads, &reader_errors);

    let started = Instant::now();
    let mut added = 0_usize;
    for batch_start in (0..urls_count).step_by(WRITE_BATCH) {
        let batch_end = (batch_start + WRITE_BATCH).min(urls_count);
        let tx = writer
            .unchecked_transaction()
            .expect("invariant: writer tx");
        for idx in batch_start..batch_end {
            let link = format!("https://reader-proof.test/page/{idx}");
            let answer = admit(
                &tx,
                &invariants,
                &policy,
                Candidate::Enqueue {
                    url: &link,
                    base: &base,
                    from: &base,
                    declared,
                    narrowing: Narrowing::none(),
                    depth: 1,
                },
                |_| {
                    added += 1;
                    Ok(format!("item-{added}"))
                },
            )
            .expect("invariant: concurrent admit");
            assert!(matches!(answer, Enqueued::Added { .. }));
        }
        tx.commit().expect("invariant: writer tx commit");
    }
    let writer_ms = started.elapsed().as_secs_f64() * 1_000.0;
    done.store(true, Ordering::Relaxed);

    let mut max_seen = 0_i64;
    for handle in handles {
        let seen = handle.join().expect("invariant: reader thread joined");
        max_seen = max_seen.max(seen);
    }
    let errs = reader_errors.load(Ordering::Relaxed);
    assert_eq!(
        errs, 0,
        "concurrent readers must observe zero SQLite errors"
    );
    assert_eq!(added, urls_count);

    json!({
        "readers": reader_count,
        "writer_urls": urls_count,
        "writer_ms": writer_ms,
        "reader_queries": total_reads.load(Ordering::Relaxed),
        "reader_errors": errs,
        "max_snapshot_seen": max_seen,
    })
}

fn main() {
    let config = Config::from_args();
    let zipf = bench_zipf(config.zipf_hosts, config.zipf_urls);
    let sitemap = bench_large_sitemap(config.sitemap_entries);
    let concurrent = bench_concurrent_readers(config.concurrent_readers, config.concurrent_urls);
    println!(
        "{}",
        json!({
            "suite": "goodfetch-frontier-realistic",
            "zipf": zipf,
            "sitemap": sitemap,
            "concurrent_readers": concurrent,
        })
    );
}
