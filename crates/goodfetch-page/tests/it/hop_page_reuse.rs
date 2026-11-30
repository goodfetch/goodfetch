//! Kept hidden browser-fetch hop pages under `fetch.tier: auto` (ADR 0143;
//! #3266):
//! - Reused hop page opens 0 pages after the Session's first hop, sends 4 CDP
//!   commands per hop (`Page.navigate`, `Fetch.continueRequest`,
//!   `Fetch.getResponseBody`, `Fetch.continueResponse`), and answers 2
//!   `Fetch.requestPaused` events per hop; never mixed with program Spare pages.
//! - With `crawl.browser.page_reuse` off, every hop opens and closes a page.
//! - A failed, aborted, or dropped-unread hop closes its page and the next hop
//!   opens a fresh hidden target.
//! - Concurrent hops on the same Session keep one hop page per in-flight hop,
//!   and `crawl.browser.spare_page: blank` navigates to `about:blank` on release.
//! - Idle timeout (`crawl.browser.spare_page_idle` on injected `Clock`),
//!   Session retirement, and browser recycling close kept hop pages.

#![expect(
    clippy::disallowed_types,
    reason = "integration test harness tracks scripted browser commands across tasks (ADR 0071)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests write stand-in /proc files on the test thread"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::governor::System;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::TestEnv;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;

use crate::session_counts::session::{Client, Page, RUN, Wire, answered, dependencies, engine};

const PAGES_RANGE: &str = "192.0.2.0/24";
const URL_A: &str = "http://192.0.2.1/hop-a";
const URL_B: &str = "http://192.0.2.1/hop-b";
const URL_C: &str = "http://192.0.2.1/hop-c";

/// Shared spy recording hidden vs visible targets, commands, and hooks for
/// browser-fetch hop tests.
#[derive(Clone, Default)]
struct HopSpy {
    hidden_created: Arc<AtomicU64>,
    visible_created: Arc<AtomicU64>,
    targets_closed: Arc<AtomicU64>,
    browsers_launched: Arc<AtomicU64>,
    blank_navigations: Arc<AtomicU64>,
    /// When true, the next `Fetch.continueRequest` on a hidden hop page fails
    /// with `net::ERR_CONNECTION_RESET`.
    fail_next_hop: Arc<AtomicBool>,
    /// When true, hold `Fetch.continueRequest` on hidden hop pages until
    /// `release_held` is called (used to test concurrent hops in flight).
    hold_hops: Arc<AtomicBool>,
    held_count: Arc<AtomicU64>,
    held_arrived: Arc<Notify>,
    release_held: Arc<Notify>,
    close_notify: Arc<Notify>,
    commands: Arc<Mutex<Vec<String>>>,
}

impl HopSpy {
    fn hidden_created(&self) -> u64 {
        self.hidden_created.load(Ordering::SeqCst)
    }

    fn visible_created(&self) -> u64 {
        self.visible_created.load(Ordering::SeqCst)
    }

    fn closed(&self) -> u64 {
        self.targets_closed.load(Ordering::SeqCst)
    }

    fn blank_navigations(&self) -> u64 {
        self.blank_navigations.load(Ordering::SeqCst)
    }

    fn browsers_launched(&self) -> u64 {
        self.browsers_launched.load(Ordering::SeqCst)
    }

    async fn wait_for_closes(&self, min: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.closed() < min {
            let notified = self.close_notify.notified();
            if self.closed() >= min {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {min} target closes (got {})",
                        self.closed()
                    )
                });
        }
    }

    async fn wait_for_held(&self, count: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.held_count.load(Ordering::SeqCst) < count {
            let notified = self.held_arrived.notified();
            if self.held_count.load(Ordering::SeqCst) >= count {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {count} held hops (got {})",
                        self.held_count.load(Ordering::SeqCst)
                    )
                });
        }
    }

    fn release_all_held(&self) {
        self.hold_hops.store(false, Ordering::SeqCst);
        self.release_held.notify_waiters();
    }
}

fn base_settings() -> Map<String, Value> {
    Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )])
}

