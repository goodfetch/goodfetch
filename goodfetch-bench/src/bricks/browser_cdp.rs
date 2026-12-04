//! Layer 1 Collie `browser-cdp` atomic microbenchmark brick family (#4167):
//! real `goodfetch-cdp` (`Connection`, `Driver`, `Framer`, `generated::*`)
//! encode/decode (`C1`), isolated-world reuse (`C2`), Guard check-and-arm
//! (`C3` via `goodfetch-page::locator::wrap_call_function`), `Fetch.enable`
//! interception (`goodfetch-clean-up-rules::FilterLists`) vs `EgressRelay`
//! request head + `goodfetch-engine::egress` (`C5`), cold vs warm `Spare page`
//! reuse (`C7` with `Target.createTarget` / `Target.attachToTarget` /
//! `Target.closeTarget`), and Chromium pool recycling lifecycle (ADR 0143).
//!
//! `--mode counted` drives deterministic in-memory CDP sessions through
//! `goodfetch-cdp::Connection` across Linux, macOS, and Windows. `--mode wall`
//! locates Collie's pinned Chrome for Testing through
//! `goodfetch-engine::browser_cache` (from `GOODFETCH_BROWSERS_PATH` /
//! `GOODFETCH_HOME` resolved in `main`), driving live Chrome over WebSocket
//! CDP when installed and explicitly disclosing unavailability otherwise.
//!
//! Size: one concern, the Layer 1 `browser-cdp` brick family (`C1`/`C2`/`C3`/`C5`/`C7`/ADR 0143)
//! kept together so its shared in-memory CDP peer, typed command helpers, and pinned Chrome
//! lifecycle guard stay consistent across counted and wall modes.

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_cdp::generated::{fetch, runtime, target};
use goodfetch_cdp::{Connection, Framer, SessionId};
use goodfetch_clean_up_rules::matching::{Choices, Request as RuleRequest, ResourceKind, judge};
use goodfetch_clean_up_rules::never_block::NeverBlock;
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::browser_cache::{CacheLocation, Platform};
use goodfetch_engine::egress::{
    Judgment as EgressJudgment, Policy as EgressPolicy, Request as EgressRequest, RequestKind,
    judge as judge_egress,
};
use goodfetch_page::locator::wrap_call_function;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, DuplexStream};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;

use crate::bricks::{BrickRunOptions, BrickSpec, build_runtime};
use crate::schema::{CountingVfsMetrics, MicroError, TrialMode, WorkerOutput};
use crate::telemetry::{TokioMetricsSnapshot, snapshot_counted_work};
use crate::workloads::{DEV_PATH_PREFIX, dev_url};

const PAGE_BENCH_TARGET: &str = "goodfetch-page/benches/instructions";
const PAGE_COUNTS_TARGET: &str = "goodfetch-page/examples/counts-page";
const PAGE_SESSION_TARGET: &str = "goodfetch-page/benches/session";
const CDP_TIMEOUT: Duration = Duration::from_secs(5);

/// Registered `browser-cdp` atomic brick cases.
pub const BRICKS: [BrickSpec; 6] = [
    BrickSpec {
        family: "browser-cdp",
        case: "c1-encode-decode",
        description: "Real goodfetch-cdp C1 command encode and response decode via Connection + Driver + Framer",
        unit_label: "messages",
        default_scale: 2_000,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_COUNTS_TARGET),
        run: run_c1_encode_decode,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c2-isolated-world",
        description: "Real goodfetch-cdp C2 Page.createIsolatedWorld once per document + Runtime.callFunctionOn reuse",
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
        description: "Real goodfetch-cdp + goodfetch-page C3 Guard check-and-arm round-trips",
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
        description: "Real goodfetch-cdp Fetch.continueRequest + FilterLists::embedded vs EgressRelay head + egress::judge (median-of-3 Callgrind)",
        unit_label: "requests",
        default_scale: 128,
        adblock_seeded: true,
        opt_in_scale: false,
        workspace_target: Some(PAGE_BENCH_TARGET),
        run: run_c5_fetch_vs_relay,
    },
    BrickSpec {
        family: "browser-cdp",
        case: "c7-page-spare-reuse",
        description: "Real CDP C7 cold Target.createTarget/attachToTarget/closeTarget vs warm Spare page reuse (in-memory or pinned Chrome for Testing)",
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
        description: "Collie browser pool session recycling over real goodfetch-cdp Target attach/close lifecycles (ADR 0143)",
        unit_label: "cycles",
        default_scale: 32,
        adblock_seeded: false,
        opt_in_scale: false,
        workspace_target: Some(PAGE_SESSION_TARGET),
        run: run_pool_recycle,
    },
];

