//! The Daemon soak (ADR 0134, TESTING.md's Memory at scale): one Daemon of
//! Foxhound's executable runs 40 consecutive code-free HTTP crawls of the
//! Proving ground's `scale.test` items, and a line fitted by least squares
//! to its live heap after each of crawls 26 to 40, once warm, climbs at
//! most 32 KiB a crawl, about 110 bytes a page. A leak per crawl, such as a
//! cache that never evicts or a registry that keeps each ended Run's
//! report, raises it crawl after crawl, wherever in those fifteen crawls it
//! starts; a slope in bytes gives one verdict on any machine.
//!
//! The live heap, not the private memory the operating system sees: the
//! bytes the Daemon's own allocations hold, as its executable's allocator
//! counts them, which `daemon.status` answers (#1734). The allocator keeps
//! pages it freed, per thread and by the megabyte, so the private memory of
//! a Daemon with no leak swung by up to 25 MiB over these crawls and
//! climbed up to 1.4 MiB a crawl, while its live heap stayed flat (#1729's
//! heap profiles): a slope or ratio of private memory either fails clean
//! runs or misses a leak of #1729's size, about 110 KB a Run. The live heap
//! of clean runs climbs a few KiB a crawl, the bound sits far above that,
//! and a planted leak of 110 KB a Run climbs about 110 KiB a crawl, over
//! three times the bound (ADR 0134's note gives the runs). The private
//! memory after each crawl is read too, and a failure prints it beside the
//! heap. The crawls before the 26th are left out as warm-up, as when the
//! soak read private memory, whose growth stopped about crawl 22 (fix-queue
//! 128).
//!
//! Each crawl fetches 300 pages, not 1,000, and the crawl count never
//! drops. The 40 crawls run alone, in the Pre-merge suite as in Release,
//! and took 38 to 48 s in the local test profile, under load or pinned to
//! one or two cores, against the five-minute kill (#1733, ADR 0134's
//! note). Up to 8 requests are in flight
//! on the Proving ground at once. The Runs' stores sit on a memory file
//! system, which no busy disk slows. The pages fetched are counted on the
//! Proving ground (`GET /requests-of-the-case`), since the record of
//! 12,000 requests is too large to read whole (#2682). The Memory
//! allowance is pinned far above the expected peak, so the Resource
//! governor never sheds load here (ADR 0040). The test declares no
//! Feature: it is spec #327's own check (#325, Out of Scope).

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_test_client::DaemonClient;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DAEMON_DEADLINE, Daemon, LeakThresholds, ProvingGround, SoakEvaluation,
    SoakSample, TestEnv, browser_cache, evaluate_soak, private_resident_bytes_of,
    process_tree_open_fds, process_tree_sum_pss_bytes, sqlite_wal_bytes, surviving_descendants,
};
use serde_json::{Value, json};

use crate::fetch_tiers::settings;
use crate::on_the_daemon;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// The Proving ground's seed.
const SEED: u64 = 1573;

/// How many crawls the one Daemon runs.
const CRAWLS: usize = 40;

/// The crawls, numbered from 1, whose live heap a line is fitted to: every
/// crawl once the Daemon is warm.
const FITTED: std::ops::RangeInclusive<usize> = 26..=CRAWLS;

/// The steepest that line may climb, in bytes a crawl: 32 KiB, far above
/// clean runs' few KiB and under a third of a leak of 110 KB a Run (the
/// module's comment).
const MOST_GROWTH_A_CRAWL: i128 = 32 * 1024;

/// How many `scale.test` items each crawl fetches.
const PAGES: u64 = 300;

/// A Memory allowance of 64 GiB, far above a crawl's few hundred MiB, so
/// no crawl is under pressure (ADR 0040).
const ALLOWANCE: &str = "governor.memory_allowance = 68719476736\n";

/// Fails on any handler request: a code-free crawl sends none.
fn no_handler(handle: &Value) -> Option<Value> {
    panic!("a code-free crawl sent {handle}")
}

