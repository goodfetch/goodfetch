//! On-demand multi-hour Collie browser soak (Spec `#4668`, `#4677`).
//!
//! Exercises continuous real-Chromium Page open, navigate, guarded locator
//! action, Main-content extraction, and teardown cycles against the local
//! Proving ground while sampling process-tree `sum(PSS)` and open file
//! descriptors. Stability is evaluated via the dual OLS 99% CI + Theil–Sen +
//! Mann–Kendall leak-slope evaluator with a zero-surviving-children check on
//! teardown.
//!
//! Marked `#[ignore = "on-demand soak"]` so `T1`, `T2`, and `nextest-t3` never
//! execute it un-isolated; run via `cargo run --bin xtask -- soak collie`.
#![expect(
    clippy::disallowed_methods,
    reason = "on-demand soak reads wall-clock duration, env overrides, and writes optional JSON report outside async workers"
)]

use std::time::{Duration, Instant};

use goodfetch_test_support::{
    LeakThresholds, ProvingGround, SoakSample, TestEnv, browser_cache, evaluate_soak,
    process_tree_open_fds, process_tree_sum_pss_bytes, surviving_descendants,
};
use serde_json::json;

/// Deterministic Proving ground seed for the Collie browser soak.
const SEED: u64 = 4677;

/// Default multi-hour soak duration (2 hours) when neither `GOODFETCH_SOAK_CYCLES`
/// nor `GOODFETCH_SOAK_DURATION_SECS` is overridden.
const DEFAULT_DURATION_SECS: u64 = 7200;

/// Minimum total cycles required so warmup + steady-state analysis has enough points.
const MIN_CYCLES: usize = 8;

/// Maximum time to wait for OS reaping of child Chromium processes after `engine.finish()`.
const REAP_WAIT: Duration = Duration::from_secs(2);

fn read_env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
}

fn read_env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok())
}

fn run_browser_cycle(
    engine: &mut goodfetch_test_client::Attached,
    rpc_id: &mut i64,
    cycle: usize,
    action_url: &str,
    extract_url: &str,
) {
    let mut next_id = || {
        let current = *rpc_id;
        *rpc_id += 1;
        current
    };

    let opened = engine.ask(
        next_id(),
        "run.new_page",
        &json!({ "run_id": "collie-browser-soak" }),
    );
    let page = crate::page::opened(&opened);

    let went_action = engine.ask(
        next_id(),
        "page.goto",
        &json!({ "page_id": page.page_id, "url": action_url }),
    );
    assert_eq!(
        went_action["result"]["response"]["status"],
        json!(200),
        "cycle {cycle}: action page.goto failed: {went_action}"
    );

    let clicked = engine.ask(
        next_id(),
        "locator.click",
        &json!({ "locator": { "page_id": page.page_id, "selector": "#target" } }),
    );
    assert!(
        clicked.get("result").is_some(),
        "cycle {cycle}: guarded locator.click failed: {clicked}"
    );

    let went_extract = engine.ask(
        next_id(),
        "page.goto",
        &json!({ "page_id": page.page_id, "url": extract_url }),
    );
    assert_eq!(
        went_extract["result"]["response"]["status"],
        json!(200),
        "cycle {cycle}: extraction page.goto failed: {went_extract}"
    );

    let extracted = engine.ask(
        next_id(),
        "page.formats",
        &json!({
            "page_id": page.page_id,
            "formats": { "markdown": { "content": "main" } },
        }),
    );
    let markdown = extracted["result"]["markdown"]
        .as_str()
        .unwrap_or_else(|| panic!("cycle {cycle}: missing main markdown: {extracted}"));
    assert!(
        !markdown.trim().is_empty(),
        "cycle {cycle}: extracted main markdown was empty"
    );

    let closed = engine.ask(next_id(), "page.close", &json!({ "page_id": page.page_id }));
    assert!(
        closed.get("result").is_some(),
        "cycle {cycle}: page.close failed: {closed}"
    );
}