/// Deterministic in-memory CDP browser peer speaking null-delimited CDP pipe
/// frames (`goodfetch_cdp::Framer`), answering every command domain exercised
/// by C1/C2/C3/C5/C7 and pool recycling.
async fn run_in_memory_cdp_browser(mut stream: DuplexStream) {
    let mut framer = Framer::default();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut next_context: i64 = 1;
    let mut next_target: u64 = 1;
    let mut next_session: u64 = 1;

    loop {
        while let Some(frame) = framer
            .next_frame()
            .expect("invariant: goodfetch-cdp client writes valid frames")
        {
            let Ok(command) = serde_json::from_slice::<Value>(&frame) else {
                return;
            };
            let id = command.get("id").cloned().unwrap_or(json!(0));
            let method = command.get("method").and_then(Value::as_str).unwrap_or("");

            let result = match method {
                "Page.createIsolatedWorld" => {
                    let ctx = next_context;
                    next_context += 1;
                    json!({ "executionContextId": ctx })
                }
                "Runtime.callFunctionOn" => json!({
                    "result": {
                        "type": "object",
                        "value": { "state": "armed", "x": 180.5, "y": 120.0 }
                    }
                }),
                "Target.createTarget" => {
                    let tid = format!("target-{next_target}");
                    next_target += 1;
                    json!({ "targetId": tid })
                }
                "Target.attachToTarget" => {
                    let sid = format!("session-{next_session}");
                    next_session += 1;
                    json!({ "sessionId": sid })
                }
                "Target.closeTarget" => json!({ "success": true }),
                _ => json!({}),
            };

            let mut encoded = serde_json::to_vec(&json!({ "id": id, "result": result }))
                .expect("invariant: CDP reply encodes");
            encoded.push(0);
            if stream.write_all(&encoded).await.is_err() {
                return;
            }
        }
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(n) => framer.push(&buffer[..n]),
        }
    }
}

fn call_function_params(
    declaration: &str,
    execution_context_id: Option<i64>,
) -> runtime::CallFunctionOnParams {
    runtime::CallFunctionOnParams {
        function_declaration: declaration.to_owned(),
        object_id: None,
        arguments: None,
        silent: Some(true),
        return_by_value: Some(true),
        generate_preview: None,
        user_gesture: None,
        await_promise: Some(false),
        execution_context_id,
        object_group: None,
        throw_on_side_effect: None,
        unique_context_id: None,
        serialization_options: None,
    }
}

fn create_target_params(url: &str) -> target::CreateTargetParams {
    target::CreateTargetParams {
        url: url.to_owned(),
        left: None,
        top: None,
        width: None,
        height: None,
        window_state: None,
        browser_context_id: None,
        enable_begin_frame_control: None,
        new_window: None,
        background: None,
        for_tab: None,
        hidden: None,
        focus: None,
    }
}