/// Runs the code-free crawl `run_id` of [`PAGES`] `scale.test` items over
/// `connection` and waits for it to end, answering its finished report.
fn crawl(connection: &mut DaemonClient, proving_ground: &ProvingGround, run_id: &str) -> Value {
    let seeds: Vec<Value> = (1..=PAGES)
        .map(|item| {
            json!({ "url": proving_ground.url("scale.test", &format!("/items/{item}")), "label": "item" })
        })
        .collect();
    let started = connection.call_handling(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "labels": { "item": {} },
            "datasets": [],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "settings": settings(
                proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                }),
            ),
        }),
        &mut no_handler,
    );
    assert!(started.get("result").is_some(), "{started}");
    connection.call_handling(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut no_handler,
    )
}

/// The Daemon's live heap, as its `daemon.status` over `connection`
/// answers it.
fn live_heap(connection: &mut DaemonClient) -> u64 {
    let status = connection.call_handling("status", "daemon.status", &json!({}), &mut no_handler);
    status["result"]["heap"]
        .as_u64()
        .unwrap_or_else(|| panic!("the Daemon answered no live heap: {status}"))
}

/// The slope of the least-squares line through the live heap `after`
/// holds for the crawls `crawls`, numbered from 1, in bytes a crawl,
/// rounded toward zero.
fn slope_of(after: &[u64], crawls: std::ops::RangeInclusive<usize>) -> i128 {
    let points: Vec<(i128, i128)> = crawls
        .map(|crawl| (i128::try_from(crawl).unwrap(), i128::from(after[crawl - 1])))
        .collect();
    let count = i128::try_from(points.len()).unwrap();
    let total: i128 = points.iter().map(|(crawl, _)| crawl).sum();
    // Each crawl's distance from the mean crawl, times `count`, so that the
    // arithmetic stays in integers: the slope is the sum of each distance
    // times its heap over the sum of each distance times its crawl.
    let distance = |crawl: i128| count * crawl - total;
    let rise: i128 = points
        .iter()
        .map(|(crawl, held)| distance(*crawl) * held)
        .sum();
    let run: i128 = points
        .iter()
        .map(|(crawl, _)| distance(*crawl) * crawl)
        .sum();
    rise / run
}

#[test]
fn forty_crawls_of_one_daemon_keep_its_live_heap_flat_once_warm() {
    let env = TestEnv::in_memory();
    env.user_configuration(ALLOWANCE);
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let mut connection = on_the_daemon(&daemon);

    let mut lifecycles = Vec::new();
    let (mut heap, mut private) = (Vec::new(), Vec::new());
    for number in 1..=CRAWLS {
        let report = crawl(&mut connection, &proving_ground, &format!("soak-{number}"));
        lifecycles.push(report["result"]["lifecycle"].clone());
        heap.push(live_heap(&mut connection));
        private.push(private_resident_bytes_of(daemon.pid()).unwrap());
    }
    let fetched = proving_ground.requests_of_the_case("scale.test").unwrap();
    drop(connection);
    daemon.stop(&env).unwrap();

    assert_eq!(
        (lifecycles, fetched),
        (
            vec![json!("finished"); CRAWLS],
            u64::try_from(CRAWLS).unwrap() * PAGES
        )
    );
    let slope = slope_of(&heap, FITTED);
    assert!(
        slope <= MOST_GROWTH_A_CRAWL,
        "the Daemon's live heap climbed {slope} bytes a crawl over crawls {FITTED:?}, more than {MOST_GROWTH_A_CRAWL}; its live heap after each crawl: {heap:?}; its private memory: {private:?}"
    );
}

/// Deterministic Proving ground seed for the disk-backed mixed HTTP + rendered soak.
const DISK_SOAK_SEED: u64 = 4678;

/// Tight 1 GiB Memory allowance for the disk-backed mixed soak (not 64 GiB).
const DISK_SOAK_MEMORY_ALLOWANCE: &str = "governor.memory_allowance = 1073741824\n";

/// Default multi-hour soak duration (2 hours) when neither `GOODFETCH_SOAK_CYCLES`
/// nor `GOODFETCH_SOAK_DURATION_SECS` is overridden.
const DEFAULT_DISK_SOAK_DURATION_SECS: u64 = 7200;

/// Minimum total cycles required so warmup + steady-state analysis has enough points.
const MIN_DISK_SOAK_CYCLES: usize = 6;