/// On-demand multi-hour real-Chromium Collie browser soak evaluated with OLS 99% CI,
/// Theil–Sen median slope, and Mann–Kendall trend tests over steady-state `sum(PSS)`
/// and open handles.
#[test]
#[ignore = "on-demand soak"]
fn collie_browser_soak() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let cycle_limit = read_env_usize("GOODFETCH_SOAK_CYCLES");
    let duration_secs =
        read_env_u64("GOODFETCH_SOAK_DURATION_SECS").unwrap_or(DEFAULT_DURATION_SECS);
    let max_duration = Duration::from_secs(duration_secs);
    let target_cycles = cycle_limit.map(|n| n.max(MIN_CYCLES));

    let mut engine = crate::page::started(&env, &cache, &proving_ground, "collie-browser-soak");
    let engine_pid = engine.pid();

    let action_url = proving_ground.start_url("actionability/2").unwrap();
    let extract_url = proving_ground.url("extraction.test", "/markdown/mixed/product");

    let started = Instant::now();
    let mut samples = Vec::new();
    let mut rpc_id: i64 = 10;
    let mut cycle: usize = 0;

    loop {
        cycle += 1;
        run_browser_cycle(&mut engine, &mut rpc_id, cycle, &action_url, &extract_url);

        let pss_bytes = process_tree_sum_pss_bytes(engine_pid).unwrap();
        let open_handles = process_tree_open_fds(engine_pid).unwrap();
        samples.push(SoakSample {
            elapsed_seconds: started.elapsed().as_secs_f64(),
            sum_pss_bytes: pss_bytes,
            open_handles,
            sqlite_alloc_bytes: None,
            wal_bytes: None,
        });

        let reached_cycles = target_cycles.is_some_and(|limit| cycle >= limit);
        let reached_duration =
            target_cycles.is_none() && cycle >= MIN_CYCLES && started.elapsed() >= max_duration;
        if reached_cycles || reached_duration {
            break;
        }
    }

    let finished = engine.ask(
        rpc_id,
        "run.finish",
        &json!({ "run_id": "collie-browser-soak" }),
    );
    assert!(
        finished.get("result").is_some(),
        "run.finish failed: {finished}"
    );
    let (rest, exited) = engine.finish();
    assert!(rest.is_empty(), "unexpected trailing messages: {rest:?}");
    assert!(exited, "Collie exited non-zero");

    // Allow brief OS reaping of Chromium renderer helpers before checking survivors.
    let reap_start = Instant::now();
    let mut survivors = surviving_descendants(engine_pid, Some(env.home()));
    while !survivors.is_empty() && reap_start.elapsed() < REAP_WAIT {
        std::thread::sleep(Duration::from_millis(50));
        survivors = surviving_descendants(engine_pid, Some(env.home()));
    }

    let warmup = read_env_usize("GOODFETCH_SOAK_WARMUP_CYCLES")
        .unwrap_or_else(|| (samples.len() / 3).clamp(1, 5));
    let thresholds = LeakThresholds {
        warmup_samples: warmup.min(samples.len().saturating_sub(6)),
        max_pss_slope_bytes_per_min: 1024.0 * 1024.0,
        max_handle_slope_per_min: 4.0,
        trend_alpha: 0.01,
        max_peak_pss_bytes: Some(2 * 1024 * 1024 * 1024),
        max_wal_bytes: None,
    };

    let evaluation = evaluate_soak(&samples, &thresholds, &survivors).unwrap();
    let report_json = serde_json::to_string_pretty(&evaluation).unwrap();
    if let Ok(path) = std::env::var("GOODFETCH_SOAK_REPORT_PATH") {
        std::fs::write(&path, &report_json).unwrap();
    }
    assert!(
        evaluation.passed,
        "collie_browser_soak failed:\n{report_json}"
    );
}