fn run_c1_encode_decode(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let messages = options.scale(250, 2_000);
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/c1-encode-decode", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let completed = runtime.block_on(async {
        let (client, peer) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        let session = SessionId("c1-session-1".to_owned());
        let script = wrap_call_function("() => ({ ready: true })");

        let client_fut =
            async {
                let mut done = 0u64;
                for idx in 0..messages {
                    match idx % 4 {
                        0 => {
                            let params = call_function_params(&script, Some(1));
                            let _ = connection
                                .send(Some(&session), &params, CDP_TIMEOUT)
                                .await
                                .map_err(|err| MicroError::WorkerFailed {
                                    brick: "browser-cdp/c1-encode-decode".to_owned(),
                                    detail: format!("Runtime.callFunctionOn failed: {err}"),
                                })?;
                        }
                        1 => {
                            let params = fetch::ContinueRequestParams {
                                request_id: format!("req-{idx}"),
                                url: None,
                                method: None,
                                post_data: None,
                                headers: None,
                                intercept_response: None,
                            };
                            let _ = connection
                                .send(Some(&session), &params, CDP_TIMEOUT)
                                .await
                                .map_err(|err| MicroError::WorkerFailed {
                                    brick: "browser-cdp/c1-encode-decode".to_owned(),
                                    detail: format!("Fetch.continueRequest failed: {err}"),
                                })?;
                        }
                        2 => {
                            let params = create_target_params("about:blank");
                            let _ = connection.send(None, &params, CDP_TIMEOUT).await.map_err(
                                |err| MicroError::WorkerFailed {
                                    brick: "browser-cdp/c1-encode-decode".to_owned(),
                                    detail: format!("Target.createTarget failed: {err}"),
                                },
                            )?;
                        }
                        _ => {
                            let _ = connection
                                .send_raw(
                                    "Page.navigate",
                                    Some(&session),
                                    json!({ "url": dev_url("browser-cdp", 1, idx) }),
                                    CDP_TIMEOUT,
                                )
                                .await
                                .map_err(|err| MicroError::WorkerFailed {
                                    brick: "browser-cdp/c1-encode-decode".to_owned(),
                                    detail: format!("Page.navigate failed: {err}"),
                                })?;
                        }
                    }
                    done = done.saturating_add(1);
                }
                drop(connection);
                Ok::<u64, MicroError>(done)
            };

        let (_, res, ()) = tokio::join!(driver.run(), client_fut, run_in_memory_cdp_browser(peer));
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert(
        "cdp_backend".to_owned(),
        serde_json::json!("goodfetch_cdp_connection"),
    );
    extra.insert(
        "messages_exchanged".to_owned(),
        serde_json::json!(completed),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c1-encode-decode".to_owned(),
        units_completed: completed,
        unit_label: "messages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_c2_isolated_world(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let total_reads = options.scale(32, 200);
    let reads_per_document: u64 = 16;
    let documents = total_reads.div_ceil(reads_per_document).max(1);
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/c2-isolated-world", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (worlds_created, reads_done) = runtime.block_on(async {
        let (client, peer) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        let session = SessionId("c2-session-1".to_owned());
        let read_script = wrap_call_function("() => document.title");

        let client_fut = async {
            let mut worlds = 0u64;
            let mut reads = 0u64;
            for doc_idx in 0..documents {
                // C2 invariant: create isolated world ONCE per document, then reuse it for every read.
                let reply = connection
                    .send_raw(
                        "Page.createIsolatedWorld",
                        Some(&session),
                        json!({
                            "frameId": format!("frame-{doc_idx}"),
                            "worldName": "goodfetch-isolated",
                        }),
                        CDP_TIMEOUT,
                    )
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "browser-cdp/c2-isolated-world".to_owned(),
                        detail: format!("Page.createIsolatedWorld failed: {err}"),
                    })?;
                let ctx_id = reply
                    .get("executionContextId")
                    .and_then(Value::as_i64)
                    .unwrap_or(1);
                worlds = worlds.saturating_add(1);

                let remaining = total_reads.saturating_sub(reads);
                let doc_reads = remaining.min(reads_per_document);
                for _ in 0..doc_reads {
                    let params = call_function_params(&read_script, Some(ctx_id));
                    let _ = connection
                        .send(Some(&session), &params, CDP_TIMEOUT)
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "browser-cdp/c2-isolated-world".to_owned(),
                            detail: format!("isolated-world Runtime.callFunctionOn failed: {err}"),
                        })?;
                    reads = reads.saturating_add(1);
                }
            }
            drop(connection);
            Ok::<(u64, u64), MicroError>((worlds, reads))
        };

        let (_, res, ()) = tokio::join!(driver.run(), client_fut, run_in_memory_cdp_browser(peer));
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("documents".to_owned(), serde_json::json!(documents));
    extra.insert(
        "worlds_created".to_owned(),
        serde_json::json!(worlds_created),
    );
    extra.insert("reads_executed".to_owned(), serde_json::json!(reads_done));
    extra.insert(
        "worlds_per_document".to_owned(),
        serde_json::json!(worlds_created / documents.max(1)),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c2-isolated-world".to_owned(),
        units_completed: reads_done,
        unit_label: "reads".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_c3_guard_check(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let round_trips = options.scale(24, 100);
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/c3-guard-check", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let armed_count = runtime.block_on(async {
        let (client, peer) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        let session = SessionId("c3-session-1".to_owned());
        let check_script = wrap_call_function(
            "(el) => ({ state: 'armed', x: el ? 180.5 : 0, y: el ? 120.0 : 0 })",
        );

        let client_fut = async {
            let mut armed = 0u64;
            for _ in 0..round_trips {
                let params = call_function_params(&check_script, Some(1));
                let ret = connection
                    .send(Some(&session), &params, CDP_TIMEOUT)
                    .await
                    .map_err(|err| MicroError::WorkerFailed {
                        brick: "browser-cdp/c3-guard-check".to_owned(),
                        detail: format!("Guard check-and-arm failed: {err}"),
                    })?;
                if ret
                    .result
                    .value
                    .as_ref()
                    .and_then(|v| v.get("state"))
                    .and_then(Value::as_str)
                    == Some("armed")
                {
                    armed = armed.saturating_add(1);
                }
            }
            drop(connection);
            Ok::<u64, MicroError>(armed)
        };

        let (_, res, ()) = tokio::join!(driver.run(), client_fut, run_in_memory_cdp_browser(peer));
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("armed_targets".to_owned(), serde_json::json!(armed_count));
    extra.insert("transport".to_owned(), serde_json::json!("in_memory_cdp"));

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c3-guard-check".to_owned(),
        units_completed: armed_count,
        unit_label: "round_trips".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

async fn drive_c5_client(
    connection: Connection,
    requests: u64,
    source_url: &str,
    lists: &FilterLists,
    choices: &Choices,
    never_block: &NeverBlock,
    egress_policy: &EgressPolicy,
) -> Result<(u64, u64, u64, u64), MicroError> {
    let session = SessionId("c5-session-1".to_owned());
    let mut f_blocked = 0u64;
    let mut f_continued = 0u64;
    let mut r_allowed = 0u64;
    let mut r_blocked = 0u64;

    for idx in 0..requests {
        let (url, kind) = if idx % 3 == 0 {
            (
                "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js".to_owned(),
                ResourceKind::Script,
            )
        } else {
            (
                format!("https://cdn.l1-dev.invalid{DEV_PATH_PREFIX}/asset/{idx}.js"),
                ResourceKind::Script,
            )
        };
        let verdict = judge(
            &RuleRequest {
                url: &url,
                source_url,
                kind,
                method: "GET",
            },
            never_block,
            Some(lists),
            choices,
        );
        if verdict.sends_on() {
            let params = fetch::ContinueRequestParams {
                request_id: format!("fetch-{idx}"),
                url: None,
                method: None,
                post_data: None,
                headers: None,
                intercept_response: None,
            };
            let _ = connection
                .send(Some(&session), &params, CDP_TIMEOUT)
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "browser-cdp/c5-fetch-vs-relay".to_owned(),
                    detail: format!("Fetch.continueRequest failed: {err}"),
                })?;
            f_continued = f_continued.saturating_add(1);
        } else {
            let _ = connection
                .send_raw(
                    "Fetch.failRequest",
                    Some(&session),
                    json!({
                        "requestId": format!("fetch-{idx}"),
                        "errorReason": "BlockedByClient",
                    }),
                    CDP_TIMEOUT,
                )
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "browser-cdp/c5-fetch-vs-relay".to_owned(),
                    detail: format!("Fetch.failRequest failed: {err}"),
                })?;
            f_blocked = f_blocked.saturating_add(1);
        }

        let relay_host = if idx % 4 == 0 {
            "blocked.l1-dev.invalid"
        } else {
            "app.l1-dev.invalid"
        };
        let head_bytes = format!(
            "CONNECT {relay_host}:443 HTTP/1.1\r\nHost: {relay_host}:443\r\nProxy-Authorization: Basic YmVuY2g6dG9rZW4=\r\n\r\n"
        );
        goodfetch_page::fuzz_relay_request_head(head_bytes.as_bytes());
        let relay_url = format!("https://{relay_host}/");
        let egress_verdict = judge_egress(
            &EgressRequest {
                url: &relay_url,
                kind: RequestKind::Fetch,
            },
            egress_policy,
        );
        if matches!(egress_verdict, EgressJudgment::Allowed(_)) {
            r_allowed = r_allowed.saturating_add(1);
        } else {
            r_blocked = r_blocked.saturating_add(1);
        }
    }
    drop(connection);
    Ok((f_blocked, f_continued, r_allowed, r_blocked))
}