/// Maximum time to wait for OS reaping of child Chromium processes after `daemon.stop()`.
const REAP_WAIT: Duration = Duration::from_secs(2);

struct DiskSoakConfig {
    target_cycles: Option<usize>,
    max_duration: Duration,
    warmup_cycles: Option<usize>,
    http_pages_per_cycle: u64,
    rendered_pages_per_cycle: u64,
    max_peak_pss_bytes: u64,
    max_wal_bytes: u64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "on-demand soak reads env overrides for duration and cycle counts outside async workers"
)]
fn read_env_usize(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
}

#[expect(
    clippy::disallowed_methods,
    reason = "on-demand soak reads env overrides for duration and cycle counts outside async workers"
)]
fn read_env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
}

/// Runs one mixed HTTP (`scale.test`) + rendered (`rendered.test`) code-free crawl
/// on the disk-backed Foxhound Daemon and returns its finished report.
fn mixed_crawl(
    connection: &mut DaemonClient,
    proving_ground: &ProvingGround,
    run_id: &str,
    http_pages: u64,
    rendered_pages: u64,
) -> Value {
    let mut seeds: Vec<Value> = (1..=http_pages)
        .map(|item| {
            json!({
                "url": proving_ground.url("scale.test", &format!("/items/{item}")),
                "label": "http_item",
            })
        })
        .collect();
    for page in 0..rendered_pages {
        let path = if page == 0 {
            "/feed".to_owned()
        } else {
            format!("/feed?page={page}")
        };
        seeds.push(json!({
            "url": proving_ground.url("rendered.test", &path),
            "label": "rendered_page",
        }));
    }

    let started = connection.call_handling(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "labels": {
                "http_item": {
                    "settings": { "fetch": { "tier": "http" } },
                },
                "rendered_page": {
                    "settings": { "fetch": { "tier": "browser" } },
                },
            },
            "datasets": [],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "settings": settings(
                proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0, "concurrency": 4 } },
                    "session": { "pool": { "max_size": 1 } },
                }),
            ),
        }),
        &mut no_handler,
    );
    assert!(
        started.get("result").is_some(),
        "mixed crawl.start failed for {run_id}: {started}"
    );
    connection.call_handling(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut no_handler,
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "on-demand disk soak reads wall-clock duration and sleeps briefly while OS reaps Chromium children"
)]
fn run_disk_soak(config: &DiskSoakConfig) -> SoakEvaluation {
    // Real filesystem-backed home (not `TestEnv::in_memory()`).
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let env = env.with_variable(BROWSERS_PATH_VARIABLE, cache.to_str().unwrap());
    env.user_configuration(DISK_SOAK_MEMORY_ALLOWANCE);

    let proving_ground = ProvingGround::start(&env, DISK_SOAK_SEED).unwrap();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let daemon_pid = daemon.pid();
    let mut connection = on_the_daemon(&daemon);

    let started = Instant::now();
    let mut samples = Vec::new();
    let mut cycle: usize = 0;

    loop {
        cycle += 1;
        let run_id = format!("disk-soak-{cycle}");
        let report = mixed_crawl(
            &mut connection,
            &proving_ground,
            &run_id,
            config.http_pages_per_cycle,
            config.rendered_pages_per_cycle,
        );
        assert_eq!(
            report["result"]["lifecycle"],
            json!("finished"),
            "cycle {cycle}: mixed disk soak crawl did not finish: {report}"
        );

        let sum_pss_bytes = process_tree_sum_pss_bytes(daemon_pid).unwrap();
        let open_handles = process_tree_open_fds(daemon_pid).unwrap();
        let daemon_live_heap = live_heap(&mut connection);
        let wal_bytes = sqlite_wal_bytes(env.home());
        samples.push(SoakSample {
            elapsed_seconds: started.elapsed().as_secs_f64(),
            sum_pss_bytes,
            open_handles,
            sqlite_alloc_bytes: Some(daemon_live_heap),
            wal_bytes: Some(wal_bytes),
        });

        let reached_cycles = config.target_cycles.is_some_and(|limit| cycle >= limit);
        let reached_duration = config.target_cycles.is_none()
            && cycle >= MIN_DISK_SOAK_CYCLES
            && started.elapsed() >= config.max_duration;
        if reached_cycles || reached_duration {
            break;
        }
    }

    let expected_http = u64::try_from(cycle).unwrap() * config.http_pages_per_cycle;
    let fetched_http = proving_ground.requests_of_the_case("scale.test").unwrap();
    assert!(
        fetched_http >= expected_http,
        "expected at least {expected_http} HTTP scale.test requests across {cycle} cycles, saw {fetched_http}"
    );
    let expected_rendered = u64::try_from(cycle).unwrap() * config.rendered_pages_per_cycle;
    let fetched_rendered = proving_ground
        .requests_of_the_case("rendered.test")
        .unwrap();
    assert!(
        fetched_rendered >= expected_rendered,
        "expected at least {expected_rendered} rendered.test browser requests across {cycle} cycles, saw {fetched_rendered}"
    );

    // Confirm real mixed HTTP + browser tier execution in cycle 1's Provenance trace.
    let provenance_path = goodfetch_test_client::HomeLayout::of(env.home())
        .run_folder("disk-soak-1")
        .join(goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    let provenance_text = std::fs::read_to_string(&provenance_path).unwrap();
    let has_http_tier = provenance_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|entry| entry["action"] == "fetch_tier" && entry["tier"] == "http");
    let has_browser_tier = provenance_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|entry| entry["action"] == "fetch_tier" && entry["tier"] == "browser");
    assert!(
        has_http_tier && has_browser_tier,
        "expected both HTTP and browser fetch_tier entries in disk-soak-1 provenance (http={has_http_tier}, browser={has_browser_tier})"
    );

    drop(connection);
    daemon.stop(&env).unwrap();

    let reap_start = Instant::now();
    let mut survivors = surviving_descendants(daemon_pid, Some(env.home()));
    while !survivors.is_empty() && reap_start.elapsed() < REAP_WAIT {
        std::thread::sleep(Duration::from_millis(50));
        survivors = surviving_descendants(daemon_pid, Some(env.home()));
    }

    let warmup = config
        .warmup_cycles
        .unwrap_or_else(|| (samples.len() / 3).clamp(1, 5));
    let thresholds = LeakThresholds {
        warmup_samples: warmup.min(samples.len().saturating_sub(3)),
        max_pss_slope_bytes_per_min: 2.0 * 1024.0 * 1024.0,
        max_handle_slope_per_min: 4.0,
        trend_alpha: 0.01,
        max_peak_pss_bytes: Some(config.max_peak_pss_bytes),
        max_wal_bytes: Some(config.max_wal_bytes),
    };

    evaluate_soak(&samples, &thresholds, &survivors).unwrap()
}