async fn spy_browser(mut wire: Wire, spy: HopSpy) {
    spy.browsers_launched.fetch_add(1, Ordering::SeqCst);
    let mut page = Page::blank();
    let mut next_target = 0_u64;
    let mut next_session = 0_u64;
    let mut next_request = 0_u64;
    let mut target_kind: BTreeMap<String, (&'static str, bool)> = BTreeMap::new();
    let mut session_to_target: BTreeMap<String, String> = BTreeMap::new();
    let mut session_hidden: BTreeMap<String, bool> = BTreeMap::new();
    let mut session_bg: BTreeMap<String, bool> = BTreeMap::new();
    // requestId -> (frame_id, url, responded, hidden)
    let mut paused: BTreeMap<String, (String, String, bool, bool)> = BTreeMap::new();
    // Held (answer, events) for concurrent hop testing.
    let mut held_messages: Vec<(Value, Vec<Value>)> = Vec::new();

    loop {
        let text = tokio::select! {
            biased;
            () = spy.release_held.notified(), if !held_messages.is_empty() => {
                for (answer, events) in held_messages.drain(..) {
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    for event in events {
                        if !wire.send(event.to_string()).await {
                            return;
                        }
                    }
                }
                continue;
            }
            msg = wire.next() => match msg {
                Some(text) => text,
                None => return,
            }
        };

        let command: Value = serde_json::from_str(&text).expect("invariant: CDP JSON");
        let id = command["id"].as_u64().expect("invariant: command id");
        let method = command["method"].as_str().unwrap_or_default();
        let params = &command["params"];
        let session_id = command["sessionId"].as_str();
        let is_bg = session_id.is_some_and(|s| session_bg.get(s).copied().unwrap_or(false));
        let is_hidden = session_id.is_some_and(|s| session_hidden.get(s).copied().unwrap_or(false));

        if !is_bg {
            spy.commands
                .lock()
                .expect("invariant: lock")
                .push(method.to_owned());
        }

        let (result, mut events) = match method {
            "Target.createTarget" => {
                next_target += 1;
                let bg = params["background"] == json!(true);
                let hidden = params["hidden"] == json!(true);
                let tid = if bg {
                    format!("bg-target-{next_target}")
                } else if hidden {
                    spy.hidden_created.fetch_add(1, Ordering::SeqCst);
                    format!("hop-target-{next_target}")
                } else {
                    spy.visible_created.fetch_add(1, Ordering::SeqCst);
                    format!("fg-target-{next_target}")
                };
                target_kind.insert(tid.clone(), (if bg { "bg" } else { "fg" }, hidden));
                (json!({ "targetId": tid }), Vec::new())
            }
            "Target.attachToTarget" => {
                next_session += 1;
                let tid = params["targetId"].as_str().unwrap_or("page-target");
                let sid = format!("cdp-session-{next_session}");
                let (kind, hidden) = target_kind.get(tid).copied().unwrap_or(("fg", false));
                session_to_target.insert(sid.clone(), tid.to_owned());
                session_bg.insert(sid.clone(), kind == "bg");
                session_hidden.insert(sid.clone(), hidden);
                (json!({ "sessionId": sid }), Vec::new())
            }
            "Target.closeTarget" => {
                if let Some(tid) = params["targetId"].as_str()
                    && !tid.starts_with("bg-")
                {
                    spy.targets_closed.fetch_add(1, Ordering::SeqCst);
                    spy.close_notify.notify_waiters();
                }
                (json!({ "success": true }), Vec::new())
            }
            "Page.navigate" => {
                let url = params["url"].as_str().unwrap_or_default();
                let frame_id = session_id
                    .and_then(|s| session_to_target.get(s))
                    .cloned()
                    .unwrap_or_else(|| "page-target".to_owned());
                if url == "about:blank" {
                    spy.blank_navigations.fetch_add(1, Ordering::SeqCst);
                    let evs = vec![
                        json!({
                            "method": "Page.frameNavigated",
                            "sessionId": session_id.unwrap_or_default(),
                            "params": {
                                "frame": {
                                    "id": frame_id,
                                    "loaderId": "blank",
                                    "url": "about:blank",
                                    "domainAndRegistry": "",
                                    "securityOrigin": "://",
                                    "mimeType": "text/html",
                                    "secureContextType": "InsecureScheme",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                }
                            }
                        }),
                        json!({
                            "method": "Page.loadEventFired",
                            "sessionId": session_id.unwrap_or_default(),
                            "params": { "timestamp": 0.0 },
                        }),
                    ];
                    (json!({ "frameId": frame_id, "loaderId": "blank" }), evs)
                } else if is_bg {
                    match answered(method, params, &mut page) {
                        Ok(pair) => pair,
                        Err(error) => {
                            let mut answer = json!({ "id": id, "error": error });
                            if let Some(s) = session_id {
                                answer["sessionId"] = json!(s);
                            }
                            if !wire.send(answer.to_string()).await {
                                return;
                            }
                            continue;
                        }
                    }
                } else {
                    (json!({ "frameId": frame_id, "loaderId": url }), Vec::new())
                }
            }
            "Fetch.getResponseBody" => (
                json!({ "body": "hello-hop-ok", "base64Encoded": false }),
                Vec::new(),
            ),
            _ => match answered(method, params, &mut page) {
                Ok(pair) => pair,
                Err(error) => {
                    let mut answer = json!({ "id": id, "error": error });
                    if let Some(s) = session_id {
                        answer["sessionId"] = json!(s);
                    }
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    continue;
                }
            },
        };

        let mut answer = json!({ "id": id, "result": result });
        if let Some(s) = session_id {
            answer["sessionId"] = json!(s);
        }

        if method == "Page.navigate"
            && !is_bg
            && let Some(sid) = session_id
        {
            let url = params["url"].as_str().unwrap_or_default();
            let frame_id = session_to_target
                .get(sid)
                .cloned()
                .unwrap_or_else(|| "page-target".to_owned());
            if !url.starts_with("data:") && url != "about:blank" {
                next_request += 1;
                let req_id = format!("req-{next_request}");
                paused.insert(
                    req_id.clone(),
                    (frame_id.clone(), url.to_owned(), false, is_hidden),
                );
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "request": {
                            "url": url,
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": frame_id,
                        "resourceType": "Document",
                        "networkId": req_id,
                    },
                }));
            }
        } else if method == "Fetch.continueRequest"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((frame_id, url, responded, hidden)) = paused.get_mut(req_id)
            && !*responded
        {
            *responded = true;
            if *hidden && spy.fail_next_hop.swap(false, Ordering::SeqCst) {
                events.push(json!({
                    "method": "Network.loadingFailed",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "timestamp": 0.0,
                        "type": "Document",
                        "errorText": "net::ERR_CONNECTION_RESET",
                        "canceled": false,
                    },
                }));
            } else if *hidden {
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "request": {
                            "url": url.clone(),
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": frame_id.clone(),
                        "resourceType": "Document",
                        "networkId": req_id,
                        "responseStatusCode": 200,
                        "responseHeaders": [
                            { "name": "Content-Type", "value": "text/html" },
                            { "name": "Content-Length", "value": "12" },
                        ],
                    },
                }));
                if spy.hold_hops.load(Ordering::SeqCst) {
                    spy.held_count.fetch_add(1, Ordering::SeqCst);
                    spy.held_arrived.notify_waiters();
                    held_messages.push((answer, events));
                    continue;
                }
            } else {
                // Visible page navigation events (matching page_reuse::nav_events).
                let frame = json!({
                    "id": frame_id.clone(),
                    "loaderId": url.clone(),
                    "url": url.clone(),
                    "domainAndRegistry": "192.0.2.1",
                    "securityOrigin": "http://192.0.2.1",
                    "mimeType": "text/html",
                    "secureContextType": "InsecureScheme",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                });
                let lifecycle = |name: &str| {
                    json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": sid,
                        "params": {
                            "frameId": frame_id.clone(),
                            "loaderId": url.clone(),
                            "name": name,
                            "timestamp": 0.0,
                        },
                    })
                };
                events.extend([
                    json!({
                        "method": "Network.requestWillBeSent",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "loaderId": url.clone(),
                            "documentURL": url.clone(),
                            "request": {
                                "url": url.clone(),
                                "method": "GET",
                                "headers": {},
                                "initialPriority": "VeryHigh",
                                "referrerPolicy": "strict-origin-when-cross-origin",
                            },
                            "timestamp": 0.0,
                            "wallTime": 0.0,
                            "initiator": { "type": "other" },
                            "redirectHasExtraInfo": false,
                            "type": "Document",
                            "frameId": frame_id.clone(),
                        },
                    }),
                    json!({
                        "method": "Network.responseReceived",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "loaderId": url.clone(),
                            "timestamp": 0.0,
                            "type": "Document",
                            "response": {
                                "url": url.clone(),
                                "status": 200,
                                "statusText": "OK",
                                "headers": { "Content-Type": "text/html" },
                                "mimeType": "text/html",
                                "charset": "utf-8",
                                "connectionReused": false,
                                "connectionId": 1.0,
                                "encodedDataLength": 100.0,
                                "securityState": "neutral",
                            },
                            "hasExtraInfo": false,
                            "frameId": frame_id.clone(),
                        },
                    }),
                    json!({
                        "method": "Page.frameNavigated",
                        "sessionId": sid,
                        "params": { "frame": frame, "type": "Navigation" },
                    }),
                    lifecycle("commit"),
                    lifecycle("DOMContentLoaded"),
                    lifecycle("load"),
                    json!({
                        "method": "Page.loadEventFired",
                        "sessionId": sid,
                        "params": { "timestamp": 0.0 },
                    }),
                ]);
            }
        } else if method == "Fetch.continueResponse"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((frame_id, url, _, true)) = paused.remove(req_id)
        {
            events.extend([
                json!({
                    "method": "Network.responseReceived",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "loaderId": url,
                        "timestamp": 0.0,
                        "type": "Document",
                        "response": {
                            "url": url,
                            "status": 200,
                            "statusText": "OK",
                            "headers": { "Content-Type": "text/plain" },
                            "mimeType": "text/plain",
                            "charset": "utf-8",
                            "connectionReused": false,
                            "connectionId": 1,
                            "encodedDataLength": 12,
                            "securityState": "insecure",
                            "fromDiskCache": false,
                            "fromServiceWorker": false,
                        },
                        "frameId": frame_id,
                    },
                }),
                json!({
                    "method": "Network.loadingFinished",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "timestamp": 0.0,
                        "encodedDataLength": 12.0,
                    },
                }),
            ]);
        } else if method == "Fetch.failRequest"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
        {
            paused.remove(req_id);
            events.push(json!({
                "method": "Network.loadingFailed",
                "sessionId": sid,
                "params": {
                    "requestId": req_id,
                    "timestamp": 0.0,
                    "type": "Document",
                    "errorText": "net::ERR_ABORTED",
                    "canceled": true,
                },
            }));
        }

        if !wire.send(answer.to_string()).await {
            return;
        }
        for mut event in events {
            if let Some(s) = session_id
                && event.get("sessionId").is_some()
            {
                event["sessionId"] = json!(s);
            }
            if !wire.send(event.to_string()).await {
                return;
            }
        }
        if method == "Browser.close" {
            return;
        }
    }
}