fn run_c5_fetch_vs_relay(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let requests = options.scale(32, 128);
    let lists = FilterLists::embedded().map_err(|err| MicroError::WorkerFailed {
        brick: "browser-cdp/c5-fetch-vs-relay".to_owned(),
        detail: format!("FilterLists::embedded() failed: {err}"),
    })?;
    let choices = Choices {
        ads: true,
        trackers: true,
        annoyances: true,
        extra: false,
        first_party_scripts: true,
        block_resources: Vec::new(),
    };
    let never_block = NeverBlock::default();
    let egress_policy = EgressPolicy::new(&["l1-dev.invalid"], &["blocked.l1-dev.invalid"])
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c5-fetch-vs-relay".to_owned(),
            detail: format!("building EgressPolicy failed: {err}"),
        })?;
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/c5-fetch-vs-relay", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let source_url = dev_url("browser-cdp", 5, 1);
    let (fetch_blocked, fetch_continued, relay_allowed, relay_blocked) =
        runtime.block_on(async {
            let (client, peer) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(client);
            let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
            let client_fut = drive_c5_client(
                connection,
                requests,
                &source_url,
                &lists,
                &choices,
                &never_block,
                &egress_policy,
            );
            let (_, res, ()) =
                tokio::join!(driver.run(), client_fut, run_in_memory_cdp_browser(peer));
            res
        })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("adblock_seeded".to_owned(), serde_json::json!(true));
    extra.insert("fetch_blocked".to_owned(), serde_json::json!(fetch_blocked));
    extra.insert(
        "fetch_continued".to_owned(),
        serde_json::json!(fetch_continued),
    );
    extra.insert("relay_allowed".to_owned(), serde_json::json!(relay_allowed));
    extra.insert("relay_blocked".to_owned(), serde_json::json!(relay_blocked));

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c5-fetch-vs-relay".to_owned(),
        units_completed: requests,
        unit_label: "requests".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

fn run_c7_page_spare_reuse(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    if options.mode == TrialMode::Wall {
        match locate_pinned_chrome(options) {
            Ok(chrome_bin) => return run_c7_live_chrome(&chrome_bin, options),
            Err(reason) => return run_c7_in_memory(options, Some(reason)),
        }
    }
    run_c7_in_memory(options, None)
}

