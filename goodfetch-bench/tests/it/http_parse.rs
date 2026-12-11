//! End-to-end CLI tests for `http-fetch` and `parse-extract` Layer 1 brick
//! families (#4164), parameterized with `rstest` named cases.

use goodfetch_bench::schema::{CallgrindAggregation, TrialMode};
use goodfetch_bench::types::ExecutionClass;
use rstest::rstest;

use crate::run_and_parse;

#[rstest]
#[case::h1_reuse("http-fetch/h1-reuse", 8)]
#[case::h2_loopback("http-fetch/h2-loopback", 8)]
#[case::tls_h2_loopback("http-fetch/tls-h2-loopback", 8)]
#[case::pool_scaling_non_multiple("http-fetch/pool-scaling", 10)]
#[case::decode_plain("http-fetch/decode-plain", 8)]
#[case::decode_gzip("http-fetch/decode-gzip", 8)]
#[case::decode_br("http-fetch/decode-br", 8)]
#[case::decode_zstd("http-fetch/decode-zstd", 8)]
#[case::decode_odd_charsets("http-fetch/decode-odd-charsets", 8)]
fn http_fetch_brick_runs_in_counted_mode(#[case] target: &str, #[case] scale: u64) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_eq!(counted.trials[0].units_completed, scale);

    if target == "http-fetch/tls-h2-loopback" {
        assert_eq!(
            counted.trials[0]
                .extra
                .get("alpn")
                .and_then(serde_json::Value::as_str),
            Some("h2")
        );
    }
    if target == "http-fetch/decode-zstd" {
        let compressed = counted.trials[0]
            .extra
            .get("compressed_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(u64::MAX);
        let raw = counted.trials[0]
            .extra
            .get("raw_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        assert!(compressed < raw, "real zstd must compress below raw bytes");
    }
    if target == "http-fetch/decode-odd-charsets" {
        assert!(
            counted.trials[0]
                .extra
                .get("bom_overrides_verified")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
                > 0
        );
    }
}

#[test]
fn http_fetch_runs_in_wall_mode() {
    let wall = run_and_parse(&[
        "micro",
        "http-fetch/tls-h2-loopback",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "16",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(!wall.publishable);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[rstest]
#[case::lol_html_stream("parse-extract/lol-html-stream", 4, 4)]
#[case::dom_query_tree("parse-extract/dom-query-tree", 4, 4)]
#[case::adblock_cleanup("parse-extract/adblock-cleanup", 4, 4)]
#[case::adblock_host_cache("parse-extract/adblock-host-cache", 4, 8)]
#[case::dom_smoothie("parse-extract/dom-smoothie", 4, 4)]
#[case::rs_trafilatura("parse-extract/rs-trafilatura", 4, 4)]
#[case::serialize_html_md("parse-extract/serialize-html-md", 4, 4)]
fn parse_extract_brick_runs_in_counted_mode(
    #[case] target: &str,
    #[case] scale: u64,
    #[case] expected_units: u64,
) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials.len(), 1);
    assert_eq!(counted.trials[0].units_completed, expected_units);

    if target == "parse-extract/adblock-cleanup" {
        let work = &counted.trials[0]
            .counted
            .as_ref()
            .expect("counted")
            .counted_work;
        assert!(
            work.value()
                .and_then(|m| m.get("F1.rule_list_builds"))
                .copied()
                .unwrap_or(0)
                > 0,
            "real FilterLists cleanup must record F1.rule_list_builds: {work:?}"
        );
    }
    if target == "parse-extract/adblock-host-cache" {
        let hit = counted.trials[0]
            .extra
            .get("hit_rule_list_builds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let miss = counted.trials[0]
            .extra
            .get("miss_rule_list_builds")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        assert!(
            miss > hit,
            "uncached host_cache=0 must build more rule lists ({miss}) than bounded cache ({hit})"
        );
    }
}

#[test]
fn parse_extract_runs_wall_and_adblock_median_of_3_when_valgrind_available() {
    let wall = run_and_parse(&[
        "micro",
        "parse-extract/dom-smoothie",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "4",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);

    let adblock_counted = run_and_parse(&[
        "micro",
        "parse-extract/adblock-cleanup",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--scale",
        "2",
    ]);
    let metrics = adblock_counted.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    if let Some(cg) = metrics.callgrind.as_ref() {
        assert_eq!(cg.aggregation, CallgrindAggregation::MedianOf3);
        assert_eq!(cg.runs, 3);
        assert_eq!(cg.raw_ir_samples.len(), 3);
        assert!(cg.ir > 0);
    }
}