async fn serve_spy(mut started: goodfetch_page::ScriptedBrowsers, spy: HopSpy) {
    let mut browsers = FuturesUnordered::new();
    loop {
        tokio::select! {
            pipe = started.next() => match pipe {
                Some(pipe) => browsers.push(spy_browser(Wire::pipe(pipe), spy.clone())),
                None => break,
            },
            Some(()) = browsers.next(), if !browsers.is_empty() => {}
        }
    }
    while browsers.next().await.is_some() {}
}

/// Stand-in Linux `/proc` and cgroup v2 files for deterministic governor tests.
struct FakeProc {
    _root: tempfile::TempDir,
    proc: PathBuf,
    cgroup: PathBuf,
    browser_pid: u32,
}

impl FakeProc {
    fn new(browser_pid: u32) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let proc = root.path().join("proc");
        let cgroup = root.path().join("cgroup");
        std::fs::create_dir_all(&proc).expect("proc");
        std::fs::create_dir_all(&cgroup).expect("cgroup");
        let this = Self {
            _root: root,
            proc,
            cgroup,
            browser_pid,
        };
        this.write_file("self/cgroup", "0::/\n");
        this.write_file(
            "self/mountinfo",
            &format!(
                "1 0 0:1 / {} rw - cgroup2 cgroup2 rw\n",
                this.cgroup.display()
            ),
        );
        this.write_cgroup("memory.max", &format!("{}\n", 2_u64 << 30));
        this.write_cgroup("memory.current", &format!("{}\n", 64_u64 << 20));
        this.write_cgroup("cpu.max", "max 100000\n");
        this.write_file("stat", "cpu  0 0 0 0 0 0 0 0 0 0\n");
        this.write_file("self/stat", "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0\n");
        this.set_normal_memory();
        this.set_browser_pss_mib(20);
        this
    }

    fn write_file(&self, rel: &str, text: &str) {
        let path = self.proc.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn write_cgroup(&self, rel: &str, text: &str) {
        let path = self.cgroup.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn set_normal_memory(&self) {
        let gib = 1_u64 << 30;
        let mib = 1_u64 << 20;
        self.write_file(
            "meminfo",
            &format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                8 * gib / 1024,
                6 * gib / 1024
            ),
        );
        self.write_file(
            "pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        self.write_file(
            "self/smaps_rollup",
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                128 * mib / 1024,
                64 * mib / 1024
            ),
        );
    }

    fn set_browser_pss_mib(&self, mib_val: u64) {
        let mib = 1_u64 << 20;
        self.write_file(
            &format!("{}/smaps_rollup", self.browser_pid),
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                mib_val * 2 * mib / 1024,
                mib_val * mib / 1024
            ),
        );
    }

    fn system(&self) -> System {
        System::linux_files(self.proc.clone())
    }
}

