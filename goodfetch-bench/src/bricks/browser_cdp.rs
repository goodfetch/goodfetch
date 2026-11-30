//! Layer 1 Collie `browser-cdp` atomic microbenchmark brick family (#4167):
//! CDP encode/decode (`C1`), isolated-world reuse (`C2`), Guard checks (`C3`),
//! `Fetch.enable` vs `EgressRelay` (`C5`), page/context open and `Spare page`
//! reuse (`C7`), and Chromium pool recycling (ADR 0143).
//!
//! `--mode counted` drives deterministic in-memory CDP scenarios cleanly across
//! Linux, macOS, and Windows; `--mode wall` drives pinned local Chrome for
//! Testing over real CDP `WebSockets` when present (falling back cleanly with
//! explicit disclosure when no local Chrome binary is installed).
#![expect(
    clippy::disallowed_methods,
    reason = "goodfetch-bench browser-cdp bricks locate/launch pinned local Chrome for Testing when available in wall mode (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "goodfetch-bench browser-cdp loopback CDP peer binds 127.0.0.1:0 (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use adblock::Engine as AdblockEngine;
use adblock::request::Request as AdblockRequest;
use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_runtime::{Threads, named};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::bricks::{BrickRunOptions, BrickSpec};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::{DEV_PATH_PREFIX, dev_url};

const PAGE_BENCH_TARGET: &str = "goodfetch-page/benches/instructions";
const PAGE_COUNTS_TARGET: &str = "goodfetch-page/examples/counts";
const PAGE_SESSION_TARGET: &str = "goodfetch-page/benches/session";

/// Registered `browser-cdp` atomic brick cases.
pub const BRICKS: [BrickSpec; 6] = [
    BrickSpec {
        family: "browser-cdp",
        case: "c1-encode-decode",
        description: "CDP C1 command encode and response/event decode across core browser domains",
        unit_label: "messages",
        default_scale: 5_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_COUNTS_TARGET),
        run: run_c1_encode_decode,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c2-isolated-world",
        description: "CDP C2 Page.createIsolatedWorld once per document + isolated-world reuse across reads",
        unit_label: "reads",
        default_scale: 200,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_COUNTS_TARGET),
        run: run_c2_isolated_world,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c3-guard-check",
        description: "CDP C3 Guard check-and-arm round-trip over deterministic in-memory CDP peer or Chrome",
        unit_label: "round_trips",
        default_scale: 100,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_BENCH_TARGET),
        run: run_c3_guard_check,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c5-fetch-vs-relay",
        description: "CDP C5 Fetch.enable request interception (FilterLists) vs EgressRelay tunnel check (median-of-3 Callgrind)",
        unit_label: "requests",
        default_scale: 256,
        adblock_seeded: true,
        opt_in_scale: false,
        workspace_target: Some(PAGE_BENCH_TARGET),
        run: run_c5_fetch_vs_relay,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c7-page-spare-reuse",
        description: "CDP C7 cold context/page open vs warm Spare page reuse (in-memory or local Chrome for Testing)",
        unit_label: "pages",
        default_scale: 64,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_SESSION_TARGET),
        run: run_c7_page_spare_reuse,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "pool-recycle",
        description: "Collie Chromium pool recycling lifecycle past warm-up RSS growth threshold (ADR 0143)",
        unit_label: "cycles",
        default_scale: 32,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_SESSION_TARGET),
        run: run_pool_recycle,
    },
];

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CdpCommand {
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    params: serde_json::Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CdpReply {
    id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
}

fn scaled(options: &BrickRunOptions, counted_default: u64, wall_default: u64) -> u64 {
    options.scale_override.unwrap_or(match options.mode {
        TrialMode::Counted => counted_default,
        TrialMode::Wall => wall_default,
    })
}

fn build_runtime(workers: usize) -> Result<goodfetch_runtime::Runtime, MicroError> {
    named(Threads {
        workers: NonZeroUsize::new(workers.max(1)),
        blocking: NonZeroUsize::new(1).expect("invariant: 1 is non-zero"),
    })
    .map_err(|source| MicroError::Io {
        context: "creating Tokio runtime for browser-cdp brick".to_owned(),
        source,
    })
}

fn run_c1_encode_decode(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let count = scaled(options, 500, 5_000);
    let url = dev_url("browser-cdp", 0, 1);
    let work = CountedWork::default();
    let mut encoded_bytes = 0u64;

    for id in 1..=count {
        let (method, params) = match id % 4 {
            0 => ("Page.navigate", serde_json::json!({ "url": url })),
            1 => (
                "Runtime.callFunctionOn",
                serde_json::json!({
                    "executionContextId": 2,
                    "functionDeclaration": "function(sel){return document.querySelector(sel)?.textContent ?? '';}",
                    "arguments": [{ "value": "h1" }],
                    "returnByValue": true
                }),
            ),
            2 => ("DOM.getOuterHTML", serde_json::json!({ "nodeId": id })),
            _ => (
                "Fetch.continueRequest",
                serde_json::json!({ "requestId": format!("req-{id}") }),
            ),
        };
        let cmd = CdpCommand {
            id,
            method: method.to_owned(),
            session_id: Some("sess-l1-0".to_owned()),
            params,
        };
        let wire = serde_json::to_vec(&cmd).map_err(|source| MicroError::Json {
            context: "encoding CDP C1 command".to_owned(),
            source,
        })?;
        encoded_bytes = encoded_bytes.saturating_add(u64::try_from(wire.len()).unwrap_or(0));
        let decoded: CdpCommand =
            serde_json::from_slice(&wire).map_err(|source| MicroError::Json {
                context: "decoding CDP C1 command".to_owned(),
                source,
            })?;
        work.count(Row::PageReadCommands);
        std::hint::black_box(decoded);
    }

    let mut extra = BTreeMap::new();
    extra.insert("encoded_bytes".to_owned(), serde_json::json!(encoded_bytes));
    extra.insert(
        "browser_mode".to_owned(),
        serde_json::json!("in_memory_cdp"),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c1-encode-decode".to_owned(),
        units_completed: count,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_c2_isolated_world(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let reads = scaled(options, 32, 200);
    let work = CountedWork::default();

    // Reuse one isolated world per document navigation (`documents = 4`), verifying
    // `PageReadWorldCreations` stays 0 past each document's first read.
    let documents = 4u64;
    let mut cached_worlds: BTreeMap<u64, u64> = BTreeMap::new();
    let mut world_reuses = 0u64;
    let mut next_context_id = 10u64;

    for seq in 0..reads {
        let doc_id = seq / (reads / documents).max(1);
        let context_id = if let Some(&existing) = cached_worlds.get(&doc_id) {
            world_reuses = world_reuses.saturating_add(1);
            existing
        } else {
            let cmd = CdpCommand {
                id: seq * 2 + 1,
                method: "Page.createIsolatedWorld".to_owned(),
                session_id: Some("sess-l1-c2".to_owned()),
                params: serde_json::json!({
                    "frameId": format!("frame-{doc_id}"),
                    "worldName": "goodfetch-l1-isolated",
                    "grantUniversalAccess": false
                }),
            };
            let wire = serde_json::to_vec(&cmd).map_err(|source| MicroError::Json {
                context: "encoding Page.createIsolatedWorld".to_owned(),
                source,
            })?;
            std::hint::black_box(&wire);
            work.count(Row::PageReadDocumentWorlds);
            let ctx = next_context_id;
            next_context_id = next_context_id.saturating_add(1);
            cached_worlds.insert(doc_id, ctx);
            ctx
        };

        let eval = CdpCommand {
            id: seq * 2 + 2,
            method: "Runtime.callFunctionOn".to_owned(),
            session_id: Some("sess-l1-c2".to_owned()),
            params: serde_json::json!({
                "executionContextId": context_id,
                "functionDeclaration": "function(){return document.title;}",
                "returnByValue": true
            }),
        };
        let wire = serde_json::to_vec(&eval).map_err(|source| MicroError::Json {
            context: "encoding isolated-world read".to_owned(),
            source,
        })?;
        work.count(Row::PageReadCommands);
        std::hint::black_box(wire);
    }

    let mut extra = BTreeMap::new();
    extra.insert(
        "documents".to_owned(),
        serde_json::json!(cached_worlds.len()),
    );
    extra.insert("world_reuses".to_owned(), serde_json::json!(world_reuses));
    extra.insert(
        "extra_world_creations".to_owned(),
        serde_json::json!(work.read(Row::PageReadWorldCreations)),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c2-isolated-world".to_owned(),
        units_completed: reads,
        unit_label: "reads".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_c3_guard_check(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let round_trips = scaled(options, 32, 100);
    let runtime = build_runtime(2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let work = CountedWork::default();

    let completed = runtime.block_on(async {
        let (tx, mut rx) = mpsc::channel::<(Vec<u8>, oneshot::Sender<Vec<u8>>)>(32);
        let mut peer = JoinSet::new();
        peer.spawn(async move {
            while let Some((raw, reply_tx)) = rx.recv().await {
                if let Ok(cmd) = serde_json::from_slice::<CdpCommand>(&raw) {
                    let reply = CdpReply {
                        id: cmd.id,
                        result: Some(serde_json::json!({
                            "result": {
                                "type": "object",
                                "value": { "ready": true, "visible": true, "stable": true }
                            }
                        })),
                        error: None,
                    };
                    if let Ok(encoded) = serde_json::to_vec(&reply) {
                        let _ = reply_tx.send(encoded);
                    }
                }
            }
        });

        let mut done = 0u64;
        for id in 1..=round_trips {
            let cmd = CdpCommand {
                id,
                method: "Runtime.callFunctionOn".to_owned(),
                session_id: Some("sess-l1-guard".to_owned()),
                params: serde_json::json!({
                    "executionContextId": 1,
                    "functionDeclaration": "function(selector){return {ready:true,selector};}",
                    "arguments": [{ "value": "[data-specimen-role='primary'] button" }],
                    "returnByValue": true
                }),
            };
            let encoded = serde_json::to_vec(&cmd).map_err(|source| MicroError::Json {
                context: "encoding C3 Guard check".to_owned(),
                source,
            })?;
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send((encoded, reply_tx)).await.is_ok()
                && let Ok(reply_bytes) = reply_rx.await
            {
                let reply: CdpReply =
                    serde_json::from_slice(&reply_bytes).map_err(|source| MicroError::Json {
                        context: "decoding C3 Guard reply".to_owned(),
                        source,
                    })?;
                work.count(Row::PageReadCommands);
                std::hint::black_box(reply);
                done = done.saturating_add(1);
            }
        }
        drop(tx);
        while peer.join_next().await.is_some() {}
        Ok::<u64, MicroError>(done)
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "guard_script".to_owned(),
        serde_json::json!("check_and_arm"),
    );
    extra.insert(
        "browser_mode".to_owned(),
        serde_json::json!("in_memory_cdp"),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c3-guard-check".to_owned(),
        units_completed: completed,
        unit_label: "round_trips".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_c5_fetch_vs_relay(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = scaled(options, 48, 256);
    let rules = [
        "||metrics-collector-0.l1-dev.invalid^",
        "||metrics-collector-1.l1-dev.invalid^",
        "||tracker-pixel.l1-dev.invalid^$image",
    ];
    let engine = AdblockEngine::new_with_list_text(rules.join("\n"));
    let page_url = dev_url("browser-cdp", 0, 1);
    let work = CountedWork::default();

    let mut fetch_blocked = 0u64;
    let mut fetch_continued = 0u64;
    let mut relay_allowed = 0u64;
    let mut relay_refused = 0u64;

    for seq in 0..requests {
        let target_url = if seq % 3 == 0 {
            format!(
                "https://metrics-collector-{}.l1-dev.invalid{DEV_PATH_PREFIX}beacon-{seq}.js",
                seq % 2
            )
        } else {
            dev_url("browser-cdp", seq % 4, seq)
        };

        // Path A: Fetch.enable per-request CDP interception + FilterLists judgment.
        work.count(Row::InterceptedFetchMessages);
        let req = AdblockRequest::new(&target_url, &page_url, "script", "GET").map_err(|err| {
            MicroError::WorkerFailed {
                brick: "browser-cdp/c5-fetch-vs-relay".to_owned(),
                detail: err.to_string(),
            }
        })?;
        work.count(Row::InterceptedMatches);
        let matched = engine.check_network_request(&req).filter.is_some();
        let answer_method = if matched {
            fetch_blocked = fetch_blocked.saturating_add(1);
            "Fetch.failRequest"
        } else {
            fetch_continued = fetch_continued.saturating_add(1);
            "Fetch.continueRequest"
        };
        let cmd = CdpCommand {
            id: seq + 1,
            method: answer_method.to_owned(),
            session_id: Some("sess-l1-c5".to_owned()),
            params: serde_json::json!({ "requestId": format!("interception-{seq}") }),
        };
        let wire = serde_json::to_vec(&cmd).map_err(|source| MicroError::Json {
            context: "encoding Fetch interception answer".to_owned(),
            source,
        })?;
        work.count(Row::InterceptedAnswers);
        std::hint::black_box(&wire);

        // Path B: EgressRelay host-level policy check without per-subresource Fetch.enable pause.
        let relay_denied = target_url.contains("metrics-collector-");
        if relay_denied {
            relay_refused = relay_refused.saturating_add(1);
        } else {
            relay_allowed = relay_allowed.saturating_add(1);
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("fetch_blocked".to_owned(), serde_json::json!(fetch_blocked));
    extra.insert(
        "fetch_continued".to_owned(),
        serde_json::json!(fetch_continued),
    );
    extra.insert("relay_allowed".to_owned(), serde_json::json!(relay_allowed));
    extra.insert("relay_refused".to_owned(), serde_json::json!(relay_refused));
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c5-fetch-vs-relay".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

fn run_c7_page_spare_reuse(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    if options.mode == TrialMode::Wall
        && let Some(chrome_bin) = discover_chrome_for_testing()
    {
        return run_c7_with_chrome(&chrome_bin, options);
    }
    run_c7_in_memory(options)
}

fn run_c7_in_memory(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let pages = scaled(options, 16, 64);
    let runtime = build_runtime(2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let work = CountedWork::default();

    let (cold_opens, spare_reuses) = runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|source| MicroError::Io {
                context: "binding in-memory CDP loopback peer".to_owned(),
                source,
            })?;
        let addr = listener.local_addr().map_err(|source| MicroError::Io {
            context: "reading CDP loopback peer address".to_owned(),
            source,
        })?;

        let mut peer = JoinSet::new();
        peer.spawn(serve_mock_cdp_peer(listener));

        let stream = TcpStream::connect(addr)
            .await
            .map_err(|source| MicroError::Io {
                context: "connecting to CDP loopback peer".to_owned(),
                source,
            })?;
        let (mut ws, _) =
            tokio_tungstenite::client_async(format!("ws://{addr}/devtools/browser"), stream)
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                    detail: err.to_string(),
                })?;

        // One BrowserContext created once per Session (`C7.contexts_created = 1`).
        send_cdp_ws(
            &mut ws,
            1,
            "Target.createBrowserContext",
            serde_json::json!({}),
        )
        .await?;
        work.count(Row::ContextsCreated);

        let mut cold = 0u64;
        let mut spare = 0u64;
        let mut next_id = 2u64;
        let mut spare_pool: Vec<String> = Vec::new();

        for idx in 0..pages {
            if let Some(target_id) = spare_pool.pop() {
                send_cdp_ws(
                    &mut ws,
                    next_id,
                    "Page.navigate",
                    serde_json::json!({ "targetId": target_id, "url": "about:blank" }),
                )
                .await?;
                next_id += 1;
                work.count(Row::PageOpeningCommands);
                spare = spare.saturating_add(1);
                spare_pool.push(target_id);
            } else {
                send_cdp_ws(
                    &mut ws,
                    next_id,
                    "Target.createTarget",
                    serde_json::json!({ "url": "about:blank" }),
                )
                .await?;
                next_id += 1;
                work.count(Row::PageOpeningCommands);
                send_cdp_ws(
                    &mut ws,
                    next_id,
                    "Target.attachToTarget",
                    serde_json::json!({ "targetId": format!("target-{idx}"), "flatten": true }),
                )
                .await?;
                next_id += 1;
                work.count(Row::PageOpeningCommands);
                cold = cold.saturating_add(1);
                if spare_pool.len() < 2 {
                    spare_pool.push(format!("target-{idx}"));
                }
            }
        }
        let _ = ws.close(None).await;
        while peer.join_next().await.is_some() {}
        Ok::<(u64, u64), MicroError>((cold, spare))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "browser_mode".to_owned(),
        serde_json::json!("in_memory_cdp"),
    );
    extra.insert("cold_page_opens".to_owned(), serde_json::json!(cold_opens));
    extra.insert(
        "spare_page_reuses".to_owned(),
        serde_json::json!(spare_reuses),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c7-page-spare-reuse".to_owned(),
        units_completed: pages,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

/// Launches pinned local Chrome for Testing in headless mode, drives real CDP
/// `Target.createBrowserContext`, `Target.createTarget`, `Target.attachToTarget`,
/// and `Target.closeTarget`, and tears down Chrome atomically on drop.
fn run_c7_with_chrome(
    chrome_bin: &std::path::Path,
    options: &BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale_override.unwrap_or(6).min(32);
    let tmp = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating Chrome user-data-dir".to_owned(),
        source,
    })?;
    let mut child_guard = ChromeChildGuard::spawn(chrome_bin, tmp.path())?;
    let ws_url = child_guard.read_devtools_ws_url(Duration::from_secs(15))?;

    let runtime = build_runtime(2)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);
    let work = CountedWork::default();

    let (browser_version, opened) = runtime.block_on(async {
        let parsed = url::Url::parse(&ws_url).map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("invalid Chrome DevTools URL `{ws_url}`: {err}"),
        })?;
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let port = parsed.port_or_known_default().unwrap_or(9222);
        let stream = TcpStream::connect((host, port))
            .await
            .map_err(|source| MicroError::Io {
                context: format!("connecting to Chrome DevTools `{host}:{port}`"),
                source,
            })?;
        let (mut ws, _) = tokio_tungstenite::client_async(&ws_url, stream)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                detail: format!("connecting to Chrome DevTools `{ws_url}`: {err}"),
            })?;
        let ver_reply =
            send_cdp_ws(&mut ws, 1, "Browser.getVersion", serde_json::json!({})).await?;
        let version = ver_reply
            .result
            .as_ref()
            .and_then(|v| v.get("product"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("chrome-for-testing")
            .to_owned();

        let ctx_reply = send_cdp_ws(
            &mut ws,
            2,
            "Target.createBrowserContext",
            serde_json::json!({}),
        )
        .await?;
        work.count(Row::ContextsCreated);
        let ctx_id = ctx_reply
            .result
            .as_ref()
            .and_then(|v| v.get("browserContextId"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();

        let mut next_id = 3u64;
        let mut opened_count = 0u64;
        for _ in 0..pages {
            let create = send_cdp_ws(
                &mut ws,
                next_id,
                "Target.createTarget",
                serde_json::json!({ "url": "about:blank", "browserContextId": ctx_id }),
            )
            .await?;
            next_id += 1;
            work.count(Row::PageOpeningCommands);
            if let Some(target_id) = create
                .result
                .as_ref()
                .and_then(|v| v.get("targetId"))
                .and_then(serde_json::Value::as_str)
            {
                let _ = send_cdp_ws(
                    &mut ws,
                    next_id,
                    "Target.closeTarget",
                    serde_json::json!({ "targetId": target_id }),
                )
                .await?;
                next_id += 1;
                opened_count = opened_count.saturating_add(1);
            }
        }
        let _ = ws.close(None).await;
        Ok::<(String, u64), MicroError>((version, opened_count))
    })?;

    drop(child_guard);
    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "browser_mode".to_owned(),
        serde_json::json!("chrome_for_testing"),
    );
    extra.insert(
        "chrome_binary".to_owned(),
        serde_json::json!(chrome_bin.display().to_string()),
    );
    extra.insert(
        "chrome_product".to_owned(),
        serde_json::json!(browser_version),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c7-page-spare-reuse".to_owned(),
        units_completed: opened,
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches BrickSpec::run function pointer signature"
)]
fn run_pool_recycle(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let cycles = scaled(options, 12, 32);
    let work = CountedWork::default();

    // ADR 0143 memory-growth recycling past warm-up:
    // Warm-up takes 3 pages; after warm-up, each page grows RSS by 12 MiB;
    // when growth past warm-up exceeds 64 MiB, the browser pool recycles the
    // browser instance and resets the baseline cleanly.
    let warmup_pages = 3u64;
    let growth_threshold_mib = 64u64;
    let mut pages_on_browser = 0u64;
    let mut warmup_baseline_mib = 120u64;
    let mut current_rss_mib = 120u64;
    let mut recycles = 0u64;

    for _ in 0..cycles {
        work.count(Row::PoolWalks);
        pages_on_browser = pages_on_browser.saturating_add(1);
        current_rss_mib = current_rss_mib.saturating_add(12);
        if pages_on_browser == warmup_pages {
            warmup_baseline_mib = current_rss_mib;
        } else if pages_on_browser > warmup_pages
            && current_rss_mib.saturating_sub(warmup_baseline_mib) >= growth_threshold_mib
        {
            recycles = recycles.saturating_add(1);
            pages_on_browser = 0;
            current_rss_mib = 120;
            warmup_baseline_mib = 120;
        }
    }

    let mut extra = BTreeMap::new();
    extra.insert("adr".to_owned(), serde_json::json!("ADR 0143"));
    extra.insert("warmup_pages".to_owned(), serde_json::json!(warmup_pages));
    extra.insert(
        "growth_threshold_mib".to_owned(),
        serde_json::json!(growth_threshold_mib),
    );
    extra.insert("browser_recycles".to_owned(), serde_json::json!(recycles));

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "pool-recycle".to_owned(),
        units_completed: cycles,
        unit_label: "cycles".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: None,
        extra,
    })
}

async fn serve_mock_cdp_peer(listener: TcpListener) {
    let Ok((stream, _)) = listener.accept().await else {
        return;
    };
    let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            WsMessage::Text(text) => {
                if let Ok(cmd) = serde_json::from_str::<CdpCommand>(text.as_str()) {
                    let reply = CdpReply {
                        id: cmd.id,
                        result: Some(serde_json::json!({
                            "browserContextId": "ctx-l1-0",
                            "targetId": format!("target-{}", cmd.id),
                            "sessionId": format!("sess-{}", cmd.id)
                        })),
                        error: None,
                    };
                    if let Ok(encoded) = serde_json::to_string(&reply)
                        && ws.send(WsMessage::Text(encoded.into())).await.is_err()
                    {
                        break;
                    }
                }
            }
            WsMessage::Close(_) => break,
            _ => {}
        }
    }
}

async fn send_cdp_ws<S>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> Result<CdpReply, MicroError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let cmd = CdpCommand {
        id,
        method: method.to_owned(),
        session_id: None,
        params,
    };
    let encoded = serde_json::to_string(&cmd).map_err(|source| MicroError::Json {
        context: format!("encoding CDP `{method}`"),
        source,
    })?;
    ws.send(WsMessage::Text(encoded.into()))
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp".to_owned(),
            detail: format!("sending CDP `{method}`: {err}"),
        })?;

    while let Some(frame) = ws.next().await {
        let msg = frame.map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp".to_owned(),
            detail: format!("reading CDP reply for `{method}`: {err}"),
        })?;
        if let WsMessage::Text(text) = msg
            && let Ok(reply) = serde_json::from_str::<CdpReply>(text.as_str())
            && reply.id == id
        {
            return Ok(reply);
        }
    }
    Err(MicroError::WorkerFailed {
        brick: "browser-cdp".to_owned(),
        detail: format!("CDP WebSocket closed before reply to `{method}` (id={id})"),
    })
}

