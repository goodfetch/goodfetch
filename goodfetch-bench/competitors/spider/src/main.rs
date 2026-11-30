//! Layer 3 Spider (`spider 2.53.9`) competitor adapter speaking symmetric
//! `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
//! `ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175).

use std::collections::BTreeSet;
use std::io::{BufRead, Write as _};
use std::path::PathBuf;
use std::time::Instant;

use serde_json::{Value, json};
use spider::website::Website;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

#[cfg(feature = "jemalloc")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

struct TrialSpec {
    scenario: String,
    seed_url: String,
    expected_pages: u64,
    concurrency: u32,
    respect_robots: bool,
}

impl TrialSpec {
    fn from_value(v: &Value) -> Result<Self, String> {
        let scenario = v
            .get("scenario")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing `scenario`".to_owned())?
            .to_owned();
        let seed_url = v
            .get("seed_url")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing `seed_url`".to_owned())?
            .to_owned();
        let expected_pages = v.get("expected_pages").and_then(Value::as_u64).unwrap_or(1);
        let concurrency = v
            .get("concurrency")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(4);
        let respect_robots = v
            .get("respect_robots")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(Self {
            scenario,
            seed_url,
            expected_pages,
            concurrency,
            respect_robots,
        })
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--warm") {
        emit_line(&json!({
            "type": "ready",
            "protocol": 1,
            "pid": std::process::id(),
        }));

        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(raw) = line else { break };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match msg.get("type").and_then(Value::as_str) {
                Some("quit") => break,
                Some("run") => {
                    let id = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let result = match msg
                        .get("spec")
                        .ok_or_else(|| "missing `spec`".to_owned())
                        .and_then(TrialSpec::from_value)
                    {
                        Ok(spec) => run_spider_trial(&spec).await,
                        Err(err) => error_output(&err, 0.0),
                    };
                    emit_line(&json!({
                        "type": "done",
                        "id": id,
                        "result": result,
                    }));
                }
                _ => {}
            }
        }
        return;
    }

    let spec_path = arg_value(&args, "--spec").map(PathBuf::from);
    let out_path = arg_value(&args, "--out").map(PathBuf::from);
    let (Some(spec_path), Some(out_path)) = (spec_path, out_path) else {
        eprintln!("usage: goodfetch-compare-spider --spec <in.json> --out <out.json> | --warm");
        std::process::exit(2);
    };
    let raw = std::fs::read_to_string(&spec_path).unwrap_or_else(|e| {
        eprintln!("failed reading spec: {e}");
        std::process::exit(1);
    });
    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| {
        eprintln!("failed parsing spec JSON: {e}");
        std::process::exit(1);
    });
    let spec = TrialSpec::from_value(&val).unwrap_or_else(|e| {
        eprintln!("invalid spec: {e}");
        std::process::exit(1);
    });
    let output = run_spider_trial(&spec).await;
    let encoded = serde_json::to_string_pretty(&output).unwrap_or_else(|e| {
        eprintln!("failed serializing output: {e}");
        std::process::exit(1);
    });
    if let Err(e) = std::fs::write(&out_path, encoded) {
        eprintln!("failed writing output: {e}");
        std::process::exit(1);
    }
}

async fn run_spider_trial(spec: &TrialSpec) -> Value {
    let started = Instant::now();
    let target = spec.expected_pages.max(1);
    let mut website = Website::new(&spec.seed_url);
    website
        .with_respect_robots_txt(spec.respect_robots)
        .with_subdomains(spec.scenario == "polite")
        .with_limit(u32::try_from(target).unwrap_or(u32::MAX))
        .with_concurrency_limit(Some(usize::try_from(spec.concurrency.max(1)).unwrap_or(4)));

    if spec.scenario == "polite" {
        website.with_external_domains(Some(
            (1..=target.min(1000)).map(|d| format!("polite-{d}.localhost")),
        ));
    }

    let capacity = usize::try_from(target.clamp(64, 4096)).unwrap_or(64);
    let mut pages = website.subscribe(capacity);
    let (done, mut ended) = tokio::sync::oneshot::channel::<()>();
    let reading = tokio::spawn(async move {
        let mut items: Vec<Value> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut record_page = |page: spider::page::Page| {
            let status = page.status_code.as_u16();
            let url = page.get_url().to_owned();
            if status == 200 && seen.insert(url.clone()) {
                let bytes = page.get_bytes().map_or(0, <[u8]>::len) as u64;
                items.push(json!({
                    "url": url,
                    "status": status,
                    "bytes": bytes,
                }));
            }
        };
        loop {
            tokio::select! {
                page = pages.recv() => match page {
                    Ok(page) => record_page(page),
                    Err(RecvError::Lagged(lost)) => return Err(format!("page stream lost {lost} pages")),
                    Err(RecvError::Closed) => return Ok(items),
                },
                _ = &mut ended => loop {
                    match pages.try_recv() {
                        Ok(page) => record_page(page),
                        Err(TryRecvError::Lagged(lost)) => return Err(format!("page stream lost {lost} pages")),
                        Err(_) => return Ok(items),
                    }
                },
            }
        }
    });

    website.crawl_raw().await;
    let _ = done.send(());
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let items = match reading.await {
        Ok(Ok(items)) => items,
        Ok(Err(err)) => return error_output(&err, elapsed_ms),
        Err(err) => return error_output(&format!("collector task failed: {err}"), elapsed_ms),
    };

    let fetched = items.len() as u64;
    let ok = fetched >= target;
    let error = if ok {
        Value::Null
    } else {
        Value::String(format!("Spider fetched {fetched}/{target} pages"))
    };

    json!({
        "ok": ok,
        "error": error,
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": false,
        "elapsed_ms": elapsed_ms,
    })
}

fn error_output(msg: &str, elapsed_ms: f64) -> Value {
    json!({
        "ok": false,
        "error": msg,
        "pages_fetched": 0,
        "items": [],
        "browser_launched": false,
        "elapsed_ms": elapsed_ms,
    })
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn emit_line(val: &Value) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = writeln!(lock, "{val}");
    let _ = lock.flush();
}