/// Bounded smoke verification of the disk-backed mixed HTTP + rendered Foxhound
/// soak harness: runs 6 short mixed cycles on real disk storage, captures full
/// process-tree `sum(PSS)`, live heap, WAL size, open handles, and zero surviving
/// children, and verifies structured OLS 99% CI + Theil–Sen / Mann–Kendall metrics.
#[test]
fn foxhound_disk_soak_bounded_smoke() {
    let evaluation = run_disk_soak(&DiskSoakConfig {
        target_cycles: Some(6),
        max_duration: Duration::from_secs(120),
        warmup_cycles: Some(2),
        http_pages_per_cycle: 8,
        rendered_pages_per_cycle: 1,
        max_peak_pss_bytes: 1536 * 1024 * 1024,
        max_wal_bytes: 128 * 1024 * 1024,
    });
    let report_json = serde_json::to_string_pretty(&evaluation).unwrap();
    assert!(
        evaluation.passed,
        "foxhound_disk_soak_bounded_smoke failed:\n{report_json}"
    );
    assert_eq!(evaluation.warmup_discarded, 2);
    assert_eq!(evaluation.steady_state_samples, 4);
    assert!(evaluation.peak_pss_bytes > 0);
    assert!(evaluation.peak_sqlite_alloc_bytes.is_some());
    assert!(evaluation.peak_wal_bytes.is_some());
    assert_eq!(evaluation.surviving_children, []);
    assert!(evaluation.pss_trend.ols_slope_per_min.is_finite());
    assert!(evaluation.pss_trend.theil_sen_slope_per_min.is_finite());
    assert!(evaluation.pss_trend.mann_kendall_p_increasing.is_finite());
}

