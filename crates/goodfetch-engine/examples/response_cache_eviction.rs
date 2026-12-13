//! On-demand Response Cache LRU eviction benchmark (Spec #4662 / ticket #4700).
//!
//! Pre-populates a real [`ResponseCache`] up to a tight `cache.max_size` bound,
//! performs fresh lookups to skew `used_at` timestamps across entries, and then
//! measures steady-state `store` latency as each new insert triggers
//! `ORDER BY used_at` eviction and on-disk body-file cleanup.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs disk-backed eviction loops under Valgrind and fast PR merge gates
//! remain unaffected.
#![expect(
    clippy::cast_precision_loss,
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand Response Cache eviction benchmark uses wall-clock timing, local Tokio runtime, and prints its JSON summary to stdout (ADR 0071)"
)]

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::response_cache::{
    Bounds, CacheRequest, Lookup, Partition, ResponseCache, ResponseHead,
};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use serde_json::json;
use url::Url;

struct Options {
    prefill: usize,
    evicting_stores: usize,
    body_bytes: usize,
}

fn parse_options() -> Options {
    let mut prefill = 1_000_usize;
    let mut evicting_stores = 400_usize;
    let mut body_bytes = 4 * 1024;
    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--smoke" => {
                prefill = 120;
                evicting_stores = 60;
                body_bytes = 2 * 1024;
            }
            "--prefill" => {
                prefill = iter
                    .next()
                    .expect("--prefill requires a value")
                    .parse()
                    .expect("--prefill must be a positive integer");
            }
            "--evicting-stores" => {
                evicting_stores = iter
                    .next()
                    .expect("--evicting-stores requires a value")
                    .parse()
                    .expect("--evicting-stores must be a positive integer");
            }
            "--body-bytes" => {
                body_bytes = iter
                    .next()
                    .expect("--body-bytes requires a value")
                    .parse()
                    .expect("--body-bytes must be a positive integer");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(prefill >= 8, "--prefill must be >= 8");
    assert!(evicting_stores > 0, "--evicting-stores must be > 0");
    assert!(body_bytes >= 64, "--body-bytes must be >= 64");
    Options {
        prefill,
        evicting_stores,
        body_bytes,
    }
}

fn request_for(index: usize) -> CacheRequest {
    let url = Url::parse(&format!("https://cache-bench.test/assets/item-{index}"))
        .expect("invariant: synthetic cache URL parses");
    CacheRequest::new(
        "GET",
        &url,
        &[("accept".to_owned(), "text/html".to_owned())],
        Bytes::new(),
    )
}

fn unique_body(index: usize, size: usize) -> Bytes {
    let mut buf = format!("entry-{index:08}:").into_bytes();
    buf.resize(size, b'a' + u8::try_from(index % 26).unwrap_or(0));
    Bytes::from(buf)
}

fn cache_head() -> ResponseHead {
    ResponseHead {
        status: 200,
        headers: vec![
            ("content-type".to_owned(), "text/html".to_owned()),
            ("cache-control".to_owned(), "max-age=86400".to_owned()),
        ],
    }
}

async fn prefill_and_skew(
    cache: &ResponseCache,
    partition: &Partition,
    head: &ResponseHead,
    opts: &Options,
    base_time: SystemTime,
) -> (SystemTime, usize) {
    for i in 0..opts.prefill {
        let req = request_for(i);
        let now = base_time + Duration::from_secs(u64::try_from(i).unwrap_or(0));
        let stored = cache
            .store(
                partition,
                &req,
                head,
                unique_body(i, opts.body_bytes),
                None,
                now,
            )
            .await;
        assert!(stored, "invariant: prefill store succeeds");
    }

    // Touch recent entries via lookups to skew `used_at` ordering before
    // steady-state eviction begins.
    let touch_time =
        base_time + Duration::from_secs(u64::try_from(opts.prefill + 10).unwrap_or(10));
    let mut pre_hits = 0_usize;
    for i in (opts.prefill.saturating_sub(opts.prefill / 4))..opts.prefill {
        let req = request_for(i);
        if matches!(
            cache.lookup(partition, &req, touch_time).await,
            Lookup::Fresh(_)
        ) {
            pre_hits += 1;
        }
    }
    (touch_time, pre_hits)
}

async fn run_eviction_benchmark(opts: &Options) -> serde_json::Value {
    let dir = tempfile::tempdir().expect("invariant: OS provides temporary folder");
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    // Cap cache size around half the prefill volume plus index headroom so
    // every measured store forces SQLite `ORDER BY used_at` eviction.
    let max_size = u64::try_from((opts.prefill / 2) * opts.body_bytes + 256 * 1024)
        .expect("invariant: max_size fits in u64");
    let cache = ResponseCache::of(
        dir.path().join("response-cache"),
        None,
        Arc::clone(&owner),
        CountedWork::default(),
    )
    .bounded(Bounds {
        max_size,
        max_age_ceiling: Duration::from_hours(24),
    });

    let partition = Partition::default();
    let head = cache_head();
    let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let (touch_time, pre_hits) = prefill_and_skew(&cache, &partition, &head, opts, base_time).await;

    let mut samples_us = Vec::with_capacity(opts.evicting_stores);
    let phase_start = Instant::now();
    for offset in 0..opts.evicting_stores {
        let id = opts.prefill + offset;
        let req = request_for(id);
        let now = touch_time + Duration::from_secs(u64::try_from(offset + 1).unwrap_or(1));
        let t0 = Instant::now();
        let stored = cache
            .store(
                &partition,
                &req,
                &head,
                unique_body(id, opts.body_bytes),
                None,
                now,
            )
            .await;
        assert!(stored, "invariant: evicting store succeeds");
        samples_us.push(u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX));
    }
    let phase_elapsed = phase_start.elapsed();

    // Confirm oldest prefill entry was evicted by LRU ordering.
    let oldest_evicted = matches!(
        cache
            .lookup(
                &partition,
                &request_for(0),
                touch_time
                    + Duration::from_secs(u64::try_from(opts.evicting_stores + 2).unwrap_or(2)),
            )
            .await,
        Lookup::Miss
    );
    assert!(
        oldest_evicted,
        "oldest entry must be evicted under max_size"
    );

    drop(cache);
    let owner = Arc::try_unwrap(owner).expect("invariant: last TaskOwner handle");
    owner.wait().await;

    samples_us.sort_unstable();
    let len = samples_us.len();
    let pick = |pct: usize| samples_us[((len - 1) * pct) / 100];
    let stores_per_sec = opts.evicting_stores as f64 / phase_elapsed.as_secs_f64().max(1e-9);

    json!({
        "benchmark": "response-cache-eviction",
        "prefill": opts.prefill,
        "evicting_stores": opts.evicting_stores,
        "body_bytes": opts.body_bytes,
        "max_size_bytes": max_size,
        "pre_hits": pre_hits,
        "oldest_evicted": oldest_evicted,
        "total_ms": phase_elapsed.as_secs_f64() * 1_000.0,
        "stores_per_sec": stores_per_sec,
        "store_latency_us": {
            "p50": pick(50),
            "p95": pick(95),
            "p99": pick(99),
            "max": samples_us[len - 1],
        }
    })
}

fn main() {
    let opts = parse_options();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: multi-thread tokio runtime builds");

    let report = runtime.block_on(run_eviction_benchmark(&opts));
    println!("{report}");
}