async fn open_and_attach_target(
    connection: &Connection,
    label: &str,
) -> Result<(String, SessionId), MicroError> {
    let created = connection
        .send(None, &create_target_params("about:blank"), CDP_TIMEOUT)
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("{label} Target.createTarget failed: {err}"),
        })?;
    let attached = connection
        .send(
            None,
            &target::AttachToTargetParams {
                target_id: created.target_id.clone(),
                flatten: Some(true),
            },
            CDP_TIMEOUT,
        )
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("{label} Target.attachToTarget failed: {err}"),
        })?;
    Ok((created.target_id, SessionId(attached.session_id)))
}

async fn drive_c7_in_memory_client(
    connection: Connection,
    cold_pages: u64,
    spare_pages: u64,
) -> Result<(u64, u64), MicroError> {
    let mut cold = 0u64;
    for idx in 0..cold_pages {
        let (target_id, session) = open_and_attach_target(&connection, "cold").await?;
        let _ = connection
            .send_raw(
                "Page.navigate",
                Some(&session),
                json!({ "url": dev_url("browser-cdp", 7, idx) }),
                CDP_TIMEOUT,
            )
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                detail: format!("cold Page.navigate failed: {err}"),
            })?;
        let _ = connection
            .send(None, &target::CloseTargetParams { target_id }, CDP_TIMEOUT)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                detail: format!("cold Target.closeTarget failed: {err}"),
            })?;
        cold = cold.saturating_add(1);
    }

    let mut spare = 0u64;
    if spare_pages > 0 {
        let (target_id, session) = open_and_attach_target(&connection, "spare").await?;
        for idx in 0..spare_pages {
            let _ = connection
                .send_raw(
                    "Page.navigate",
                    Some(&session),
                    json!({ "url": dev_url("browser-cdp", 8, idx) }),
                    CDP_TIMEOUT,
                )
                .await
                .map_err(|err| MicroError::WorkerFailed {
                    brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                    detail: format!("spare Page.navigate failed: {err}"),
                })?;
            spare = spare.saturating_add(1);
        }
        let _ = connection
            .send(None, &target::CloseTargetParams { target_id }, CDP_TIMEOUT)
            .await
            .map_err(|err| MicroError::WorkerFailed {
                brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                detail: format!("spare Target.closeTarget failed: {err}"),
            })?;
    }

    drop(connection);
    Ok((cold, spare))
}

fn run_c7_in_memory(
    options: &BrickRunOptions,
    chrome_unavailable_reason: Option<String>,
) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(16, 64);
    let cold_pages = pages / 2;
    let spare_pages = pages.saturating_sub(cold_pages);
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/c7-page-spare-reuse", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (cold_done, spare_done) = runtime.block_on(async {
        let (client, peer) = tokio::io::duplex(64 * 1024);
        let (reader, writer) = tokio::io::split(client);
        let (connection, driver) = Connection::new(reader, writer, work.clone(), None);
        let client_fut = drive_c7_in_memory_client(connection, cold_pages, spare_pages);
        let (_, res, ()) = tokio::join!(driver.run(), client_fut, run_in_memory_cdp_browser(peer));
        res
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("cold_opens".to_owned(), serde_json::json!(cold_done));
    extra.insert("spare_reuses".to_owned(), serde_json::json!(spare_done));
    extra.insert(
        "backend".to_owned(),
        serde_json::json!(if chrome_unavailable_reason.is_some() {
            "in_memory_cdp_fallback"
        } else {
            "in_memory_cdp"
        }),
    );
    extra.insert("chrome_available".to_owned(), serde_json::json!(false));
    if let Some(reason) = chrome_unavailable_reason {
        extra.insert(
            "chrome_unavailable_reason".to_owned(),
            serde_json::json!(reason),
        );
    }

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c7-page-spare-reuse".to_owned(),
        units_completed: cold_done.saturating_add(spare_done),
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "launching pinned Chrome for Testing in wall mode requires std::process::Command"
)]
fn run_c7_live_chrome(
    chrome_bin: &Path,
    options: &BrickRunOptions,
) -> Result<WorkerOutput, MicroError> {
    let pages = options.scale(8, 16);
    let cold_pages = (pages / 2).max(1);
    let spare_pages = pages.saturating_sub(cold_pages).max(1);
    let user_data = TempDir::new().map_err(|source| MicroError::Io {
        context: "creating Chrome user-data-dir for c7-page-spare-reuse".to_owned(),
        source,
    })?;

    let child = Command::new(chrome_bin)
        .args([
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--remote-debugging-port=0",
        ])
        .arg(format!("--user-data-dir={}", user_data.path().display()))
        .arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| MicroError::Io {
            context: format!("spawning pinned Chrome `{}`", chrome_bin.display()),
            source,
        })?;
    let mut guard = ChromeChildGuard(child);
    let ws_url = guard.read_devtools_ws_url(Duration::from_secs(15))?;

    let runtime = build_runtime("browser-cdp/c7-page-spare-reuse", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    let (cold_done, spare_done) =
        runtime.block_on(drive_c7_chrome_session(&ws_url, cold_pages, spare_pages))?;
    drop(guard);

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("cold_opens".to_owned(), serde_json::json!(cold_done));
    extra.insert("spare_reuses".to_owned(), serde_json::json!(spare_done));
    extra.insert(
        "backend".to_owned(),
        serde_json::json!("chrome_for_testing_cdp"),
    );
    extra.insert("chrome_available".to_owned(), serde_json::json!(true));
    extra.insert(
        "chrome_binary".to_owned(),
        serde_json::json!(chrome_bin.display().to_string()),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "c7-page-spare-reuse".to_owned(),
        units_completed: cold_done.saturating_add(spare_done),
        unit_label: "pages".to_owned(),
        counted_work: snapshot_counted_work(&CountedWork::default()),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

#[expect(
    clippy::disallowed_types,
    reason = "helper operates on local Chrome DevTools loopback WebSocket stream (ADR 0060)"
)]
type ChromeWsSink = futures_util::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    WsMessage,
>;