/// On-demand multi-hour disk-backed mixed HTTP + rendered Foxhound soak
/// evaluated with OLS 99% CI, Theil–Sen median slope, and Mann–Kendall trend
/// tests over steady-state `sum(PSS)`, SQLite/WAL growth, and open handles.
///
/// Invoked via `cargo run --bin xtask -- soak foxhound`.
#[test]
#[ignore = "on-demand soak"]
#[expect(
    clippy::disallowed_methods,
    reason = "on-demand soak writes optional JSON report file outside async workers"
)]
fn foxhound_disk_soak() {
    let cycle_limit = read_env_usize("GOODFETCH_SOAK_CYCLES").map(|n| n.max(MIN_DISK_SOAK_CYCLES));
    let duration_secs =
        read_env_u64("GOODFETCH_SOAK_DURATION_SECS").unwrap_or(DEFAULT_DISK_SOAK_DURATION_SECS);
    let warmup_cycles = read_env_usize("GOODFETCH_SOAK_WARMUP_CYCLES");

    let evaluation = run_disk_soak(&DiskSoakConfig {
        target_cycles: cycle_limit,
        max_duration: Duration::from_secs(duration_secs),
        warmup_cycles,
        http_pages_per_cycle: 32,
        rendered_pages_per_cycle: 2,
        max_peak_pss_bytes: 1536 * 1024 * 1024,
        max_wal_bytes: 256 * 1024 * 1024,
    });

    let report_json = serde_json::to_string_pretty(&evaluation).unwrap();
    if let Ok(path) = std::env::var("GOODFETCH_SOAK_REPORT_PATH") {
        std::fs::write(&path, &report_json).unwrap();
    }
    assert!(
        evaluation.passed,
        "foxhound_disk_soak failed:\n{report_json}"
    );
}

/// Default URL count for the on-demand `1M`-URL `run.resume` cold-restart
/// timing benchmark (`#4679`).
const DEFAULT_RESUME_BENCH_URLS: u64 = 1_000_000;

/// Structured report emitted by the Frontier `run.resume` cold-restart timing
/// benchmark (`#4679`).
#[derive(Debug, serde::Serialize)]
struct ResumeBenchmarkReport {
    url_count: u64,
    seed_elapsed_ms: f64,
    resume_elapsed_ms: f64,
    run_file_bytes: u64,
    peak_pss_bytes: u64,
}