async fn run_engine_with<F, Fut>(
    home: &Path,
    metrics: Metrics,
    system: Option<System>,
    clock: Option<Clock>,
    browser_pid: Option<u32>,
    spy: HopSpy,
    drive: F,
) where
    F: FnOnce(Client, HopSpy) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (launcher, started) = Launcher::scripted(browser_pid.or(Some(std::process::id())));
    let mut eng = engine(metrics, launcher);
    if let Some(sys) = system {
        eng = eng.with_governor(sys);
    }
    let (network, dialer) = transport::in_memory();
    let served = serve_spy(started, spy.clone());
    let client_fut = async {
        let client = Client::connected(&dialer).await;
        drive(client, spy).await;
    };
    let mut deps = dependencies(home);
    if let Some(clock) = clock {
        deps.clock = clock;
    }
    let ran = async {
        tokio::join!(
            eng.run_attached(Network::InMemory(network), deps),
            client_fut,
        )
    };
    tokio::pin!(ran);
    let (engine_ended, ()) = tokio::select! {
        ran = &mut ran => ran,
        () = served => ran.await,
    };
    engine_ended.expect("invariant: engine ran cleanly");
}

async fn run_engine<F, Fut>(
    home: &Path,
    metrics: Metrics,
    clock: Option<Clock>,
    spy: HopSpy,
    drive: F,
) where
    F: FnOnce(Client, HopSpy) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    run_engine_with(home, metrics, None, clock, None, spy, drive).await;
}

