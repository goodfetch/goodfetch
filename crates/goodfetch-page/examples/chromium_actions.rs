//! On-demand pinned Chrome-for-Testing Collie action benchmark suite
//! (Spec #4662 / ticket #4699).
//!
//! Runs real pinned Chrome for Testing (`Launcher::Executable`) against a
//! deterministic local loopback HTTP server through an in-process Collie
//! engine (`Engine::run_attached`) and collects latency distributions (default
//! `>= 299` samples per action) across all six Collie action families:
//! 1. `navigate` (`page.goto`)
//! 2. `click` (`locator.click`)
//! 3. `type` (`locator.fill` + `locator.press_sequentially`)
//! 4. `aria_snapshot` (`page.aria_snapshot`)
//! 5. `screenshot` (`cdp_session.send` -> `Page.captureScreenshot`)
//! 6. `extract` (`page.formats` -> markdown, text, links)
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs live Chromium under Valgrind and fast PR merge gates stay fast.
#![expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand live-Chromium benchmark uses real wall-clock timing and prints JSON summary to stdout (ADR 0071)"
)]

#[path = "support/chromium_bench.rs"]
mod chromium_bench;

use std::time::Instant;

use chromium_bench::{RpcClient, build_engine, dependencies, start_fixture_server, summarize_ms};
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, Surface};
use goodfetch_test_client::Hello;
use goodfetch_test_support::{CHROME_FOR_TESTING_BUILD, TestEnv, browser_cache};
use serde_json::{Value, json};

const RUN_ID: &str = "chromium-actions-bench";
const DEFAULT_SAMPLES: usize = 299;
const DEFAULT_WARMUP: usize = 5;

const FIXTURE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>Collie Chromium Action Benchmark</title>
  <style>
    body { font-family: sans-serif; margin: 24px; line-height: 1.5; }
    .controls { display: flex; gap: 12px; margin-bottom: 20px; }
    button { padding: 8px 14px; }
    input { padding: 6px 10px; width: 240px; }
  </style>
</head>
<body>
  <header>
    <nav aria-label="Primary">
      <a href="/bench">Home</a>
      <a href="/docs">Docs</a>
    </nav>
  </header>
  <main>
    <h1>Collie Actionability &amp; Extraction Benchmark</h1>
    <div class="controls">
      <button id="bench-btn" type="button">Increment Counter</button>
      <span id="counter" aria-live="polite">0</span>
      <label for="bench-input">Query</label>
      <input id="bench-input" type="text" placeholder="Type text here">
    </div>
    <article>
      <h2>Deterministic Local Benchmark Page</h2>
      <p>Goodfetch Collie drives pinned Chrome for Testing over its private debugging pipe with actionability checks, ARIA snapshots, screenshots, and multi-format extraction.</p>
      <p>This fixture provides stable headings, paragraphs, interactive controls, and links so latency distributions reflect real browser and protocol work rather than network jitter.</p>
      <table>
        <thead><tr><th>Action</th><th>Surface</th></tr></thead>
        <tbody>
          <tr><td>Navigate</td><td>page.goto</td></tr>
          <tr><td>Click</td><td>locator.click</td></tr>
          <tr><td>Type</td><td>locator.press_sequentially</td></tr>
        </tbody>
      </table>
      <p>Read more at <a href="/details">benchmark details</a> or <a href="/methodology">methodology</a>.</p>
    </article>
  </main>
  <script>
    let count = 0;
    document.getElementById('bench-btn').addEventListener('click', () => {
      count += 1;
      document.getElementById('counter').textContent = String(count);
    });
  </script>
</body>
</html>"#;

struct Config {
    samples: usize,
    warmup: usize,
}

fn parse_args() -> Config {
    let mut samples = DEFAULT_SAMPLES;
    let mut warmup = DEFAULT_WARMUP;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                samples = 3;
                warmup = 1;
            }
            "--samples" => {
                let raw = args.next().expect("--samples requires an integer value");
                samples = raw.parse().expect("--samples must be a positive integer");
            }
            "--warmup" => {
                let raw = args.next().expect("--warmup requires an integer value");
                warmup = raw
                    .parse()
                    .expect("--warmup must be a non-negative integer");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(samples > 0, "--samples must be > 0");
    Config { samples, warmup }
}

async fn measure_action(
    rpc: &mut RpcClient,
    warmup: usize,
    samples: usize,
    mut action: impl AsyncFnMut(&mut RpcClient, usize),
) -> Value {
    for i in 0..warmup {
        action(rpc, i).await;
    }
    let mut timings = Vec::with_capacity(samples);
    for i in 0..samples {
        let started = Instant::now();
        action(rpc, warmup + i).await;
        timings.push(started.elapsed().as_secs_f64() * 1_000.0);
    }
    summarize_ms(timings)
}

