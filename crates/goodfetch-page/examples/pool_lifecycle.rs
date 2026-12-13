//! On-demand live-Chromium browser-pool lifecycle benchmark (Spec #4662 /
//! ticket #4701).
//!
//! Drives real pinned Chrome for Testing (`Launcher::Executable`) through an
//! in-process Collie engine (`Engine::run_attached`) against a deterministic
//! local loopback HTTP server and measures all four browser-pool lifecycle
//! phases across repeated iterations:
//! 1. `open`: cold browser launch, first Session context, first page, and navigation.
//! 2. `page_reuse`: closing a page and opening a replacement page in the same Session.
//! 3. `session_reuse`: opening a second Session on the already-running pooled browser.
//! 4. `renderer_crash_recovery`: crashing a renderer via `chrome://crash` (`page_crashed`)
//!    and recovering with a fresh page navigation.
//! 5. `browser_crash_recovery` (Linux): killing the pooled Chromium process with
//!    `SIGKILL` and recovering with a replacement browser and Session navigation.
//! 6. `teardown`: closing Sessions and draining the Run's pooled browser processes.
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs live Chromium under Valgrind and fast PR merge gates stay fast.
#![expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "on-demand live-Chromium pool benchmark uses real wall-clock timing, process inspection for crash recovery, and prints JSON summary to stdout (ADR 0071)"
)]

#[path = "support/chromium_bench.rs"]
mod chromium_bench;

use std::path::Path;
#[cfg(target_os = "linux")]
use std::time::Duration;
use std::time::Instant;

use chromium_bench::{RpcClient, build_engine, dependencies, start_fixture_server, summarize_ms};
use goodfetch_engine::transport::{self, Network};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, Surface};
use goodfetch_test_client::Hello;
use goodfetch_test_support::{CHROME_FOR_TESTING_BUILD, TestEnv, browser_cache};
use serde_json::{Value, json};

const DEFAULT_SAMPLES: usize = 5;

const FIXTURE_HTML: &str = r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Pool Lifecycle Bench</title></head>
<body><main><h1>Browser Pool Lifecycle Fixture</h1><p>Deterministic local page.</p></main></body>
</html>"#;

struct Config {
    samples: usize,
}

fn parse_args() -> Config {
    let mut samples = DEFAULT_SAMPLES;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                samples = 2;
            }
            "--samples" => {
                let raw = args.next().expect("--samples requires an integer value");
                samples = raw.parse().expect("--samples must be a positive integer");
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(samples > 0, "--samples must be > 0");
    Config { samples }
}

