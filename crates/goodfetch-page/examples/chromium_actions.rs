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
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::print_stdout,
    reason = "on-demand live-Chromium benchmark uses real wall-clock timing, f64 percentile summaries, a local loopback HTTP fixture server, and prints JSON summary to stdout (ADR 0071)"
)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CHROME_HEADLESS_SHELL, PinnedArtifact,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::page::PageResponse;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::Hello;
use goodfetch_test_support::{CHROME_FOR_TESTING_BUILD, TestEnv, browser_cache};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::TcpListener;

const PINS: &str = include_str!("../../goodfetch-collie/src/pins.json");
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

struct NoBlocks;

impl BlockClassifier for NoBlocks {
    fn classify(&self, _response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
        None
    }
}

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

fn pinned_artifacts() -> Vec<PinnedArtifact> {
    let platform = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        BuildPlatform::MacArm64
    } else if cfg!(target_os = "macos") {
        BuildPlatform::MacX64
    } else if cfg!(target_os = "windows") {
        BuildPlatform::WindowsX64
    } else {
        BuildPlatform::LinuxX64
    };
    let name = platform
        .chrome_for_testing_name()
        .expect("invariant: Chrome for Testing builds for this platform");
    let pins: Value = serde_json::from_str(PINS).expect("invariant: Collie pins are valid JSON");
    let chrome = &pins["chrome_for_testing"];
    assert_eq!(chrome["build"], json!(CHROME_FOR_TESTING_BUILD));
    let pin = |artifact: &str, digest: &Value| PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::Browser,
            name: artifact.to_owned(),
            build: CHROME_FOR_TESTING_BUILD.to_owned(),
        },
        platform: Some(platform),
        url: "https://storage.googleapis.com/chrome-for-testing-public/unused.zip".to_owned(),
        archive_digest: None,
        application_settings: BTreeMap::new(),
        digest: digest
            .as_str()
            .expect("Collie pins this platform build")
            .parse()
            .expect("invariant: Collie digest parses"),
    };
    let build = &chrome["platforms"][name];
    vec![
        pin(CHROME_FOR_TESTING, &build["digest"]),
        pin(CHROME_HEADLESS_SHELL, &build["headless_shell"]["digest"]),
    ]
}

fn dependencies(home: &Path, cache: &Path) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()).with_browsers_path(Some(cache.to_owned())),
        clock: Clock::system(),
        entropy: Entropy::seeded(4699),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

struct RpcClient {
    lines: Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: HashMap<u64, Value>,
}

impl RpcClient {
    async fn connect(dialer: &transport::InMemoryDialer) -> Self {
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: in-memory engine listens")
            .split();
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            ahead: HashMap::new(),
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string()
        .into_bytes();
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .await
            .expect("invariant: RPC write succeeds");
        self.writer
            .flush()
            .await
            .expect("invariant: RPC flush succeeds");

        if let Some(reply) = self.ahead.remove(&id) {
            return expect_result(method, &reply);
        }
        loop {
            let next = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("timeout waiting for `{method}` reply"))
                .expect("invariant: RPC read succeeds")
                .unwrap_or_else(|| panic!("connection closed waiting for `{method}` reply"));
            let msg: Value = serde_json::from_str(&next).expect("invariant: valid JSON-RPC reply");
            if msg.get("method").is_some() {
                continue;
            }
            if let Some(got) = msg.get("id").and_then(Value::as_u64) {
                if got == id {
                    return expect_result(method, &msg);
                }
                self.ahead.insert(got, msg);
            }
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn expect_result(method: &str, reply: &Value) -> Value {
    assert!(
        reply.get("result").is_some(),
        "`{method}` returned error: {reply}"
    );
    reply["result"].clone()
}

async fn start_fixture_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("invariant: loopback listener binds");
    let addr = listener
        .local_addr()
        .expect("invariant: local address available");
    let body = FIXTURE_HTML.as_bytes();
    let response = Arc::new(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            FIXTURE_HTML
        )
        .into_bytes(),
    );
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let reply = Arc::clone(&response);
            tokio::spawn(async move {
                let mut req_buf = [0u8; 2_048];
                let _ = stream.read(&mut req_buf).await;
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (format!("http://127.0.0.1:{}/bench", addr.port()), task)
}

fn summarize_ms(mut samples: Vec<f64>) -> Value {
    samples.sort_by(f64::total_cmp);
    let n = samples.len();
    let pct = |p: f64| -> f64 {
        let idx = ((p / 100.0) * ((n - 1) as f64)).round() as usize;
        samples[idx.min(n - 1)]
    };
    let mean = samples.iter().sum::<f64>() / (n as f64);
    json!({
        "samples": n,
        "min_ms": samples[0],
        "p50_ms": pct(50.0),
        "p95_ms": pct(95.0),
        "p99_ms": pct(99.0),
        "max_ms": samples[n - 1],
        "mean_ms": mean,
    })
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

    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pinned_artifacts(), Launcher::Executable),
            RecordingGate::new(),
            Arc::new(NoBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: valid semver"),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition)
        .expect("invariant: composition builds")
        .with_metrics(goodfetch_engine::metrics::Metrics::none());

    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("invariant: bench runtime builds");

    let report = runtime.block_on(async move {
        let (url, server_task) = start_fixture_server().await;
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(env.home(), &cache);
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