#[expect(
    clippy::disallowed_types,
    reason = "helper operates on local Chrome DevTools loopback WebSocket stream (ADR 0060)"
)]
type ChromeWsStream =
    futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>>;

async fn cdp_ws_call(
    ws_tx: &mut ChromeWsSink,
    ws_rx: &mut ChromeWsStream,
    id: u64,
    method: &str,
    session_id: Option<&str>,
    params: Value,
) -> Result<Value, MicroError> {
    let mut payload = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        payload["sessionId"] = json!(sid);
    }
    ws_tx
        .send(WsMessage::Text(payload.to_string().into()))
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("sending CDP `{method}` failed: {err}"),
        })?;
    while let Some(frame) = ws_rx.next().await {
        let Ok(WsMessage::Text(text)) = frame else {
            continue;
        };
        let Ok(msg) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if msg.get("id") == Some(&json!(id)) {
            if let Some(err) = msg.get("error") {
                return Err(MicroError::WorkerFailed {
                    brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                    detail: format!("Chrome CDP `{method}` returned error: {err}"),
                });
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }
    Err(MicroError::WorkerFailed {
        brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
        detail: format!("Chrome closed DevTools WebSocket before answering `{method}`"),
    })
}

async fn ws_open_and_attach(
    ws_tx: &mut ChromeWsSink,
    ws_rx: &mut ChromeWsStream,
    next_id: &mut u64,
    label: &str,
) -> Result<(String, String), MicroError> {
    let create_id = *next_id;
    *next_id += 1;
    let created = cdp_ws_call(
        ws_tx,
        ws_rx,
        create_id,
        "Target.createTarget",
        None,
        json!({ "url": "about:blank" }),
    )
    .await?;
    let target_id = created
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("{label} Target.createTarget reply missing targetId"),
        })?
        .to_owned();

    let attach_id = *next_id;
    *next_id += 1;
    let attached = cdp_ws_call(
        ws_tx,
        ws_rx,
        attach_id,
        "Target.attachToTarget",
        None,
        json!({ "targetId": target_id, "flatten": true }),
    )
    .await?;
    let session_id = attached
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or_else(|| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("{label} Target.attachToTarget reply missing sessionId"),
        })?
        .to_owned();
    Ok((target_id, session_id))
}

/// Drives real Chrome for Testing over `DevTools` WebSocket:
/// 1. Cold path: `Target.createTarget` + `Target.attachToTarget(flatten: true)`
///    + `Page.navigate` + `Target.closeTarget` per page.
/// 2. Warm `Spare page` reuse path: creates and attaches ONE warm `about:blank`
///    target once, reuses its flat session across every spare page navigation,
///    then closes it once.
#[expect(
    clippy::disallowed_types,
    reason = "connecting to local Chrome DevTools loopback WebSocket over TcpStream (ADR 0060)"
)]
async fn drive_c7_chrome_session(
    ws_url: &str,
    cold_pages: u64,
    spare_pages: u64,
) -> Result<(u64, u64), MicroError> {
    let parsed = Url::parse(ws_url).map_err(|err| MicroError::WorkerFailed {
        brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
        detail: format!("invalid Chrome DevTools URL `{ws_url}`: {err}"),
    })?;
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port_or_known_default().unwrap_or(9222);
    let tcp = tokio::net::TcpStream::connect((host, port))
        .await
        .map_err(|source| MicroError::Io {
            context: format!("connecting TCP to Chrome DevTools `{host}:{port}`"),
            source,
        })?;
    let _ = tcp.set_nodelay(true);
    let (ws, _) = tokio_tungstenite::client_async(ws_url, tcp)
        .await
        .map_err(|err| MicroError::WorkerFailed {
            brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
            detail: format!("connecting to Chrome DevTools `{ws_url}` failed: {err}"),
        })?;
    let (mut ws_tx, mut ws_rx) = ws.split();
    let mut next_id = 1u64;

    let mut cold_done = 0u64;
    for _ in 0..cold_pages {
        let (target_id, session_id) =
            ws_open_and_attach(&mut ws_tx, &mut ws_rx, &mut next_id, "cold").await?;
        let nav_id = next_id;
        next_id += 1;
        let _ = cdp_ws_call(
            &mut ws_tx,
            &mut ws_rx,
            nav_id,
            "Page.navigate",
            Some(&session_id),
            json!({ "url": "about:blank" }),
        )
        .await?;
        let close_id = next_id;
        next_id += 1;
        let _ = cdp_ws_call(
            &mut ws_tx,
            &mut ws_rx,
            close_id,
            "Target.closeTarget",
            None,
            json!({ "targetId": target_id }),
        )
        .await?;
        cold_done = cold_done.saturating_add(1);
    }

    let mut spare_done = 0u64;
    if spare_pages > 0 {
        let (target_id, session_id) =
            ws_open_and_attach(&mut ws_tx, &mut ws_rx, &mut next_id, "spare").await?;
        for _ in 0..spare_pages {
            let nav_id = next_id;
            next_id += 1;
            let _ = cdp_ws_call(
                &mut ws_tx,
                &mut ws_rx,
                nav_id,
                "Page.navigate",
                Some(&session_id),
                json!({ "url": "about:blank" }),
            )
            .await?;
            spare_done = spare_done.saturating_add(1);
        }
        let close_id = next_id;
        let _ = cdp_ws_call(
            &mut ws_tx,
            &mut ws_rx,
            close_id,
            "Target.closeTarget",
            None,
            json!({ "targetId": target_id }),
        )
        .await?;
    }

    let _ = ws_tx.send(WsMessage::Close(None)).await;
    Ok((cold_done, spare_done))
}