/// Lists direct child PIDs of this process whose command line looks like a
/// top-level Chromium browser process (no `--type=` helper flag).
#[cfg(target_os = "linux")]
fn own_child_browser_pids() -> Vec<u32> {
    let mut pids = Vec::new();
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return pids;
    };
    for task in tasks.flatten() {
        let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
            continue;
        };
        for raw in children.split_whitespace() {
            let Ok(pid) = raw.parse::<u32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            let line = String::from_utf8_lossy(&cmdline);
            if (line.contains("chrome") || line.contains("chromium")) && !line.contains("--type=") {
                pids.push(pid);
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(target_os = "linux")]
fn kill_own_child_pid(pid: u32) {
    let status = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("invariant: kill binary executes");
    assert!(
        status.success(),
        "failed to send SIGKILL to child browser pid {pid}"
    );
}

fn clean_crash_dumps(folder: &Path) {
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|ext| ext == "dmp") {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

async fn goto_ok(rpc: &mut RpcClient, page_id: &str, url: &str) {
    let reply = rpc
        .call("page.goto", &json!({ "page_id": page_id, "url": url }))
        .await;
    assert_eq!(
        reply["response"]["status"],
        json!(200),
        "expected HTTP 200 for {url}, got {reply}"
    );
}

async fn new_session_id(rpc: &mut RpcClient, run_id: &str) -> String {
    rpc.call("run.new_session", &json!({ "run_id": run_id }))
        .await["session_id"]
        .as_str()
        .expect("invariant: session_id is string")
        .to_owned()
}

async fn new_page_id(rpc: &mut RpcClient, session_id: &str) -> String {
    rpc.call("session.new_page", &json!({ "session_id": session_id }))
        .await["page_id"]
        .as_str()
        .expect("invariant: page_id is string")
        .to_owned()
}

async fn measure_open_and_reuse(
    rpc: &mut RpcClient,
    run_id: &str,
    url: &str,
    iter: usize,
) -> (String, String, f64, f64, f64) {
    let t_open = Instant::now();
    let s1 = new_session_id(rpc, run_id).await;
    let p1 = new_page_id(rpc, &s1).await;
    goto_ok(rpc, &p1, &format!("{url}?phase=open&i={iter}")).await;
    let open = t_open.elapsed().as_secs_f64() * 1_000.0;

    #[cfg(target_os = "linux")]
    let initial_pids = own_child_browser_pids();

    let t_page_reuse = Instant::now();
    rpc.call("page.close", &json!({ "page_id": p1 })).await;
    let p2 = new_page_id(rpc, &s1).await;
    goto_ok(rpc, &p2, &format!("{url}?phase=page_reuse&i={iter}")).await;
    let page_reuse = t_page_reuse.elapsed().as_secs_f64() * 1_000.0;

    let t_session_reuse = Instant::now();
    let s2 = new_session_id(rpc, run_id).await;
    let p3 = new_page_id(rpc, &s2).await;
    goto_ok(rpc, &p3, &format!("{url}?phase=session_reuse&i={iter}")).await;
    let session_reuse = t_session_reuse.elapsed().as_secs_f64() * 1_000.0;

    #[cfg(target_os = "linux")]
    {
        let reuse_pids = own_child_browser_pids();
        assert_eq!(
            reuse_pids.len(),
            initial_pids.len(),
            "reuse phase must share the running pooled browser process (before={initial_pids:?}, after={reuse_pids:?})"
        );
    }

    (s1, p2, open, page_reuse, session_reuse)
}

async fn measure_renderer_crash_recovery(
    rpc: &mut RpcClient,
    session_id: &str,
    page_id: &str,
    url: &str,
    iter: usize,
) -> f64 {
    let t_renderer = Instant::now();
    let crashed = rpc
        .call_raw(
            "page.goto",
            &json!({ "page_id": page_id, "url": "chrome://crash" }),
        )
        .await;
    assert_eq!(
        crashed["error"]["data"]["code"],
        json!("page_crashed"),
        "expected page_crashed from chrome://crash, got {crashed}"
    );
    let recovered = new_page_id(rpc, session_id).await;
    goto_ok(
        rpc,
        &recovered,
        &format!("{url}?phase=renderer_recovery&i={iter}"),
    )
    .await;
    t_renderer.elapsed().as_secs_f64() * 1_000.0
}

#[cfg(target_os = "linux")]
async fn measure_browser_crash_recovery(
    rpc: &mut RpcClient,
    run_id: &str,
    url: &str,
    iter: usize,
) -> f64 {
    let victim_pids = own_child_browser_pids();
    assert!(
        !victim_pids.is_empty(),
        "expected at least one pooled child Chromium process"
    );
    let t_browser_crash = Instant::now();
    for pid in &victim_pids {
        kill_own_child_pid(*pid);
    }
    let mut s3 = None;
    for attempt in 0..8 {
        let reply = rpc
            .call_raw("run.new_session", &json!({ "run_id": run_id }))
            .await;
        if let Some(result) = reply.get("result") {
            s3 = Some(
                result["session_id"]
                    .as_str()
                    .expect("invariant: replacement session_id is string")
                    .to_owned(),
            );
            break;
        }
        let retryable = reply["error"]["data"]["retryable"].as_bool() == Some(true);
        assert!(
            retryable && attempt + 1 < 8,
            "unexpected non-retryable error during browser crash recovery: {reply}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let s3 = s3.expect("invariant: replacement session opened after browser crash");
    let p4 = new_page_id(rpc, &s3).await;
    goto_ok(rpc, &p4, &format!("{url}?phase=browser_recovery&i={iter}")).await;
    t_browser_crash.elapsed().as_secs_f64() * 1_000.0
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

    let mut open_ms = Vec::with_capacity(config.samples);
    let mut page_reuse_ms = Vec::with_capacity(config.samples);
    let mut session_reuse_ms = Vec::with_capacity(config.samples);
    let mut renderer_crash_ms = Vec::with_capacity(config.samples);
    #[cfg(target_os = "linux")]
    let mut browser_crash_ms = Vec::with_capacity(config.samples);
    let mut teardown_ms = Vec::with_capacity(config.samples);

    let settings = json!({
        "egress": { "private_ranges": ["127.0.0.1/32"] },
        "governor": { "browser": { "contexts_per_process": 4 } },
    });

    for iter in 0..config.samples {
        let run_id = format!("pool-lifecycle-{iter}");
        rpc.call(
            "run.start",
            &json!({ "run_id": run_id, "settings": settings }),
        )
        .await;

        let (s1, p2, open, page_reuse, session_reuse) =
            measure_open_and_reuse(&mut rpc, &run_id, url, iter).await;
        open_ms.push(open);
        page_reuse_ms.push(page_reuse);
        session_reuse_ms.push(session_reuse);

        renderer_crash_ms
            .push(measure_renderer_crash_recovery(&mut rpc, &s1, &p2, url, iter).await);

        #[cfg(target_os = "linux")]
        browser_crash_ms.push(measure_browser_crash_recovery(&mut rpc, &run_id, url, iter).await);

        let t_teardown = Instant::now();
        rpc.call("run.finish", &json!({ "run_id": run_id })).await;
        teardown_ms.push(t_teardown.elapsed().as_secs_f64() * 1_000.0);
    }

    rpc.close().await;

    let mut phases = serde_json::Map::new();
    phases.insert("open".to_owned(), summarize_ms(open_ms));
    phases.insert("page_reuse".to_owned(), summarize_ms(page_reuse_ms));
    phases.insert("session_reuse".to_owned(), summarize_ms(session_reuse_ms));
    phases.insert(
        "renderer_crash_recovery".to_owned(),
        summarize_ms(renderer_crash_ms),
    );
    #[cfg(target_os = "linux")]
    if !browser_crash_ms.is_empty() {
        phases.insert(
            "browser_crash_recovery".to_owned(),
            summarize_ms(browser_crash_ms),
        );
    }
    phases.insert("teardown".to_owned(), summarize_ms(teardown_ms));

    json!({
        "benchmark": "pool-lifecycle",
        "chrome_for_testing_build": CHROME_FOR_TESTING_BUILD,
        "samples": config.samples,
        "phases": phases,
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

    let home = env.home().to_path_buf();
    let report = runtime.block_on(async move {
        let (url, server_task) = start_fixture_server(FIXTURE_HTML, "/pool").await;
        let (network, dialer) = transport::in_memory();
        let deps = dependencies(&home, &cache, 4701);
        let (served, report) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            run_suite(&dialer, &url, &config)
        );
        served.expect("invariant: engine exits cleanly");
        server_task.abort();
        report
    });

    clean_crash_dumps(env.crash_dump_folder());
    drop(env);

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