#[test]
fn kept_hop_page_reuses_target_with_zero_opens_four_commands_and_two_pauses() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // First hop opens 1 hidden target and runs isolate_opening once.
            let r1 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(r1["status"], json!(200));
            assert_eq!(r1["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 1);
            assert_eq!(work.read(Row::HopPagesOpened), 1);

            // Second and third hops reuse the kept hidden target: 0 pages opened,
            // 4 CDP commands, and 2 Fetch.requestPaused events per hop.
            let opens_before = work.read(Row::HopPagesOpened);
            let cmds_before = work.read(Row::HopCommands);
            let pauses_before = work.read(Row::HopPauses);
            for url in [URL_B, URL_C] {
                let res = client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({ "run_id": RUN, "url": url, "pooled": "s1", "page_reuse": true }),
                    )
                    .await;
                assert_eq!(res["status"], json!(200));
                assert_eq!(res["body_len"], json!(12));
            }
            assert_eq!(
                spy.hidden_created(),
                1,
                "no new hidden target on reused hops"
            );
            assert_eq!(work.read(Row::HopPagesOpened) - opens_before, 0);
            assert_eq!(work.read(Row::HopCommands) - cmds_before, 8);
            assert_eq!(work.read(Row::HopPauses) - pauses_before, 4);
            assert_eq!(spy.closed(), 0);

            // A program page on the same Session NEVER takes the kept hop page,
            // and a hop NEVER takes a program's Spare page.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await["page_id"]
                .as_str()
                .expect("page_id")
                .to_owned();
            assert_eq!(
                spy.visible_created(),
                1,
                "program opened its own visible target"
            );
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true }),
                )
                .await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let hop_after_spare = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(hop_after_spare["status"], json!(200));
            assert_eq!(
                spy.hidden_created(),
                1,
                "hop reused its own kept hidden target"
            );
            assert_eq!(spy.visible_created(), 1);

            client.close().await;
        },
    ));
}