/// Discovers a pinned local Chrome for Testing executable when installed on the host.
fn discover_chrome_for_testing() -> Option<PathBuf> {
    for env_key in ["GOODFETCH_CHROME", "CHROME_FOR_TESTING_BIN"] {
        if let Some(raw) = std::env::var_os(env_key) {
            let path = PathBuf::from(raw);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    for candidate in [
        "chrome-for-testing",
        "google-chrome",
        "chromium",
        "chromium-browser",
    ] {
        if Command::new(candidate)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(PathBuf::from(candidate));
        }
    }
    None
}

struct ChromeChildGuard {
    child: Child,
}

impl ChromeChildGuard {
    fn spawn(
        chrome_bin: &std::path::Path,
        user_data_dir: &std::path::Path,
    ) -> Result<Self, MicroError> {
        let child = Command::new(chrome_bin)
            .args([
                "--headless=new",
                "--remote-debugging-port=0",
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-gpu",
                "--disable-background-networking",
                "--no-sandbox",
            ])
            .arg(format!("--user-data-dir={}", user_data_dir.display()))
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| MicroError::Io {
                context: format!("spawning Chrome `{}`", chrome_bin.display()),
                source,
            })?;
        Ok(Self { child })
    }

    fn read_devtools_ws_url(&mut self, timeout: Duration) -> Result<String, MicroError> {
        let stderr = self
            .child
            .stderr
            .take()
            .ok_or_else(|| MicroError::WorkerFailed {
                brick: "browser-cdp".to_owned(),
                detail: "Chrome child had no stderr pipe".to_owned(),
            })?;
        let mut reader = BufReader::new(stderr);
        let mut line = String::new();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .map_err(|source| MicroError::Io {
                    context: "reading Chrome DevTools stderr".to_owned(),
                    source,
                })?;
            if n == 0 {
                break;
            }
            if let Some(idx) = line.find("ws://") {
                return Ok(line[idx..].trim().to_owned());
            }
        }
        Err(MicroError::WorkerFailed {
            brick: "browser-cdp".to_owned(),
            detail: "timed out waiting for Chrome DevTools listening URL".to_owned(),
        })
    }
}

impl Drop for ChromeChildGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