async fn measure_navigation_and_input(
    rpc: &mut RpcClient,
    url: &str,
    page_id: &str,
    config: &Config,
) -> (Value, Value, Value) {
    let navigate = measure_action(rpc, config.warmup, config.samples, async |rpc, i| {
        let target = format!("{url}?n={i}");
        let res = rpc
            .call("page.goto", &json!({ "page_id": page_id, "url": target }))
            .await;
        assert_eq!(
            res["response"]["status"],
            json!(200),
            "unexpected goto reply: {res}"
        );
    })
    .await;

    let click = measure_action(rpc, config.warmup, config.samples, async |rpc, _| {
        rpc.call(
            "locator.click",
            &json!({ "locator": { "page_id": page_id, "selector": "#bench-btn" } }),
        )
        .await;
    })
    .await;

    let typing = measure_action(rpc, config.warmup, config.samples, async |rpc, i| {
        let text = format!("collie-{i}");
        rpc.call(
            "locator.clear",
            &json!({ "locator": { "page_id": page_id, "selector": "#bench-input" } }),
        )
        .await;
        rpc.call(
            "locator.press_sequentially",
            &json!({
                "locator": { "page_id": page_id, "selector": "#bench-input" },
                "text": text
            }),
        )
        .await;
    })
    .await;

    (navigate, click, typing)
}

async fn measure_read_and_capture(
    rpc: &mut RpcClient,
    page_id: &str,
    cdp_session_id: &str,
    config: &Config,
) -> (Value, Value, Value) {
    let aria_snapshot = measure_action(rpc, config.warmup, config.samples, async |rpc, _| {
        let snap = rpc
            .call("page.aria_snapshot", &json!({ "page_id": page_id }))
            .await;
        assert!(
            snap["snapshot"]
                .as_str()
                .is_some_and(|s| s.contains("Increment Counter")),
            "unexpected ARIA snapshot: {snap}"
        );
    })
    .await;

    let screenshot = measure_action(rpc, config.warmup, config.samples, async |rpc, _| {
        let shot = rpc
            .call(
                "cdp_session.send",
                &json!({
                    "cdp_session_id": cdp_session_id,
                    "method": "Page.captureScreenshot",
                    "params": { "format": "png" }
                }),
            )
            .await;
        assert!(
            shot["result"]["data"]
                .as_str()
                .is_some_and(|data| !data.is_empty()),
            "empty screenshot response: {shot}"
        );
    })
    .await;

    let extract = measure_action(rpc, config.warmup, config.samples, async |rpc, _| {
        let out = rpc
            .call(
                "page.formats",
                &json!({
                    "page_id": page_id,
                    "formats": { "markdown": true, "text": true, "links": true }
                }),
            )
            .await;
        assert!(
            out["markdown"]
                .as_str()
                .is_some_and(|md| md.contains("Deterministic Local Benchmark Page")),
            "unexpected extraction output: {out}"
        );
    })
    .await;

    (aria_snapshot, screenshot, extract)
}

async fn run_suite(dialer: &transport::InMemoryDialer, url: &str, config: &Config) -> Value {
    let mut rpc = RpcClient::connect(dialer).await;
    rpc.call(
        HELLO,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .params(),
    )
    .await;

    let settings = json!({ "egress": { "private_ranges": ["127.0.0.1/32"] } });
    rpc.call(
        "run.start",
        &json!({ "run_id": RUN_ID, "settings": settings }),
    )
    .await;
    let opened = rpc.call("run.new_page", &json!({ "run_id": RUN_ID })).await;
    let page_id = opened["page_id"]
        .as_str()
        .expect("invariant: run.new_page returns page_id")
        .to_owned();
    let cdp_session = rpc
        .call("page.new_cdp_session", &json!({ "page_id": page_id }))
        .await;
    let cdp_session_id = cdp_session["cdp_session_id"]
        .as_str()
        .expect("invariant: page.new_cdp_session returns cdp_session_id")
        .to_owned();

    let (navigate, click, typing) =
        measure_navigation_and_input(&mut rpc, url, &page_id, config).await;
    let (aria_snapshot, screenshot, extract) =
        measure_read_and_capture(&mut rpc, &page_id, &cdp_session_id, config).await;

    rpc.call(
        "cdp_session.close",
        &json!({ "cdp_session_id": cdp_session_id }),
    )
    .await;
    rpc.call("run.finish", &json!({ "run_id": RUN_ID })).await;
    rpc.close().await;

    json!({
        "benchmark": "chromium-actions",
        "chrome_for_testing_build": CHROME_FOR_TESTING_BUILD,
        "warmup": config.warmup,
        "samples_per_action": config.samples,
        "actions": {
            "navigate": navigate,
            "click": click,
            "type": typing,
            "aria_snapshot": aria_snapshot,
            "screenshot": screenshot,
            "extract": extract,
        }
    })
}

fn main() {
    let config = parse_args();
    let env = TestEnv::new();
    let cache = browser_cache(&env)
        .expect("pinned Chrome for Testing must be installed in the Browser cache");

    let engine = build_engine();
    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: bench runtime builds");

    let report = runtime.block_on(async move {
        let (url, server_task) = start_fixture_server(FIXTURE_HTML, "/bench").await;
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(env.home(), &cache, 4699);
        let (served, report) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            run_suite(&dialer, &url, &config)
        );
        served.expect("invariant: engine exits cleanly");
        server_task.abort();
        report
    });

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