#[test]
fn page_reuse_off_opens_and_closes_a_page_per_hop() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            for (idx, url) in [URL_A, URL_B, URL_C].into_iter().enumerate() {
                let expected = u64::try_from(idx + 1).expect("idx");
                let res = client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({ "run_id": RUN, "url": url, "pooled": "s1", "page_reuse": false }),
                    )
                    .await;
                assert_eq!(res["status"], json!(200));
                spy.wait_for_closes(expected).await;
                assert_eq!(spy.hidden_created(), expected);
                assert_eq!(work.read(Row::HopPagesOpened), expected);
            }

            client.close().await;
        },
    ));
}

#[test]
fn failed_aborted_or_dropped_hop_closes_page_and_next_opens_new() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Hop 1 succeeds and keeps its page (hidden_created = 1).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 1);

            // Hop 2 fails on network error -> closes kept page (closed = 1).
            spy.fail_next_hop.store(true, Ordering::SeqCst);
            let fail_id = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let fail_msg = client.answer(fail_id).await;
            assert!(
                fail_msg.get("error").is_some(),
                "expected network failure: {fail_msg}"
            );
            spy.wait_for_closes(1).await;

            // Hop 3 opens a fresh hidden target (hidden_created = 2) and is kept.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 2);

            // Hop 4 aborts unread -> closes page (closed = 2); Hop 5 opens fresh (3).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s1",
                        "page_reuse": true,
                        "abort": true
                    }),
                )
                .await;
            spy.wait_for_closes(2).await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 3);

            // Hop 6 drops unread -> closes page (closed = 3); Hop 7 opens fresh (4).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_C,
                        "pooled": "s1",
                        "page_reuse": true,
                        "drop_unread": true
                    }),
                )
                .await;
            spy.wait_for_closes(3).await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 4);
            assert_eq!(work.read(Row::HopPagesOpened), 4);

            client.close().await;
        },
    ));
}

