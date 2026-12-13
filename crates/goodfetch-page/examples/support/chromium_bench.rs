//! Shared in-process Collie + pinned Chrome-for-Testing harness for
//! `goodfetch-page`'s on-demand `[[example]]` benchmarks (`chromium-actions`
//! and `pool-lifecycle`, Spec #4662).
#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "on-demand live-Chromium benchmarks use real wall-clock timing, loopback fixture HTTP, and f64 percentile summaries (ADR 0071)"
)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_engine::browser_cache::{
    BuildPlatform, CHROME_FOR_TESTING, CHROME_HEADLESS_SHELL, PinnedArtifact,
};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::PageResponse;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::CHROME_FOR_TESTING_BUILD;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::TcpListener;

const PINS: &str = include_str!("../../../goodfetch-collie/src/pins.json");

struct NoBlocks;

impl BlockClassifier for NoBlocks {
    fn classify(&self, _response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
        None
    }
}

pub(crate) fn pinned_artifacts() -> Vec<PinnedArtifact> {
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

pub(crate) fn dependencies(home: &Path, cache: &Path, seed: u64) -> Dependencies {
    Dependencies {
        environment: BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()).with_browsers_path(Some(cache.to_owned())),
        clock: Clock::system(),
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Threads,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

pub(crate) fn build_engine() -> Engine {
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
    Engine::new(identity, &composition)
        .expect("invariant: composition builds")
        .with_metrics(goodfetch_engine::metrics::Metrics::none())
}

pub(crate) struct RpcClient {
    lines: Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: HashMap<u64, Value>,
}

impl RpcClient {
    pub(crate) async fn connect(dialer: &transport::InMemoryDialer) -> Self {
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

    pub(crate) async fn call_raw(&mut self, method: &str, params: &Value) -> Value {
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
            return reply;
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
                    return msg;
                }
                self.ahead.insert(got, msg);
            }
        }
    }

    pub(crate) async fn call(&mut self, method: &str, params: &Value) -> Value {
        let reply = self.call_raw(method, params).await;
        assert!(
            reply.get("result").is_some(),
            "`{method}` returned error: {reply}"
        );
        reply["result"].clone()
    }

    pub(crate) async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

pub(crate) async fn start_fixture_server(
    html: &str,
    path: &str,
) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("invariant: loopback listener binds");
    let addr = listener
        .local_addr()
        .expect("invariant: local address available");
    let response = Arc::new(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            html.len(),
            html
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
    (format!("http://127.0.0.1:{}{path}", addr.port()), task)
}

pub(crate) fn summarize_ms(mut samples: Vec<f64>) -> Value {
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