/// Streams `remaining` unique URLs through `run.add_seeds` under engine credits
/// and verifies every seed is admitted.
fn stream_benchmark_seeds(
    engine: &mut goodfetch_test_client::Attached,
    site: &crate::site::Site,
    run_id: &str,
    remaining: u64,
) {
    if remaining == 0 {
        return;
    }
    let mut unanswered = |_: &Value| None;
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": crate::seeds::STREAM,
        "method": "run.add_seeds",
        "params": { "run_id": run_id },
    }));
    let mut credits = 0u64;
    let mut next = 1u64;
    let mut answered = 0u64;
    while answered < remaining {
        if credits > 0 && next <= remaining {
            let batch: Vec<Value> = (next..(next + credits).min(remaining + 1))
                .map(|n| crate::seeds::seed(&site.url("many.test", &format!("/{}/{n}", n % 64))))
                .collect();
            let batch_len = u64::try_from(batch.len()).unwrap();
            next += batch_len;
            credits -= batch_len;
            crate::seeds::send_seeds(engine, &batch, next > remaining);
            continue;
        }
        match crate::seeds::next_for_stream(engine, &mut unanswered) {
            crate::seeds::Came::Credit(granted) => credits += granted,
            crate::seeds::Came::Answers(answers) => {
                answered += u64::try_from(answers.len()).unwrap();
            }
            crate::seeds::Came::Reply(reply) => {
                panic!("run.add_seeds ended early after {answered}/{remaining}: {reply}");
            }
        }
    }
    let stream_reply = crate::seeds::next_for_stream(engine, &mut unanswered);
    assert_eq!(
        stream_reply,
        crate::seeds::Came::Reply(json!({
            "jsonrpc": "2.0",
            "id": crate::seeds::STREAM,
            "result": { "added": remaining, "not_added": 0 },
        }))
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "on-demand resume benchmark times cold restart on the real clock and inspects run-file metadata outside async workers"
)]
fn run_resume_frontier_benchmark(url_count: u64) -> ResumeBenchmarkReport {
    assert!(url_count >= 1, "url_count must be at least 1");
    let env = TestEnv::new();
    let site = crate::site::Site::start(&env);
    let run_id = "resume-1m-bench";
    let deadline = Duration::from_secs(600);

    // Phase 1: stream `url_count` unique URLs into a real disk-backed Frontier
    // and cleanly pause + exit the engine process so the resume is truly cold.
    let seed_start = Instant::now();
    {
        let mut engine = crate::attached_with(&env, Some(deadline), |_| {})
            .settings_by_default(&site.settings());
        crate::seeds::start_keep_alive_with(
            &mut engine,
            run_id,
            &site.url("many.test", "/0"),
            &json!({ "memory": { "budget": 16 * 1024 * 1024 } }),
        );
        stream_benchmark_seeds(&mut engine, &site, run_id, url_count - 1);
        let paused = engine.call(
            "pause-cold",
            "run.pause",
            &json!({ "run_id": run_id }),
            &mut |_| None,
        );
        assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        assert!(engine.finished());
    }
    let seed_elapsed_ms = seed_start.elapsed().as_secs_f64() * 1000.0;

    let run_file_path = goodfetch_test_client::HomeLayout::of(env.home()).run_file(run_id);
    let run_file_bytes = std::fs::metadata(&run_file_path).unwrap().len();

    // Phase 2: start a fresh Foxhound process and time cold `run.resume`.
    let mut engine =
        crate::attached_with(&env, Some(deadline), |_| {}).settings_by_default(&site.settings());
    let resume_start = Instant::now();
    let resumed = engine.call(
        "resume-cold",
        "run.resume",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let resume_elapsed_ms = resume_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "cold run.resume failed: {resumed}"
    );
    assert_eq!(
        resumed["result"]["lifecycle"],
        json!("running"),
        "cold run.resume did not enter running lifecycle: {resumed}"
    );

    let peak_pss_bytes = process_tree_sum_pss_bytes(engine.pid()).unwrap();
    let paused = engine.call(
        "pause-end",
        "run.pause",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
    assert!(engine.finished());

    ResumeBenchmarkReport {
        url_count,
        seed_elapsed_ms,
        resume_elapsed_ms,
        run_file_bytes,
        peak_pss_bytes,
    }
}

/// Bounded smoke test verifying the cold `run.resume` benchmark harness runs
/// end-to-end on a 2,000-URL Frontier and produces structured latency and
/// memory metrics (`#4679`).
#[test]
fn resume_frontier_benchmark_bounded_smoke() {
    let report = run_resume_frontier_benchmark(2_000);
    let json_report = serde_json::to_string_pretty(&report).unwrap();
    assert_eq!(report.url_count, 2_000, "{json_report}");
    assert!(report.resume_elapsed_ms.is_finite() && report.resume_elapsed_ms > 0.0);
    assert!(report.run_file_bytes > 0);
    assert!(report.peak_pss_bytes > 0);
}

/// On-demand `1M`-URL `run.resume` cold-restart timing benchmark (`#4679`).
///
/// Marked `#[ignore = "on-demand benchmark"]` so it is never selected by `T1`,
/// `T2`, `nextest-t3`, or `lazyfs-smoke`. Invoked via
/// `cargo run --bin xtask -- soak resume1m`.
#[test]
#[ignore = "on-demand benchmark"]
#[expect(
    clippy::disallowed_methods,
    reason = "on-demand resume benchmark writes optional JSON report file outside async workers"
)]
fn resume_1m_urls_benchmark() {
    let url_count = read_env_u64("GOODFETCH_RESUME_URLS").unwrap_or(DEFAULT_RESUME_BENCH_URLS);
    let report = run_resume_frontier_benchmark(url_count);
    let json_report = serde_json::to_string_pretty(&report).unwrap();
    if let Ok(path) = std::env::var("GOODFETCH_BENCH_REPORT_PATH") {
        std::fs::write(&path, &json_report).unwrap();
    }
    assert_eq!(report.url_count, url_count);
    assert!(report.resume_elapsed_ms.is_finite() && report.resume_elapsed_ms > 0.0);
    assert!(report.peak_pss_bytes > 0);
}