#[test]
fn concurrent_hops_keep_one_page_per_in_flight_hop_and_blank_navigates_to_about_blank() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Launch 2 concurrent hops on the same Session -> 2 hidden pages open.
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h1 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let h2 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            spy.wait_for_held(2).await;
            assert_eq!(
                spy.hidden_created(),
                2,
                "two concurrent hops opened 2 hidden pages"
            );
            spy.release_all_held();
            let a1 = client.answer(h1).await;
            let a2 = client.answer(h2).await;
            assert!(a1.get("error").is_none());
            assert!(a2.get("error").is_none());

            // Both hop pages are now kept: a second pair of concurrent hops reuses both (0 new pages).
            spy.held_count.store(0, Ordering::SeqCst);
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h3 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_C,
                        "pooled": "s1",
                        "page_reuse": true,
                        "spare_page": "blank"
                    }),
                )
                .await;
            let h4 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s1",
                        "page_reuse": true,
                        "spare_page": "blank"
                    }),
                )
                .await;
            spy.wait_for_held(2).await;
            assert_eq!(
                spy.hidden_created(),
                2,
                "both kept hop pages reused concurrently"
            );
            let release_before = work.read(Row::PageReleaseCommands);
            spy.release_all_held();
            let _ = client.answer(h3).await;
            let _ = client.answer(h4).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_eq!(
                spy.blank_navigations(),
                2,
                "spare_page: blank navigates both kept hop pages to about:blank on release"
            );
            assert_eq!(
                work.read(Row::PageReleaseCommands) - release_before,
                2,
                "about:blank navigations on hop release count in C7.release_commands"
            );

            client.close().await;
        },
    ));
}

#[test]
fn idle_timeout_and_session_retirement_close_kept_hop_pages() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        run_engine(
            home.path(),
            Metrics::none(),
            Some(clock),
            spy,
            |mut client, spy| async move {
                client.start_run(base_settings()).await;

                // 1. Default 30s idle closes the kept hop page at 30s, not at 29s.
                client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({
                            "run_id": RUN,
                            "url": URL_A,
                            "pooled": "s-idle",
                            "page_reuse": true,
                            "idle_ms": 30_000
                        }),
                    )
                    .await;
                assert_eq!(spy.hidden_created(), 1);
                tokio::time::advance(Duration::from_secs(29)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 0, "kept hop page must stay open at 29s");
                tokio::time::advance(Duration::from_secs(2)).await;
                spy.wait_for_closes(1).await;

                // 2. Unset idle_ms (null) never closes on idle, and retiring the
                // Session closes the kept hop page cleanly with no leaked tasks.
                client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({
                            "run_id": RUN,
                            "url": URL_B,
                            "pooled": "s-retire",
                            "page_reuse": true,
                            "idle_ms": null
                        }),
                    )
                    .await;
                assert_eq!(spy.hidden_created(), 2);
                tokio::time::advance(Duration::from_secs(3_600)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 1, "unset idle_ms never closes on idle");

                client
                    .call(
                        "test.retire_pool_session",
                        &json!({ "run_id": RUN, "pooled": "s-retire" }),
                    )
                    .await;
                spy.wait_for_closes(2).await;

                client.close().await;
            },
        )
        .await;
    });
}

#[test]
fn browser_recycle_closes_kept_hop_page_and_next_hop_opens_in_fresh_browser() {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 25\n");
    let fake_proc = FakeProc::new(999_981);
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_981),
        spy,
        |mut client, spy| async move {
            let mut settings = base_settings();
            settings.insert(
                "governor".to_owned(),
                json!({ "browser": { "memory_cap": 100 * (1_u64 << 20) } }),
            );
            client.start_run(settings).await;

            // Hop 1 opens browser 1 + kept hop page 1.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.browsers_launched(), 1);
            assert_eq!(spy.hidden_created(), 1);

            // Push browser 1's PSS above memory_cap so the governor marks it recycled.
            fake_proc.set_browser_pss_mib(250);
            tokio::time::sleep(Duration::from_millis(150)).await;
            // Hop 2 triggers pool recycle check / watch_spares closes kept hop page on browser 1.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            spy.wait_for_closes(1).await;

            // Next hop moves to fresh browser 2 and opens a fresh kept hop page.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert!(
                spy.browsers_launched() >= 2,
                "recycled browser launched fresh replacement"
            );
            assert!(
                spy.hidden_created() >= 2,
                "fresh hop page opened on replacement browser"
            );

            client.close().await;
        },
    ));
}
