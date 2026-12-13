//! On-demand Layer 3 Foxhound crawl scale ladder across ADR 0025's
//! `1 / 8 / 64 / 256` page scale tiers (Spec #4663 / Ticket #4707).
//!
//! Run smoke check (`1 / 8 / 64 / 256` pages in-memory):
//!   `cargo run -p goodfetch-foxhound --example bench_scale_ladder -- --smoke`
//! Run full scale ladder:
//!   `cargo run --release -p goodfetch-foxhound --example bench_scale_ladder`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_fetch_tier::{Body, FetchTiers, Headers, Hop, Reuse, Sending, Sent, Transport};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_test_client::Hello;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HOST: &str = "scale-ladder.test";
const ADR0025_SCALES: [usize; 4] = [1, 8, 64, 256];

struct FixedBody(Option<Bytes>);

impl Body for FixedBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(std::future::ready(Ok(self.0.take())))
    }
}

struct ScaleSite {
    pages: usize,
}

impl Transport for ScaleSite {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path().to_owned();
        let body = if path == "/" {
            let mut links = String::new();
            for i in 1..self.pages {
                let _ = write!(links, "<li><a href=\"/page/{i}\">Page {i}</a></li>");
            }
            format!(
                "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
                 <body><h1>Index</h1><ul>{links}</ul></body></html>"
            )
        } else {
            format!(
                "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
                 <body><h1>Page {path}</h1><p>Scale ladder content for {path}.</p></body></html>"
            )
        };
        let headers: Headers = [("content-type", "text/html; charset=utf-8".to_owned())]
            .into_iter()
            .collect();
        Box::pin(std::future::ready(Ok(Sent {
            status: 200,
            headers,
            body: Box::new(FixedBody(Some(Bytes::from(body)))),
            reused: true,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        })))
    }
}

async fn send_line(writer: &mut transport::ConnectionWriter, msg: &str) {
    writer
        .write_all(msg.as_bytes())
        .await
        .expect("invariant: write line");
    writer.write_all(b"\n").await.expect("invariant: newline");
    writer.flush().await.expect("invariant: flush");
}

async fn drive_scale_client(
    dialer: transport::InMemoryDialer,
    run_id: String,
    start_req: Value,
) -> u64 {
    let (reader, mut writer) = dialer.connect().await.expect("invariant: connect").split();
    let mut lines = BufReader::new(reader).lines();
    let hello = Hello::needing(Product::Foxhound)
        .id("hello")
        .surface(Surface::Rust)
        .with(|params| {
            params.product_version = ProductVersion::parse("1.4.0").expect("invariant: 1.4.0");
        })
        .message()
        .to_string();
    send_line(&mut writer, &hello).await;
    let _ = lines.next_line().await.expect("invariant: hello reply");
    send_line(&mut writer, &start_req.to_string()).await;

    let mut succeeded = 0_u64;
    while let Some(line) = lines.next_line().await.expect("invariant: line") {
        let msg: Value = serde_json::from_str(&line).expect("invariant: json");
        if msg["id"] == "start" {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            let finish = json!({
                "jsonrpc": "2.0", "id": "finish", "method": "run.finish",
                "params": { "run_id": run_id },
            })
            .to_string();
            send_line(&mut writer, &finish).await;
        } else if msg["id"] == "finish" {
            assert!(msg.get("result").is_some(), "run.finish failed: {msg}");
            succeeded = msg["result"]["requests"]["succeeded"].as_u64().unwrap_or(0);
            break;
        }
    }
    writer.shutdown().await.expect("invariant: shutdown");
    while let Ok(Some(_)) = lines.next_line().await {}
    succeeded
}

fn run_scale_rung(pages: usize) -> Value {
    let home = tempfile::tempdir().expect("invariant: tempdir");
    let tiers = FetchTiers::serving(Arc::new(ScaleSite { pages }));
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: version"),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &goodfetch_foxhound::composition_with(tiers))
        .expect("invariant: engine composes")
        .with_metrics(Metrics::default());

    let run_id = format!("scale-{pages}");
    let start_req = json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": run_id,
            "seeds": [{ "url": format!("http://{HOST}/"), "label": "page" }],
            "labels": { "page": {} },
            "datasets": [],
            "extraction": {
                "formats": {},
                "follow": "scope",
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1" } }
                },
            },
            "settings": {
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "concurrency": 16, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "provenance": { "log": false },
                "network": { "resolve": { HOST: ["127.0.0.1"] } },
                "egress": { "private_ranges": [HOST] },
            },
        },
    });

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");

    let started = Instant::now();
    let succeeded = rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_owned()),
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            entropy: Entropy::seeded(25),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (served, succeeded) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_scale_client(dialer, run_id, start_req)
        );
        served.expect("invariant: engine ran");
        succeeded
    });
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(
        usize::try_from(succeeded).unwrap_or(0),
        pages,
        "scale rung {pages} must complete every page"
    );
    let pages_f = f64::from(u32::try_from(pages).unwrap_or(u32::MAX));
    json!({
        "pages": pages,
        "elapsed_ms": elapsed_ms,
        "ms_per_page": elapsed_ms / pages_f,
        "pages_per_sec": pages_f / (elapsed_ms / 1_000.0).max(1e-6),
    })
}

fn main() {
    let smoke = std::env::args().skip(1).any(|arg| arg == "--smoke");
    let scales: &[usize] = if smoke {
        &ADR0025_SCALES[..3]
    } else {
        &ADR0025_SCALES
    };
    let rungs: Vec<Value> = scales.iter().map(|&n| run_scale_rung(n)).collect();
    println!(
        "{}",
        json!({
            "suite": "goodfetch-foxhound-scale-ladder",
            "adr": "ADR 0025",
            "scales": scales,
            "rungs": rungs,
        })
    );
}