/// Measured throughput, peak `sum(PSS)`, and completion duration for one
/// shipped crawl Recipe (`#4682`).
#[derive(Debug, serde::Serialize)]
struct ShippedRecipeMetric {
    recipe: String,
    pages_fetched: u64,
    records_extracted: u64,
    max_requests_bound: u64,
    max_depth_bound: u64,
    timeout_navigation_ms: u64,
    timeout_first_byte_ms: u64,
    timeout_run_ms: u64,
    elapsed_secs: f64,
    throughput_pages_per_sec: f64,
    peak_pss_bytes: u64,
}

/// Aggregate benchmark report for the three shipped Recipes (`archive`,
/// `monitoring`, `news`; `#4682`).
#[derive(Debug, serde::Serialize)]
struct ShippedRecipesBenchmarkReport {
    seed: u64,
    recipes: Vec<ShippedRecipeMetric>,
}

struct LoadedRecipeBounds {
    declaration: Value,
    max_requests: u64,
    max_depth: u64,
    timeout_navigation_ms: u64,
    timeout_first_byte_ms: u64,
    timeout_run_ms: u64,
}

#[expect(
    clippy::disallowed_methods,
    reason = "recipe benchmark reads shipped crawl.json and goodfetch-recipe.toml from checkout"
)]
fn load_shipped_recipe_bounds(recipe_name: &str) -> LoadedRecipeBounds {
    let recipe_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("recipes")
        .join(recipe_name);
    let pkg = goodfetch_engine::recipe::package(&recipe_dir)
        .unwrap_or_else(|err| panic!("reading recipes/{recipe_name} package: {err:?}"));
    let manifest_settings = Value::Object(pkg.manifest.settings);
    let decl_text = std::fs::read_to_string(recipe_dir.join("crawl.json"))
        .unwrap_or_else(|err| panic!("reading recipes/{recipe_name}/crawl.json: {err}"));
    let declaration: Value = serde_json::from_str(&decl_text).unwrap();
    LoadedRecipeBounds {
        max_requests: declaration
            .pointer("/settings/crawl/max_requests")
            .and_then(Value::as_u64)
            .unwrap(),
        max_depth: declaration
            .pointer("/settings/crawl/max_depth")
            .and_then(Value::as_u64)
            .unwrap(),
        timeout_navigation_ms: declaration
            .pointer("/settings/timeout/navigation")
            .and_then(Value::as_u64)
            .unwrap(),
        timeout_first_byte_ms: declaration
            .pointer("/settings/timeout/first_byte")
            .and_then(Value::as_u64)
            .unwrap(),
        timeout_run_ms: manifest_settings
            .pointer("/timeout/run")
            .and_then(Value::as_u64)
            .unwrap(),
        declaration,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "recipe benchmark measures wall-clock duration outside async workers"
)]
fn benchmark_one_shipped_recipe(
    proving_ground: &ProvingGround,
    recipe_name: &str,
    label: &str,
    dataset: &str,
    host: &str,
) -> ShippedRecipeMetric {
    let loaded = load_shipped_recipe_bounds(recipe_name);

    let env = TestEnv::new();
    let daemon = Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let daemon_pid = daemon.pid();
    let mut connection = on_the_daemon(&daemon);

    let root_url = proving_ground.url(host, "/sites/500/1");
    let run_id = format!("recipe-bench-{recipe_name}");
    let started_at = Instant::now();
    let started = connection.call_handling(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "timeout": loaded.timeout_run_ms,
            "seeds": [{ "url": root_url, "label": label }],
            "datasets": [],
            "declaration": loaded.declaration,
            "settings": settings(
                proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                    "site_preferences": { "respect_robots_txt": false },
                }),
            ),
        }),
        &mut no_handler,
    );
    assert!(started.get("result").is_some(), "{started}");

    let finished = connection.call_handling(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut no_handler,
    );
    let elapsed_secs = started_at.elapsed().as_secs_f64().max(1e-6);
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "recipe `{recipe_name}` benchmark did not finish: {finished}"
    );
    let peak_pss_bytes = process_tree_sum_pss_bytes(daemon_pid).unwrap();
    let pages_fetched = finished["result"]["usage"]["requests"]
        .as_u64()
        .unwrap_or(0);
    let dataset_page = connection.call_handling(
        "dataset-page",
        "dataset.page",
        &json!({ "run_id": run_id, "dataset": dataset, "limit": 1000 }),
        &mut no_handler,
    );
    let records_extracted = dataset_page["result"]["records"]
        .as_array()
        .map_or(0, |records| u64::try_from(records.len()).unwrap());

    drop(connection);
    daemon.stop(&env).unwrap();

    #[expect(
        clippy::cast_precision_loss,
        reason = "fetched page count is a small recipe benchmark total well within 52-bit precision"
    )]
    let throughput_pages_per_sec = (pages_fetched as f64) / elapsed_secs;

    ShippedRecipeMetric {
        recipe: recipe_name.to_owned(),
        pages_fetched,
        records_extracted,
        max_requests_bound: loaded.max_requests,
        max_depth_bound: loaded.max_depth,
        timeout_navigation_ms: loaded.timeout_navigation_ms,
        timeout_first_byte_ms: loaded.timeout_first_byte_ms,
        timeout_run_ms: loaded.timeout_run_ms,
        elapsed_secs,
        throughput_pages_per_sec,
        peak_pss_bytes,
    }
}