fn run_pool_recycle(options: &BrickRunOptions) -> Result<WorkerOutput, MicroError> {
    let cycles = options.scale(8, 32);
    let pages_per_browser: u64 = 4;
    let work = CountedWork::default();
    let runtime = build_runtime("browser-cdp/pool-recycle", 2, 1)?;
    let handle = runtime.handle();
    let before = TokioMetricsSnapshot::capture(handle);

    // Drive real goodfetch-cdp browser-session lifecycles matching ADR 0143:
    // each cycle starts a fresh CDP Connection (browser process boundary),
    // creates & attaches page sessions for `pages_per_browser` pages, and tears
    // down the recycled browser connection cleanly.
    let (browsers_recycled, pages_served) = runtime.block_on(async {
        let mut recycled = 0u64;
        let mut pages = 0u64;
        let script = wrap_call_function("() => document.readyState");

        for cycle in 0..cycles {
            let (client, peer) = tokio::io::duplex(64 * 1024);
            let (reader, writer) = tokio::io::split(client);
            let (connection, driver) = Connection::new(reader, writer, work.clone(), None);

            let cycle_fut = async {
                let mut cycle_pages = 0u64;
                for page_idx in 0..pages_per_browser {
                    let created = connection
                        .send(None, &create_target_params("about:blank"), CDP_TIMEOUT)
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "browser-cdp/pool-recycle".to_owned(),
                            detail: format!("cycle {cycle} createTarget failed: {err}"),
                        })?;
                    let attached = connection
                        .send(
                            None,
                            &target::AttachToTargetParams {
                                target_id: created.target_id.clone(),
                                flatten: Some(true),
                            },
                            CDP_TIMEOUT,
                        )
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "browser-cdp/pool-recycle".to_owned(),
                            detail: format!("cycle {cycle} attachToTarget failed: {err}"),
                        })?;
                    let session = SessionId(attached.session_id);
                    let params = call_function_params(&script, Some(1));
                    let _ = connection
                        .send(Some(&session), &params, CDP_TIMEOUT)
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "browser-cdp/pool-recycle".to_owned(),
                            detail: format!("cycle {cycle} page {page_idx} eval failed: {err}"),
                        })?;
                    let _ = connection
                        .send(
                            None,
                            &target::CloseTargetParams {
                                target_id: created.target_id,
                            },
                            CDP_TIMEOUT,
                        )
                        .await
                        .map_err(|err| MicroError::WorkerFailed {
                            brick: "browser-cdp/pool-recycle".to_owned(),
                            detail: format!("cycle {cycle} closeTarget failed: {err}"),
                        })?;
                    cycle_pages = cycle_pages.saturating_add(1);
                }
                drop(connection);
                Ok::<u64, MicroError>(cycle_pages)
            };

            let (_, res, ()) =
                tokio::join!(driver.run(), cycle_fut, run_in_memory_cdp_browser(peer));
            pages = pages.saturating_add(res?);
            recycled = recycled.saturating_add(1);
        }
        Ok::<(u64, u64), MicroError>((recycled, pages))
    })?;

    let after = TokioMetricsSnapshot::capture(handle);
    let mut extra = BTreeMap::new();
    extra.insert("adr".to_owned(), serde_json::json!("ADR-0143"));
    extra.insert(
        "browsers_recycled".to_owned(),
        serde_json::json!(browsers_recycled),
    );
    extra.insert("pages_served".to_owned(), serde_json::json!(pages_served));
    extra.insert(
        "pages_per_browser".to_owned(),
        serde_json::json!(pages_per_browser),
    );

    Ok(WorkerOutput {
        family: "browser-cdp".to_owned(),
        case: "pool-recycle".to_owned(),
        units_completed: browsers_recycled,
        unit_label: "cycles".to_owned(),
        counted_work: snapshot_counted_work(&work),
        counting_vfs: CountingVfsMetrics::default(),
        tokio_runtime: Some(before.delta_to(after)),
        extra,
    })
}

