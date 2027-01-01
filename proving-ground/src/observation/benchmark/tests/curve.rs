//! The 1,000-page crawl's admission and response milestones (ADR 0138).

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::time::Duration;

use serde_json::Value;

use super::super::BenchmarkCounters;

const HOST: &str = "realistic.localhost";

fn snapshot(counters: &BenchmarkCounters) -> Value {
    let document: Value = serde_json::from_slice(&counters.document()).expect("benchmark counters");
    document["hosts"][HOST].clone()
}

fn pages(counters: &BenchmarkCounters, range: RangeInclusive<u16>) {
    for page in range {
        let target = format!("/sites/1000/{page}");
        let _active = counters.begin(HOST, "GET", &target);
        counters.record(HOST, "GET", &target, 200, 0, 0);
    }
}

fn paused() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused runtime")
}

#[test]
fn steady_span_starts_at_document_100_and_stops_at_document_900() {
    paused().block_on(async {
        let counters = BenchmarkCounters::new(&BTreeMap::from([(HOST.to_owned(), None)]));
        counters.record(HOST, "GET", "/sites/1000/moved/7", 301, 0, 0);
        counters.record(HOST, "GET", "/sites/1000/1", 500, 0, 0);
        counters.record(HOST, "HEAD", "/sites/1000/1", 200, 0, 0);
        counters.record(HOST, "GET", "/sites/10000/1", 200, 0, 0);
        counters.record(HOST, "GET", "/robots.txt", 200, 0, 0);
        pages(&counters, 1..=99);
        tokio::time::advance(Duration::from_micros(1_001)).await;
        pages(&counters, 100..=100);
        tokio::time::advance(Duration::from_micros(4_000)).await;
        pages(&counters, 101..=899);
        assert!(snapshot(&counters).get("steady_span_micros").is_none());
        tokio::time::advance(Duration::from_micros(2_789)).await;
        pages(&counters, 900..=900);
        assert_eq!(snapshot(&counters)["steady_span_micros"], 6_789);
        tokio::time::advance(Duration::from_micros(3_456)).await;
        pages(&counters, 901..=1000);
        assert_eq!(snapshot(&counters)["steady_span_micros"], 6_789);
    });
}

#[test]
fn reset_drops_both_milestones_and_restarts_the_document_count() {
    paused().block_on(async {
        let counters = BenchmarkCounters::new(&BTreeMap::from([(HOST.to_owned(), None)]));
        pages(&counters, 1..=100);
        tokio::time::advance(Duration::from_micros(1_234)).await;
        pages(&counters, 101..=1000);
        assert_eq!(snapshot(&counters)["steady_span_micros"], 1_234);

        counters.reset();
        counters.record(HOST, "GET", "/robots.txt", 200, 0, 0);
        let clean = snapshot(&counters);
        assert!(clean.get("first_request_unix_micros").is_none());
        assert!(clean.get("steady_span_micros").is_none());
        pages(&counters, 1..=100);
        tokio::time::advance(Duration::from_micros(5_678)).await;
        pages(&counters, 101..=900);
        assert_eq!(snapshot(&counters)["steady_span_micros"], 5_678);
    });
}

#[test]
fn a_submicrosecond_span_is_unusable() {
    paused().block_on(async {
        let counters = BenchmarkCounters::new(&BTreeMap::from([(HOST.to_owned(), None)]));
        pages(&counters, 1..=100);
        tokio::time::advance(Duration::from_nanos(999)).await;
        pages(&counters, 101..=900);
        assert!(snapshot(&counters).get("steady_span_micros").is_none());
    });
}

#[test]
fn first_request_is_admission_even_while_the_seed_response_is_pending() {
    let counters = BenchmarkCounters::new(&BTreeMap::from([(HOST.to_owned(), None)]));
    let seed = counters.begin(HOST, "GET", "/sites/1000/1");
    let first = snapshot(&counters)["first_request_unix_micros"]
        .as_u64()
        .expect("seed admitted");
    drop(seed);
    counters.record(HOST, "GET", "/sites/1000/1", 200, 0, 0);
    let _next = counters.begin(HOST, "GET", "/sites/1000/2");
    assert_eq!(snapshot(&counters)["first_request_unix_micros"], first);
}

#[rstest::rstest]
#[case::probe("HEAD", "/sites/1000/1")]
#[case::redirect("GET", "/sites/1000/moved/7")]
#[case::robot("GET", "/robots.txt")]
#[case::other_size("GET", "/sites/10000/1")]
#[case::out_of_range("GET", "/sites/1000/1001")]
#[case::not_a_page("GET", "/sites/1000/0")]
#[case::query("GET", "/sites/1000/1?probe")]
fn first_request_excludes_non_documents(#[case] method: &str, #[case] target: &str) {
    let counters = BenchmarkCounters::new(&BTreeMap::from([(HOST.to_owned(), None)]));
    let _active = counters.begin(HOST, method, target);
    counters.record(HOST, method, target, 200, 0, 0);
    assert!(
        snapshot(&counters)
            .get("first_request_unix_micros")
            .is_none()
    );
}