/// On-demand throughput, peak `sum(PSS)`, and completion duration benchmark for
/// the shipped `archive`, `monitoring`, and `news` crawl Recipes (`#4682`).
///
/// Marked `#[ignore = "on-demand benchmark"]` so it never executes inside `T1`,
/// `T2`, or `nextest-t3`. Invoked via `cargo run --bin xtask -- soak recipes`.
#[test]
#[ignore = "on-demand benchmark"]
#[expect(
    clippy::disallowed_methods,
    reason = "on-demand recipe benchmark writes optional JSON report file outside async workers"
)]
fn shipped_recipes_benchmark() {
    let pg_env = TestEnv::new();
    let proving_ground = ProvingGround::start(&pg_env, SEED).unwrap();
    let recipes = vec![
        benchmark_one_shipped_recipe(
            &proving_ground,
            "archive",
            "page",
            "archive",
            "realistic.localhost",
        ),
        benchmark_one_shipped_recipe(
            &proving_ground,
            "monitoring",
            "page",
            "snapshots",
            "article.localhost",
        ),
        benchmark_one_shipped_recipe(
            &proving_ground,
            "news",
            "article",
            "articles",
            "article.localhost",
        ),
    ];
    let report = ShippedRecipesBenchmarkReport {
        seed: SEED,
        recipes,
    };
    let json_report = serde_json::to_string_pretty(&report).unwrap();
    if let Ok(path) = std::env::var("GOODFETCH_BENCH_REPORT_PATH") {
        std::fs::write(&path, &json_report).unwrap();
    }
    for metric in &report.recipes {
        assert!(
            metric.pages_fetched > 0 && metric.pages_fetched <= metric.max_requests_bound,
            "recipe `{}` pages_fetched out of bounds:\n{json_report}",
            metric.recipe
        );
        assert_eq!(
            metric.records_extracted, metric.pages_fetched,
            "recipe `{}` should extract one record per fetched page:\n{json_report}",
            metric.recipe
        );
        assert!(
            metric.throughput_pages_per_sec.is_finite() && metric.throughput_pages_per_sec > 0.0,
            "{json_report}"
        );
        assert!(metric.peak_pss_bytes > 0, "{json_report}");
        assert!(
            metric.elapsed_secs <= Duration::from_millis(metric.timeout_run_ms).as_secs_f64(),
            "{json_report}"
        );
    }
}