/// Locates Collie's pinned Chrome for Testing executable exclusively through
/// `goodfetch_engine::browser_cache::CacheLocation` using paths passed in
/// [`BrickRunOptions`] (resolved in `main`, zero `std::env::var_os` here).
#[expect(
    clippy::disallowed_methods,
    reason = "probing Collie's Browser cache folder synchronously for pinned Chrome for Testing"
)]
fn locate_pinned_chrome(options: &BrickRunOptions) -> Result<PathBuf, String> {
    let Some(build_platform) = Platform::current().build_platform() else {
        return Err(format!(
            "unsupported platform `{}` for pinned Chrome for Testing",
            std::env::consts::OS
        ));
    };
    let Some(rel_exe) = build_platform.chrome_for_testing_executable() else {
        return Err("no pinned Chrome for Testing executable path for this platform".to_owned());
    };
    let cache_root = if let Some(explicit) = options.browsers_path.as_ref() {
        explicit.clone()
    } else if let Some(home) = options.goodfetch_home.as_ref() {
        CacheLocation::new(home, None).root().to_path_buf()
    } else {
        return Err(
            "GOODFETCH_BROWSERS_PATH and GOODFETCH_HOME are unset; pinned Chrome for Testing not configured"
                .to_owned(),
        );
    };

    let cft_dir = cache_root.join("chrome-for-testing");
    let entries = std::fs::read_dir(&cft_dir).map_err(|err| {
        format!(
            "pinned Chrome for Testing cache `{}` not found ({err}); run `collie browser install`",
            cft_dir.display()
        )
    })?;
    for entry in entries.flatten() {
        let candidate = entry.path().join("files").join(rel_exe);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!(
        "no installed pinned Chrome for Testing executable found under `{}`",
        cft_dir.display()
    ))
}

struct ChromeChildGuard(Child);

impl ChromeChildGuard {
    /// Reads the `DevTools listening on ws://...` banner from Chrome's stderr
    /// under a strict wall-clock deadline using a dedicated reader thread so a
    /// stalled/silent stderr pipe never blocks past `timeout`.
    #[expect(
        clippy::disallowed_methods,
        reason = "enforcing a real wall-clock deadline on blocking ChildStderr::read_line requires a reader thread and Instant::now"
    )]
    fn read_devtools_ws_url(&mut self, timeout: Duration) -> Result<String, MicroError> {
        let Some(stderr) = self.0.stderr.take() else {
            return Err(MicroError::WorkerFailed {
                brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                detail: "Chrome child had no stderr pipe".to_owned(),
            });
        };

        let (tx, rx) = mpsc::channel::<Result<Option<String>, std::io::Error>>();
        let _reader_thread = std::thread::Builder::new()
            .name("chrome-devtools-stderr".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            let _ = tx.send(Ok(None));
                            break;
                        }
                        Ok(_) => {
                            if tx.send(Ok(Some(line.clone()))).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
            });

        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(MicroError::WorkerFailed {
                    brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                    detail: format!(
                        "timed out after {}s waiting for Chrome DevTools listening URL",
                        timeout.as_secs()
                    ),
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            match rx.recv_timeout(remaining) {
                Ok(Ok(Some(line))) => {
                    if let Some(pos) = line.find("DevTools listening on ") {
                        let url = line[pos + "DevTools listening on ".len()..].trim();
                        if !url.is_empty() {
                            return Ok(url.to_owned());
                        }
                    }
                }
                Ok(Ok(None)) => {
                    return Err(MicroError::WorkerFailed {
                        brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                        detail: "Chrome exited before printing DevTools listening URL".to_owned(),
                    });
                }
                Ok(Err(source)) => {
                    return Err(MicroError::Io {
                        context: "reading Chrome DevTools stderr banner".to_owned(),
                        source,
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(MicroError::WorkerFailed {
                        brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                        detail: format!(
                            "timed out after {}s waiting for Chrome DevTools listening URL",
                            timeout.as_secs()
                        ),
                    });
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(MicroError::WorkerFailed {
                        brick: "browser-cdp/c7-page-spare-reuse".to_owned(),
                        detail: "Chrome stderr reader disconnected before printing DevTools URL"
                            .to_owned(),
                    });
                }
            }
        }
    }
}

impl Drop for ChromeChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
