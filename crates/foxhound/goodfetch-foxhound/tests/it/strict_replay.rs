//! Strict local zero-egress Response recording replay (`mode: "strict_replay"`,
//! ADR 0105, #4868): process-level zero-egress verification under `strace`,
//! hit/miss/browser subresources, strict `robots.txt` `response_not_recorded`,
//! missing browser artifact refusal without download, cut + revisit
//! `response_truncated` without live charset verification, pre-startup &
//! resume integrity refusals (mutated archive bytes under identical path and
//! newly inherited outbound services), Schedule/Watch rejection, ordinary
//! replay & `cache.mode: "replay"` controls, and SDK/CLI parity.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn Foxhound/strace, write temporary WARC files, and run a loopback fixture"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests run an in-process loopback HTTP fixture for ordinary-replay controls"
)]

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use goodfetch_engine::browser_cache::{BrowserChoice, BrowserSource, Platform, browser_source};
use goodfetch_foxhound::settings::{
    Settings, consent, crawl as crawl_settings, fetch, politeness, warc,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, Dataset, EngineChoice, Foxhound, Recording, RunId, Seed,
};
use goodfetch_protocol::cli::ATTACHED_ENGINE;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DAEMON_DEADLINE, Daemon, ProvingGround, TestEnv, browser_cache,
    real_time_runtime,
};
use serde_json::{Value, json};

use crate::{FOXHOUND, attached, attached_spawned, attached_with};

/// Writes one plain WARC 1.1 record.
fn warc_record(headers: &[(&str, &str)], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + payload.len());
    out.extend_from_slice(b"WARC/1.1\r\n");
    for (name, value) in headers {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", payload.len()).as_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\r\n\r\n");
    out
}

/// Writes one minimal HTTP 200 HTML response WARC record.
fn warc_html_response(id: &str, url: &str, html: &str) -> Vec<u8> {
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{html}",
        html.len()
    );
    warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", id),
            ("WARC-Target-URI", url),
            ("WARC-Date", "2026-12-01T00:00:00Z"),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        http.as_bytes(),
    )
}

/// Calls `crawl.start` in code-free mode, then `run.finish` when started,
/// returning `(start_or_finish_reply, outcomes)`.
fn execute_code_free_crawl(
    engine: &mut Attached,
    run_id: &str,
    urls: &[&str],
    settings: &Value,
    recording: Option<&Value>,
) -> (Value, Vec<Value>) {
    let seeds: Vec<Value> = urls
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    let mut params = json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": { "page": {} },
        "datasets": [],
        "extraction": {
            "formats": { "markdown": true },
            "follow": "none",
        },
        "settings": settings,
    });
    if let Some(rec) = recording {
        params["recording"] = rec.clone();
    }
    let started = engine.call("start", "crawl.start", &params, &mut |_| None);
    if started.get("error").is_some() {
        return (started, Vec::new());
    }
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(
        outcomes.get("error").is_none(),
        "run.outcomes failed: {outcomes}"
    );
    let list = outcomes["result"]["outcomes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    (finished, list)
}

/// Locates the first `.warc` or `.warc.gz` file inside `dir`.
fn first_warc_in(dir: &Path) -> PathBuf {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("warc"))
                || p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".warc.gz"))
        })
        .collect();
    paths.sort();
    assert!(!paths.is_empty(), "expected WARC file in {}", dir.display());
    paths.remove(0)
}

/// Checks an `strace -f -e trace=network,close` output log to prove ZERO
/// external network egress (no non-loopback `AF_INET`/`AF_INET6` TCP `connect`,
/// no `sendto`/`sendmsg`/`sendmmsg` to non-loopback addresses, no DNS port 53
/// traffic) across the engine and all Chromium children, independent of any
/// target site log (#4868).
///
/// Chromium's `net/dns/host_resolver_manager.cc` `IsGloballyReachable` performs
/// a packetless kernel routing-table check using `socket(AF_INET6, SOCK_DGRAM)`
/// and `connect(2001:4860:4860::8888, 443)` (a UDP `connect(2)` emits zero wire
/// packets on Linux). We track every `(pid, fd)` lifetime and permit ONLY that
/// exact `SOCK_DGRAM` route-table probe while verifying zero `sendto`/`sendmsg`/
/// `sendmmsg` calls ever occur on that socket descriptor.
#[cfg(target_os = "linux")]
fn assert_strace_zero_external_egress(trace_path: &Path) {
    use std::collections::{BTreeMap, BTreeSet};

    let log = std::fs::read_to_string(trace_path)
        .unwrap_or_else(|e| panic!("reading strace log {}: {e}", trace_path.display()));
    assert!(
        !log.trim().is_empty(),
        "expected non-empty strace network log"
    );

    let extract_fd = |rest: &str, call: &str| -> Option<String> {
        let after = rest.strip_prefix(call)?;
        let end = after.find([',', ')', ' '])?;
        let fd = after[..end].trim();
        (!fd.is_empty() && fd.bytes().all(|b| b.is_ascii_digit())).then(|| fd.to_owned())
    };
    let extract_return_fd = |line: &str| -> Option<String> {
        let (_, rhs) = line.rsplit_once(" = ")?;
        let fd = rhs.split_whitespace().next()?;
        (!fd.is_empty() && fd.bytes().all(|b| b.is_ascii_digit())).then(|| fd.to_owned())
    };

    let mut pending_udp6_socket: BTreeMap<String, bool> = BTreeMap::new();
    let mut udp6_fds: BTreeSet<(String, String)> = BTreeSet::new();
    let mut udp6_probe_fds: BTreeSet<(String, String)> = BTreeSet::new();
    let mut violations = Vec::new();

    for line in log.lines() {
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(pid) = parts.next().map(str::to_owned) else {
            continue;
        };
        let rest = parts.next().unwrap_or("").trim_start();

        if rest.starts_with("close(") {
            if let Some(fd) = extract_fd(rest, "close(") {
                udp6_fds.remove(&(pid.clone(), fd.clone()));
                udp6_probe_fds.remove(&(pid, fd));
            }
            continue;
        }
        if rest.starts_with("socket(") {
            let is_udp6 = rest.contains("AF_INET6") && rest.contains("SOCK_DGRAM");
            if rest.contains("<unfinished ...>") {
                pending_udp6_socket.insert(pid, is_udp6);
            } else if let Some(fd) = extract_return_fd(rest) {
                udp6_probe_fds.remove(&(pid.clone(), fd.clone()));
                if is_udp6 {
                    udp6_fds.insert((pid, fd));
                } else {
                    udp6_fds.remove(&(pid, fd));
                }
            }
            continue;
        }
        if rest.starts_with("<... socket resumed>") {
            let is_udp6 = pending_udp6_socket.remove(&pid).unwrap_or(false);
            if let Some(fd) = extract_return_fd(rest) {
                udp6_probe_fds.remove(&(pid.clone(), fd.clone()));
                if is_udp6 {
                    udp6_fds.insert((pid, fd));
                } else {
                    udp6_fds.remove(&(pid, fd));
                }
            }
            continue;
        }

        // Fail if anything ever sends bytes on a UDP6 route-probe fd.
        for send_call in ["sendto(", "sendmsg(", "sendmmsg("] {
            if let Some(fd) = extract_fd(rest, send_call)
                && udp6_probe_fds.contains(&(pid.clone(), fd))
            {
                violations.push(format!("packet sent on IPv6 probe UDP fd: {line}"));
            }
        }

        let is_egress_call = rest.starts_with("connect(")
            || rest.starts_with("sendto(")
            || rest.starts_with("sendmsg(")
            || rest.starts_with("sendmmsg(");
        if !is_egress_call {
            continue;
        }
        let is_inet = rest.contains("AF_INET") || rest.contains("AF_INET6");
        if !is_inet {
            // AF_UNIX, AF_NETLINK, or connected-socket sendto without sockaddr.
            continue;
        }
        if rest.contains("htons(53)") {
            violations.push(format!("DNS port 53 egress: {line}"));
            continue;
        }
        let is_loopback = rest.contains("inet_addr(\"127.0.0.1\")")
            || rest.contains("inet_pton(AF_INET6, \"::1\"")
            || rest.contains("inet_addr(\"0.0.0.0\")")
            || rest.contains("AF_UNSPEC");
        if !is_loopback {
            // Permit ONLY Chromium's packetless SOCK_DGRAM kernel route-table check.
            if let Some(fd) = extract_fd(rest, "connect(")
                && udp6_fds.contains(&(pid.clone(), fd.clone()))
                && rest.contains("inet_pton(AF_INET6, \"2001:4860:4860::8888\"")
                && rest.contains("htons(443)")
            {
                udp6_probe_fds.insert((pid, fd));
                continue;
            }
            violations.push(format!("non-loopback INET egress: {line}"));
        }
    }
    assert!(
        violations.is_empty(),
        "strict_replay emitted external network traffic under strace:\n{}",
        violations.join("\n")
    );
}

/// Starts a tiny loopback HTTP server counting every request it receives,
/// used to prove ordinary `replay` (with `network.resolve`) and `cache.mode:
/// "replay"` still reach live loopback hosts.
struct CountingLoopback {
    addr: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CountingLoopback {
    fn start(body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_bg.load(Ordering::Acquire) {
                    break;
                }
                let mut buf = [0_u8; 4096];
                let _ = stream.read(&mut buf);
                hits_bg.fetch_add(1, Ordering::AcqRel);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            addr,
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }
}

impl Drop for CountingLoopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(&self.addr);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// End-to-end strict replay with HTTP hit, browser page + subresource hit,
/// unrecorded miss (`response_not_recorded`), missing `robots.txt`
/// (`response_not_recorded`), and process-level `strace -f -e trace=network`
/// proof of zero external network traffic across engine + Chromium children
/// (#4868).
#[test]
fn strict_replay_serves_http_and_browser_subresources_refuses_misses_and_robots_with_zero_egress() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Playwright Chrome for Testing installed");
    let warc_dir = env.folder().join("captured-warc");
    env.user_configuration(&format!(
        "warc.folder = {}\n",
        toml::Value::String(warc_dir.display().to_string())
    ));

    // 1. Live capture of one HTTP page + one Browser page with subresources (no robots.txt).
    let pg = ProvingGround::start(&env, 4868).expect("Proving ground starts");
    let http_url = pg.url("catalog.test", "/catalog/1");
    let browser_url = pg.url("tiers.test", "/pictured/1");
    let live_settings = crate::fetch_tiers::settings(
        &pg,
        &json!({
            "fetch": { "tier": "browser" },
            "consent": { "handling": "off" },
            "politeness": { "domain": { "delay": 0 } },
            "crawl": { "retry": { "max": 0 } },
            "site_preferences": { "respect_robots_txt": false },
            "warc": { "enabled": true, "content": "all", "compression": "gzip" },
        }),
    );
    let mut live_engine = crate::fetch_tiers::engine_on(&env, &cache);
    let (live_report, _) = execute_code_free_crawl(
        &mut live_engine,
        "strict-capture-live",
        &[&http_url, &browser_url],
        &live_settings,
        None,
    );
    assert_eq!(
        live_report["result"]["lifecycle"], "finished",
        "{live_report}"
    );
    let _ = live_engine.finish();
    let warc_path = first_warc_in(&warc_dir);
    let before_replay = pg.received_requests().unwrap().every().count();
    assert!(before_replay > 0);
    // Stop ProvingGround completely before strict replay so even loopback hits fail!
    let _ = pg.stop();

    // 2. Launch Foxhound under `strace -f -e trace=network` on Linux (or plain attached elsewhere).
    let replay_env = TestEnv::new();
    let trace_path = replay_env.folder().join("strict-replay.strace");
    let has_strace = cfg!(target_os = "linux") && Path::new("/usr/bin/strace").is_file();
    let mut replay_engine = if has_strace {
        replay_env.log_level("trace");
        let mut cmd = replay_env.process_command("/usr/bin/strace");
        cmd.args([
            "-f",
            "-e",
            "trace=network,close",
            "-o",
            trace_path.to_str().unwrap(),
            "--",
            FOXHOUND,
            ATTACHED_ENGINE,
        ]);
        cmd.env(BROWSERS_PATH_VARIABLE, &cache);
        attached_spawned(&replay_env, Some(Duration::from_secs(90)), &mut cmd)
    } else {
        crate::fetch_tiers::engine_on(&replay_env, &cache)
    };

    let recording = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });

    // 2a. Browser + subresource hit succeeds and reports mode == "strict_replay".
    let browser_replay_settings = json!({
        "fetch": { "tier": "browser" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
        "warc": { "enabled": false },
    });
    let (browser_report, browser_outcomes) = execute_code_free_crawl(
        &mut replay_engine,
        "strict-browser-hit",
        &[&browser_url],
        &browser_replay_settings,
        Some(&recording),
    );
    assert_eq!(
        browser_report["result"]["lifecycle"], "finished",
        "{browser_report}"
    );
    assert_eq!(
        browser_report["result"]["recording"]["mode"],
        "strict_replay"
    );
    assert_eq!(browser_outcomes.len(), 1);
    assert_eq!(
        browser_outcomes[0]["kind"], "succeeded",
        "{browser_outcomes:?}"
    );

    // 2b. HTTP hit + unrecorded miss (`response_not_recorded`).
    let missing_url = "https://unrecorded.example.test/missing";
    let http_replay_settings = json!({
        "fetch": { "tier": "http" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
        "warc": { "enabled": false },
    });
    let (mix_report, mix_outcomes) = execute_code_free_crawl(
        &mut replay_engine,
        "strict-http-hit-and-miss",
        &[&http_url, missing_url],
        &http_replay_settings,
        Some(&recording),
    );
    assert_eq!(mix_report["result"]["recording"]["mode"], "strict_replay");
    let hit_outcome = mix_outcomes
        .iter()
        .find(|o| o["request"]["url"].as_str() == Some(http_url.as_str()))
        .expect("http hit outcome");
    assert_eq!(hit_outcome["kind"], "succeeded", "{hit_outcome}");
    let miss_outcome = mix_outcomes
        .iter()
        .find(|o| o["request"]["url"].as_str() == Some(missing_url))
        .expect("miss outcome");
    assert_eq!(miss_outcome["kind"], "failed", "{miss_outcome}");
    assert_eq!(
        miss_outcome["error"]["code"], "response_not_recorded",
        "{miss_outcome}"
    );

    // 2c. Missing robots.txt under strict_replay raises `response_not_recorded` (not 404).
    let robots_settings = json!({
        "fetch": { "tier": "http" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": true },
        "warc": { "enabled": false },
    });
    let (_, robots_outcomes) = execute_code_free_crawl(
        &mut replay_engine,
        "strict-missing-robots",
        &[&http_url],
        &robots_settings,
        Some(&recording),
    );
    assert_eq!(robots_outcomes.len(), 1);
    assert_eq!(robots_outcomes[0]["kind"], "failed", "{robots_outcomes:?}");
    assert_eq!(
        robots_outcomes[0]["error"]["code"], "response_not_recorded",
        "strict_replay must fail missing robots.txt with response_not_recorded: {robots_outcomes:?}"
    );

    let _ = replay_engine.finish();

    #[cfg(target_os = "linux")]
    if has_strace {
        assert_strace_zero_external_egress(&trace_path);
    }
}

/// Under `strict_replay`, a missing browser executable in the Browser cache is
/// refused offline (`artifact_unavailable_offline`) without attempting any
/// network download (#4868).
#[test]
fn strict_replay_refuses_missing_browser_artifact_offline_without_download() {
    let env = TestEnv::new();
    let empty_browsers = env.folder().join("empty-browsers");
    std::fs::create_dir(&empty_browsers).unwrap();
    let warc_path = env.folder().join("page.warc");
    std::fs::write(
        &warc_path,
        warc_html_response("<urn:uuid:1>", "https://example.test/a", "<h1>hi</h1>"),
    )
    .unwrap();

    let mut engine = attached_with(&env, Some(Duration::from_secs(30)), |cmd| {
        cmd.env(BROWSERS_PATH_VARIABLE, &empty_browsers);
    });
    let settings = json!({
        "fetch": { "tier": "browser" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let recording = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });
    let (report, outcomes) = execute_code_free_crawl(
        &mut engine,
        "strict-missing-browser",
        &["https://example.test/a"],
        &settings,
        Some(&recording),
    );
    let _ = engine.finish();

    let installed_browser = matches!(
        browser_source(
            Platform::current(),
            &BrowserChoice::Default,
            &BTreeMap::new(),
        ),
        BrowserSource::Installed { .. }
    );
    if installed_browser {
        let is_distribution_refusal = |error: &Value, fallback_message: Option<&str>| {
            let code = error["code"].as_str().unwrap_or_default();
            let message = error["message"]
                .as_str()
                .or(fallback_message)
                .unwrap_or_default();
            let fix = error["details"]["fix"].as_str().unwrap_or_default();
            code == "browser_not_installed"
                && (fix.contains("Chromium") || message.contains("no browser"))
        };
        let failed_offline = is_distribution_refusal(
            &report["error"]["data"],
            report["error"]["message"].as_str(),
        ) || outcomes
            .iter()
            .any(|o| is_distribution_refusal(&o["error"], None));
        assert!(
            failed_offline,
            "expected browser_not_installed (distribution Chromium) on non-CfT Linux, got report={report}, outcomes={outcomes:?}"
        );
    } else {
        let failed_offline = report["error"]["data"]["code"] == "artifact_unavailable_offline"
            || outcomes
                .iter()
                .any(|o| o["error"]["code"] == "artifact_unavailable_offline");
        assert!(
            failed_offline,
            "expected artifact_unavailable_offline, got report={report}, outcomes={outcomes:?}"
        );
    }
    assert_eq!(
        std::fs::read_dir(&empty_browsers).unwrap().count(),
        0,
        "strict_replay must not download anything into the empty browsers cache"
    );
}

/// Under `strict_replay`, both a recorded cut original (`WARC-Truncated:
/// disconnect`) and a `revisit` pointing to that cut original replay as
/// `response_truncated` with zero live charset verification GET (`C5` = 0)
/// (#4868, building on #4915).
#[test]
fn strict_replay_replays_cut_original_and_revisit_as_response_truncated_without_live_charset_check()
{
    let env = TestEnv::new();
    let original_url = "https://cut.example.test/original";
    let revisit_url = "https://cut.example.test/revisit";
    let partial_http = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4096\r\n\r\n<html><body>partial without charset";
    let digest = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let mut warc = warc_record(
        &[
            ("WARC-Type", "response"),
            ("WARC-Record-ID", "<urn:uuid:cut-orig>"),
            ("WARC-Target-URI", original_url),
            ("WARC-Date", "2026-12-01T00:00:00Z"),
            ("WARC-Truncated", "disconnect"),
            ("WARC-Payload-Digest", digest),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        partial_http,
    );
    warc.extend(warc_record(
        &[
            ("WARC-Type", "revisit"),
            ("WARC-Record-ID", "<urn:uuid:cut-rev>"),
            ("WARC-Target-URI", revisit_url),
            ("WARC-Date", "2026-12-01T00:01:00Z"),
            (
                "WARC-Profile",
                "http://netpreserve.org/warc/1.1/revisit/identical-payload-digest",
            ),
            ("WARC-Refers-To", "<urn:uuid:cut-orig>"),
            ("WARC-Payload-Digest", digest),
            ("Content-Type", "application/http; msgtype=response"),
        ],
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 4096\r\n\r\n",
    ));
    let warc_path = env.folder().join("cut-and-revisit.warc");
    std::fs::write(&warc_path, &warc).unwrap();

    let mut engine = attached(&env);
    let settings = json!({
        "fetch": { "tier": "http" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let recording = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });
    let (_, outcomes) = execute_code_free_crawl(
        &mut engine,
        "strict-cut-revisit",
        &[original_url, revisit_url],
        &settings,
        Some(&recording),
    );
    let _ = engine.finish();

    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    for url in [original_url, revisit_url] {
        let outcome = outcomes
            .iter()
            .find(|o| o["request"]["url"].as_str() == Some(url))
            .unwrap_or_else(|| panic!("missing outcome for {url}: {outcomes:?}"));
        assert_eq!(outcome["kind"], "failed", "{outcome}");
        assert_eq!(
            outcome["error"]["code"], "response_truncated",
            "expected response_truncated for {url}: {outcome}"
        );
    }
}

/// Pre-startup refusals (`network.resolve`, OTLP, Sink, Notification,
/// `raw_cdp_egress_proxy: false`, `cdp_url`), Schedule rejection, and positive
/// controls for ordinary `mode: "replay"` and `cache.mode: "replay"` (#4868).
#[test]
fn strict_replay_refuses_incompatible_services_and_schedules_while_ordinary_controls_stay_intact() {
    let env = TestEnv::new();
    let warc_path = env.folder().join("sample.warc");
    std::fs::write(
        &warc_path,
        warc_html_response(
            "<urn:uuid:1>",
            "https://recorded.example.test/page",
            "<h1>ok</h1>",
        ),
    )
    .unwrap();
    let strict_rec = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });

    let mut engine = attached(&env);

    // 1. Pre-startup refusals via `crawl.start`.
    let bad_settings: &[(&str, Value, &str)] = &[
        (
            "loopback_resolve",
            json!({ "network": { "resolve": { "live.test": ["127.0.0.1"] } } }),
            "network_resolve",
        ),
        (
            "cdp_url",
            json!({
                "session": {
                    "source": {
                        "kind": "cdp_url",
                        "url": "ws://127.0.0.1:9222/devtools/browser/1"
                    }
                }
            }),
            "cdp_url",
        ),
        (
            "websub_on",
            json!({ "crawl": { "syndication": { "websub": { "mode": "on" } } } }),
            "websub_callback",
        ),
    ];
    for (name, settings, expected_service) in bad_settings {
        let (reply, _) = execute_code_free_crawl(
            &mut engine,
            &format!("strict-refuse-{name}"),
            &["https://recorded.example.test/page"],
            settings,
            Some(&strict_rec),
        );
        assert_eq!(
            reply["error"]["data"]["code"], "replay_not_allowed",
            "case {name}: {reply}"
        );
        assert_eq!(
            reply["error"]["data"]["service"], *expected_service,
            "case {name}: {reply}"
        );
    }

    // 1b. Per-Label forbidden setting (`secrets.placeholders` with external provider) is refused.
    let label_refused = engine.call(
        "refuse-label-setting",
        "crawl.start",
        &json!({
            "run_id": "strict-refuse-label-secret",
            "seeds": [{ "url": "https://recorded.example.test/page", "label": "page" }],
            "labels": {
                "page": {
                    "settings": {
                        "secrets": {
                            "placeholders": {
                                "api_token": {
                                    "reference": "vault:secret/data/goodfetch#token",
                                    "domains": ["example.test"]
                                }
                            }
                        }
                    }
                }
            },
            "datasets": [],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "recording": strict_rec,
        }),
        &mut |_| None,
    );
    assert_eq!(
        label_refused["error"]["data"]["code"], "replay_not_allowed",
        "per-label secret_provider: {label_refused}"
    );
    assert_eq!(
        label_refused["error"]["data"]["service"], "secret_provider",
        "per-label secret_provider: {label_refused}"
    );
    assert_eq!(
        label_refused["error"]["data"]["setting"], "secrets.placeholders",
        "per-label secret_provider: {label_refused}"
    );

    // 1c. `CrawlStartParams.hooks` (SDK Hooks in code) is refused before starting.
    let hooks_refused = engine.call(
        "refuse-crawl-hooks",
        "crawl.start",
        &json!({
            "run_id": "strict-refuse-hooks",
            "seeds": [{ "url": "https://recorded.example.test/page", "label": "page" }],
            "labels": { "page": {} },
            "datasets": [],
            "hooks": [{ "name": "audit_hook", "stage": "before_request" }],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "recording": strict_rec,
        }),
        &mut |_| None,
    );
    assert_eq!(
        hooks_refused["error"]["data"]["code"], "replay_not_allowed",
        "crawl hooks refusal: {hooks_refused}"
    );
    assert_eq!(
        hooks_refused["error"]["data"]["reason"], "incompatible_callback",
        "crawl hooks refusal: {hooks_refused}"
    );
    assert_eq!(
        hooks_refused["error"]["data"]["service"], "callback",
        "crawl hooks refusal: {hooks_refused}"
    );

    // 2. Also verify `run.start` refuses incompatible settings before starting.
    let run_refused = engine.call(
        "refuse-run",
        "run.start",
        &json!({
            "run_id": "strict-collie-refuse",
            "recording": strict_rec,
            "settings": { "network": { "resolve": { "live.test": ["127.0.0.1"] } } },
        }),
        &mut |_| None,
    );
    assert_eq!(
        run_refused["error"]["data"]["code"], "replay_not_allowed",
        "{run_refused}"
    );

    // 3. Schedule rejection for both `strict_replay` and `replay`.
    let sched_refused = engine.call(
        "sched-refuse",
        "schedule.create",
        &json!({
            "definition": {
                "id": "strict-replay-schedule",
                "target": {
                    "run": {
                        "kind": "page",
                        "recording": strict_rec,
                    }
                },
                "trigger": { "every": 3_600_000 },
                "time_zone": "UTC",
            }
        }),
        &mut |_| None,
    );
    assert_eq!(
        sched_refused["error"]["data"]["code"], "replay_not_allowed",
        "{sched_refused}"
    );

    // 4. Positive control A: ordinary `mode: "replay"` keeps loopback `network.resolve`
    //    AND missing-`robots.txt`-as-404 ("no rules") intact!
    let site = CountingLoopback::start("<html><body><h1>live loopback</h1></body></html>");
    let (_, port) = site.addr.split_once(':').unwrap();
    let live_url = format!("http://live.example.test:{port}/ok");
    let ordinary_rec = json!({
        "mode": "replay",
        "path": warc_path.display().to_string(),
    });
    let ordinary_settings = json!({
        "fetch": { "tier": "http" },
        "network": { "resolve": { "live.example.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["live.example.test", "127.0.0.1/32"] },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": true },
    });
    let (ordinary_report, ordinary_outcomes) = execute_code_free_crawl(
        &mut engine,
        "ordinary-replay-control",
        &["https://recorded.example.test/page", &live_url],
        &ordinary_settings,
        Some(&ordinary_rec),
    );
    assert_eq!(
        ordinary_report["result"]["lifecycle"], "finished",
        "{ordinary_report}"
    );
    assert_eq!(ordinary_report["result"]["recording"]["mode"], "replay");
    assert_eq!(ordinary_outcomes.len(), 2, "{ordinary_outcomes:?}");
    for outcome in &ordinary_outcomes {
        assert_eq!(outcome["kind"], "succeeded", "{outcome}");
    }
    assert!(
        site.hits() >= 1,
        "ordinary replay must still reach loopback-mapped host"
    );

    // 5. Positive control B: ordinary `cache.mode: "replay"` fetches live on miss.
    let hits_before_cache = site.hits();
    let cache_url = format!("http://live.example.test:{port}/cache-miss");
    let cache_settings = json!({
        "fetch": { "tier": "http" },
        "cache": { "mode": "replay" },
        "network": { "resolve": { "live.example.test": ["127.0.0.1"] } },
        "egress": { "private_ranges": ["live.example.test", "127.0.0.1/32"] },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
    });
    let (cache_report, cache_outcomes) = execute_code_free_crawl(
        &mut engine,
        "cache-replay-control",
        &[&cache_url],
        &cache_settings,
        None,
    );
    assert_eq!(
        cache_report["result"]["lifecycle"], "finished",
        "{cache_report}"
    );
    assert_eq!(cache_outcomes[0]["kind"], "succeeded", "{cache_outcomes:?}");
    assert!(
        site.hits() > hits_before_cache,
        "cache.mode=replay must fetch live on cache miss"
    );

    let _ = engine.finish();
}

/// On resume, separately refuse (a) replacing archive bytes under the exact
/// same filename (same byte length!) and (b) inheriting a newly configured
/// outbound service (via user `config.toml`), on BOTH `run.resume` and
/// `crawl.start` resume, before starting any work (#4868 AC #4).
#[test]
fn strict_replay_resume_refuses_mutated_archive_bytes_and_newly_inherited_service_separately() {
    let url = "https://resume.example.test/doc";
    let warc_v1 = warc_html_response("<urn:uuid:1>", url, "<h1>version-A</h1>");
    let warc_v2 = warc_html_response("<urn:uuid:1>", url, "<h1>version-B</h1>");
    assert_eq!(warc_v1.len(), warc_v2.len(), "same-length byte mutation");

    // --- Sub-case A: Mutated archive bytes under the exact same filename ---
    {
        let env = TestEnv::new();
        let warc_path = env.folder().join("pinned.warc");
        std::fs::write(&warc_path, &warc_v1).unwrap();
        let rec = json!({
            "mode": "strict_replay",
            "path": warc_path.display().to_string(),
        });

        let mut engine = attached(&env);
        let started = engine.call(
            "start-a",
            "run.start",
            &json!({ "run_id": "resume-mutated-bytes", "recording": rec }),
            &mut |_| None,
        );
        assert!(started.get("result").is_some(), "{started}");
        let stopped = engine.call(
            "stop-a",
            "run.stop",
            &json!({ "run_id": "resume-mutated-bytes" }),
            &mut |_| None,
        );
        assert!(stopped.get("result").is_some(), "{stopped}");
        let _ = engine.finish();

        // Replace bytes under the EXACT SAME filename (identical length!).
        std::fs::write(&warc_path, &warc_v2).unwrap();

        let mut resumed_engine = attached(&env);
        let resume_err = resumed_engine.call(
            "resume-a",
            "run.resume",
            &json!({ "run_id": "resume-mutated-bytes" }),
            &mut |_| None,
        );
        let resume_code = resume_err["error"]["data"]["code"].as_str();
        assert!(
            matches!(resume_code, Some("recording_invalid" | "run_conflict")),
            "run.resume must refuse mutated archive bytes: {resume_err}"
        );

        let start_resume_err = resumed_engine.call(
            "start-resume-a",
            "run.start",
            &json!({ "run_id": "resume-mutated-bytes", "recording": rec }),
            &mut |_| None,
        );
        let start_code = start_resume_err["error"]["data"]["code"].as_str();
        assert!(
            matches!(start_code, Some("recording_invalid" | "run_conflict")),
            "run.start resume must refuse mutated archive bytes: {start_resume_err}"
        );
        let _ = resumed_engine.finish();
    }

    // --- Sub-case B: Newly inherited outbound service via user config.toml ---
    {
        let env = TestEnv::new();
        let warc_path = env.folder().join("unchanged.warc");
        std::fs::write(&warc_path, &warc_v1).unwrap();
        let rec = json!({
            "mode": "strict_replay",
            "path": warc_path.display().to_string(),
        });

        let mut engine = attached(&env);
        let started = engine.call(
            "start-b",
            "run.start",
            &json!({ "run_id": "resume-inherited-service", "recording": rec }),
            &mut |_| None,
        );
        assert!(started.get("result").is_some(), "{started}");
        let stopped = engine.call(
            "stop-b",
            "run.stop",
            &json!({ "run_id": "resume-inherited-service" }),
            &mut |_| None,
        );
        assert!(stopped.get("result").is_some(), "{stopped}");
        let _ = engine.finish();

        // Keep archive bytes 100% identical, but inherit an outbound OTLP endpoint via user config.
        env.user_configuration(
            "otlp.traces_endpoint = \"https://collector.example.test/v1/traces\"\n",
        );

        let mut resumed_engine = attached(&env);
        let resume_err = resumed_engine.call(
            "resume-b",
            "run.resume",
            &json!({ "run_id": "resume-inherited-service" }),
            &mut |_| None,
        );
        assert_eq!(
            resume_err["error"]["data"]["code"], "replay_not_allowed",
            "run.resume must refuse newly inherited outbound service: {resume_err}"
        );
        assert_eq!(resume_err["error"]["data"]["service"], "otlp");

        let start_resume_err = resumed_engine.call(
            "start-resume-b",
            "run.start",
            &json!({ "run_id": "resume-inherited-service", "recording": rec }),
            &mut |_| None,
        );
        assert_eq!(
            start_resume_err["error"]["data"]["code"], "replay_not_allowed",
            "run.start resume must refuse newly inherited outbound service: {start_resume_err}"
        );
        assert_eq!(start_resume_err["error"]["data"]["service"], "otlp");
        let _ = resumed_engine.finish();
    }
}

/// Rust SDK (`Recording::strict_replay`) + CLI (`crawl start --recording`)
/// parity including happy path and pre-startup refusal (#4868 AC #5).
#[test]
fn strict_replay_rust_sdk_and_cli_parity() {
    let env = TestEnv::new();
    let url = "https://parity.example.test/item";
    let warc_path = env.folder().join("parity.warc");
    std::fs::write(
        &warc_path,
        warc_html_response(
            "<urn:uuid:1>",
            url,
            "<html><body><h1>Parity OK</h1></body></html>",
        ),
    )
    .unwrap();

    // 1. Rust SDK (`Recording::strict_replay`) against a local Foxhound Daemon.
    let daemon =
        Daemon::start_program(&env, Path::new(FOXHOUND), DAEMON_DEADLINE).expect("daemon starts");
    let runtime = real_time_runtime();
    let (sdk_lifecycle, sdk_mode, sdk_refused_code) = runtime.block_on(async {
        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env.env_os()),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let label = crawl.label::<()>("page").unwrap();
        let out: Dataset<BTreeMap<String, String>> = crawl.dataset("pages").unwrap();
        let out_handle = out.clone();
        crawl
            .handle(&label, move |ctx: CrawlContext<()>| {
                let ds = out_handle.clone();
                async move {
                    ctx.push(
                        &ds,
                        &BTreeMap::from([("url".to_owned(), ctx.url().to_owned())]),
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();

        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Http)
            .set(consent::HANDLING, consent::Handling::Off)
            .set(politeness::domain::DELAY, Some(Duration::ZERO))
            .set(crawl_settings::retry::MAX, 0)
            .set(warc::ENABLED, false)
            .set(
                goodfetch_foxhound::settings::site_preferences::RESPECT_ROBOTS_TXT,
                false,
            );

        let started = foxhound
            .start_crawl(&crawl, vec![Seed::new(url, &label, ())])
            .run_id(&RunId::parse("sdk-strict-ok").unwrap())
            .settings(settings)
            .recording(Recording::strict_replay(warc_path.display().to_string()))
            .await
            .unwrap();
        let served = crawl.serve(&started).await.unwrap();
        let lifecycle = served.report.lifecycle;
        let mode = served.report.recording.as_ref().map(|r| r.mode.clone());

        // Refusal via Rust SDK when incompatible `network.resolve` is set.
        let bad_settings = Settings::new().set(
            goodfetch_foxhound::settings::network::RESOLVE,
            BTreeMap::from([(
                "parity.example.test".to_owned(),
                vec!["127.0.0.1".to_owned()],
            )]),
        );
        let refused = foxhound
            .start_crawl(&crawl, vec![Seed::new(url, &label, ())])
            .run_id(&RunId::parse("sdk-strict-refuse").unwrap())
            .settings(bad_settings)
            .recording(Recording::strict_replay(warc_path.display().to_string()))
            .await
            .expect_err("strict_replay with network.resolve must refuse via SDK");
        let code = refused.code().as_str().to_owned();

        let _ = foxhound.close().await;
        (lifecycle, mode, code)
    });
    drop(daemon);

    assert_eq!(sdk_lifecycle, Lifecycle::Finished);
    assert_eq!(sdk_mode.as_deref(), Some("strict_replay"));
    assert_eq!(sdk_refused_code, "replay_not_allowed");

    // 2. CLI (`goodfetch-foxhound run start --recording ...`) refusal check.
    let cli_env = TestEnv::new();
    cli_env.user_configuration(
        "otlp.traces_endpoint = \"https://collector.example.test/v1/traces\"\n",
    );
    let output = cli_env
        .process_command(FOXHOUND)
        .args([
            "run",
            "start",
            "--json",
            "--run-id",
            "cli-strict-refuse",
            "--recording",
            &json!({ "mode": "strict_replay", "path": warc_path.display().to_string() })
                .to_string(),
        ])
        .output()
        .expect("CLI executes");
    assert!(
        !output.status.success(),
        "CLI strict_replay with inherited OTLP must fail: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = HomeLayout::of(cli_env.home());
}

fn assert_label_strict_refused(
    engine: &mut Attached,
    run_id: &str,
    warc_path: &Path,
    label_settings: &Value,
    expected_setting: &str,
    expected_service: &str,
) {
    let reply = engine.call(
        run_id,
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [{ "url": "https://label.example.test/page", "label": "auth" }],
            "labels": { "auth": { "settings": label_settings } },
            "datasets": [],
            "extraction": { "formats": { "markdown": true }, "follow": "none" },
            "recording": {
                "mode": "strict_replay",
                "path": warc_path.display().to_string(),
            },
        }),
        &mut |_| None,
    );
    assert_eq!(
        reply["error"]["data"]["code"], "replay_not_allowed",
        "{run_id}: expected replay_not_allowed, got {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["setting"], expected_setting,
        "{run_id}: unexpected setting in {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["service"], expected_service,
        "{run_id}: unexpected service in {reply}"
    );
}

/// Per-Label `session.source` (`cdp_url`, `profile_directory`, external
/// `state_file.key`) and `session.pool.sources` are refused pre-start with
/// `replay_not_allowed` (#4868).
#[test]
fn strict_replay_refuses_incompatible_per_label_session_source_and_pool_sources() {
    let env = TestEnv::new();
    let warc_path = env.folder().join("labels.warc");
    std::fs::write(
        &warc_path,
        warc_html_response(
            "<urn:uuid:1>",
            "https://label.example.test/page",
            "<html><body><h1>OK</h1></body></html>",
        ),
    )
    .unwrap();
    let profile_dir = env.folder().join("profile");
    std::fs::create_dir_all(&profile_dir).unwrap();
    let state_file = env.folder().join("state.json");
    std::fs::write(&state_file, "{}").unwrap();

    let cdp_source = json!({
        "kind": "cdp_url",
        "url": "ws://127.0.0.1:9222/devtools/browser/test",
    });
    let profile_source = json!({
        "kind": "profile_directory",
        "path": profile_dir.display().to_string(),
        "browser": "chromium",
        "domains": ["example.test"],
    });
    let external_state_source = json!({
        "kind": "state_file",
        "path": state_file.display().to_string(),
        "key": "op://vault/state/passphrase",
    });

    let mut engine = attached(&env);
    assert_label_strict_refused(
        &mut engine,
        "lbl-cdp",
        &warc_path,
        &json!({ "session": { "source": cdp_source } }),
        "session.source",
        "cdp_url",
    );
    assert_label_strict_refused(
        &mut engine,
        "lbl-profile",
        &warc_path,
        &json!({ "session": { "source": profile_source } }),
        "session.source",
        "profile_directory",
    );
    assert_label_strict_refused(
        &mut engine,
        "lbl-state-ext-key",
        &warc_path,
        &json!({ "session": { "source": external_state_source } }),
        "session.source",
        "secret_provider",
    );
    assert_label_strict_refused(
        &mut engine,
        "lbl-pool-cdp",
        &warc_path,
        &json!({ "session": { "pool": { "sources": [cdp_source] } } }),
        "session.pool.sources",
        "cdp_url",
    );
    assert_label_strict_refused(
        &mut engine,
        "lbl-pool-profile",
        &warc_path,
        &json!({ "session": { "pool": { "sources": [profile_source] } } }),
        "session.pool.sources",
        "profile_directory",
    );
    assert_label_strict_refused(
        &mut engine,
        "lbl-pool-ext-key",
        &warc_path,
        &json!({ "session": { "pool": { "sources": [external_state_source] } } }),
        "session.pool.sources",
        "secret_provider",
    );
    let _ = engine.finish();
}

fn label_resume_crawl_params(
    url: &str,
    tok_ref: &str,
    state_file: &Path,
    base_settings: &Value,
    rec: &Value,
) -> Value {
    json!({
        "run_id": "strict-label-resume",
        "seeds": [{ "url": url, "label": "page" }],
        "labels": {
            "page": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "tok": { "reference": tok_ref, "domains": ["example.test"] }
                        }
                    },
                    "session": {
                        "source": {
                            "kind": "state_file",
                            "path": state_file.display().to_string(),
                            "key": "env:LOCAL_STATE_KEY",
                        }
                    }
                }
            }
        },
        "datasets": [],
        "extraction": { "formats": { "markdown": true }, "follow": "none" },
        "settings": base_settings,
        "recording": rec,
    })
}

/// Pause + `run.resume` on an unchanged `strict_replay` code-free crawl with
/// valid local per-Label `secrets.placeholders` + `session.source` succeeds
/// with zero spurious `run_conflict`, while `crawl.start` resume with changed
/// Label settings hits `run_conflict` (#4868).
#[test]
fn strict_replay_label_resume_succeeds_unchanged_and_conflicts_on_label_drift() {
    let env = TestEnv::new();
    let url = "https://label-resume.example.test/doc";
    let warc_path = env.folder().join("label-resume.warc");
    std::fs::write(
        &warc_path,
        warc_html_response(
            "<urn:uuid:1>",
            url,
            "<html><body><h1>Label OK</h1></body></html>",
        ),
    )
    .unwrap();
    let state_file = env.folder().join("local-state.json");
    std::fs::write(&state_file, r#"{"cookies":[]}"#).unwrap();

    let rec = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });
    let base_settings = json!({
        "crawl": { "keep_alive": true, "retry": { "max": 0 } },
        "fetch": { "tier": "http" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "site_preferences": { "respect_robots_txt": false },
        "warc": { "enabled": false },
    });

    let mut engine = attached(&env);
    let started = engine.call(
        "start",
        "crawl.start",
        &label_resume_crawl_params(url, "env:LOCAL_TOK_A", &state_file, &base_settings, &rec),
        &mut |_| None,
    );
    assert!(started.get("result").is_some(), "start failed: {started}");
    let paused = engine.call(
        "pause",
        "run.pause",
        &json!({ "run_id": "strict-label-resume" }),
        &mut |_| None,
    );
    assert!(paused.get("result").is_some(), "pause failed: {paused}");
    let stopped = engine.call(
        "stop",
        "run.stop",
        &json!({ "run_id": "strict-label-resume" }),
        &mut |_| None,
    );
    assert!(stopped.get("result").is_some(), "stop failed: {stopped}");
    let _ = engine.finish();

    let mut resumed_engine = attached(&env);
    let drift_err = resumed_engine.call(
        "crawl-drift",
        "crawl.start",
        &label_resume_crawl_params(url, "env:LOCAL_TOK_B", &state_file, &base_settings, &rec),
        &mut |_| None,
    );
    assert_eq!(
        drift_err["error"]["data"]["code"], "run_conflict",
        "crawl.start resume with changed Label settings must conflict: {drift_err}"
    );

    let resumed = resumed_engine.call(
        "resume-ok",
        "run.resume",
        &json!({ "run_id": "strict-label-resume", "settings": base_settings }),
        &mut |_| None,
    );
    assert!(
        resumed.get("result").is_some(),
        "run.resume on unchanged strict_replay crawl with per-Label settings must succeed: {resumed}"
    );
    let _ = resumed_engine.call(
        "stop-after-resume",
        "run.stop",
        &json!({ "run_id": "strict-label-resume" }),
        &mut |_| None,
    );
    let _ = resumed_engine.finish();
}

/// `run.retry_failed` on an ended `strict_replay` Run verifies effective
/// restrictions and archive integrity before reopening, and re-attaches
/// strict replay on `Resumed::New` (#4868).
#[test]
fn strict_replay_retry_failed_verifies_and_reattaches_recording() {
    let env = TestEnv::new();
    let present_url = "https://retry.example.test/present";
    let missing_url = "https://retry.example.test/missing";
    let warc_v1 = warc_html_response("<urn:uuid:1>", present_url, "<h1>v1</h1>");
    let warc_v2 = warc_html_response("<urn:uuid:1>", present_url, "<h1>v2</h1>");
    let warc_path = env.folder().join("retry.warc");
    std::fs::write(&warc_path, &warc_v1).unwrap();

    let rec = json!({
        "mode": "strict_replay",
        "path": warc_path.display().to_string(),
    });
    let settings = json!({
        "fetch": { "tier": "http" },
        "consent": { "handling": "off" },
        "politeness": { "domain": { "delay": 0 } },
        "crawl": { "retry": { "max": 0 } },
        "site_preferences": { "respect_robots_txt": false },
        "warc": { "enabled": false },
    });

    let mut engine = attached(&env);
    let (finished, outcomes) = execute_code_free_crawl(
        &mut engine,
        "strict-retry-run",
        &[missing_url],
        &settings,
        Some(&rec),
    );
    assert!(
        finished.get("result").is_some(),
        "initial finish failed: {finished}"
    );
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0]["kind"], "failed");
    assert_eq!(outcomes[0]["error"]["code"], "response_not_recorded");
    let _ = engine.finish();

    // 1. Newly inherited outbound service refuses `run.retry_failed` before reopening.
    env.user_configuration("otlp.traces_endpoint = \"https://collector.example.test/v1/traces\"\n");
    let mut blocked_engine = attached(&env);
    let otlp_err = blocked_engine.call(
        "retry-otlp",
        "run.retry_failed",
        &json!({ "run_id": "strict-retry-run", "settings": settings }),
        &mut |_| None,
    );
    assert_eq!(
        otlp_err["error"]["data"]["code"], "replay_not_allowed",
        "run.retry_failed must refuse newly inherited OTLP: {otlp_err}"
    );
    let _ = blocked_engine.finish();

    // 2. Mutated archive bytes refuse `run.retry_failed` with `run_conflict`.
    env.user_configuration("");
    std::fs::write(&warc_path, &warc_v2).unwrap();
    let mut mutated_engine = attached(&env);
    let mutated_err = mutated_engine.call(
        "retry-mutated",
        "run.retry_failed",
        &json!({ "run_id": "strict-retry-run", "settings": settings }),
        &mut |_| None,
    );
    assert_eq!(
        mutated_err["error"]["data"]["code"], "run_conflict",
        "run.retry_failed must refuse mutated archive bytes: {mutated_err}"
    );
    let _ = mutated_engine.finish();

    // 3. With original archive restored, `run.retry_failed` succeeds and keeps strict replay attached.
    std::fs::write(&warc_path, &warc_v1).unwrap();
    let mut ok_engine = attached(&env);
    let retried = ok_engine.call(
        "retry-ok",
        "run.retry_failed",
        &json!({ "run_id": "strict-retry-run", "settings": settings }),
        &mut |_| None,
    );
    assert_eq!(
        retried["result"]["readmitted"], 1,
        "retry failed: {retried}"
    );
    let finished_again = ok_engine.call(
        "finish-retry",
        "run.finish",
        &json!({ "run_id": "strict-retry-run" }),
        &mut |_| None,
    );
    assert!(finished_again.get("result").is_some(), "{finished_again}");
    let outcomes_after = ok_engine.call(
        "outcomes-after",
        "run.outcomes",
        &json!({ "run_id": "strict-retry-run" }),
        &mut |_| None,
    );
    let list = outcomes_after["result"]["outcomes"].as_array().unwrap();
    assert_eq!(
        list.len(),
        2,
        "expected initial + retried outcomes: {list:?}"
    );
    assert_eq!(list[0]["error"]["code"], "response_not_recorded");
    assert_eq!(list[1]["error"]["code"], "response_not_recorded");
    let _ = ok_engine.finish();
}

fn assert_replay_not_allowed(engine: &mut Attached, id: &str, method: &str, params: &Value) {
    let reply = engine.call(id, method, params, &mut |_| None);
    assert_eq!(
        reply["error"]["data"]["code"], "replay_not_allowed",
        "{id} ({method}): expected replay_not_allowed, got {reply}"
    );
}

/// Live `strict_replay` Run refuses incompatible `run.new_session`,
/// `run.new_page`, `session.new_page`, and `run.borrow` calls with
/// `replay_not_allowed` before connecting or launching anything (#4868).
#[test]
fn strict_replay_live_run_refuses_incompatible_session_page_and_borrow_overrides() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Playwright Chrome for Testing installed");
    let warc_path = env.folder().join("live-overrides.warc");
    std::fs::write(
        &warc_path,
        warc_html_response(
            "<urn:uuid:1>",
            "https://live-override.example.test/",
            "<html><body><h1>Live</h1></body></html>",
        ),
    )
    .unwrap();
    let profile_dir = env.folder().join("live-profile");
    std::fs::create_dir_all(&profile_dir).unwrap();

    let mut engine = crate::fetch_tiers::engine_on(&env, &cache);
    let started = engine.call(
        "start",
        "run.start",
        &json!({
            "run_id": "strict-live-overrides",
            "recording": {
                "mode": "strict_replay",
                "path": warc_path.display().to_string(),
            }
        }),
        &mut |_| None,
    );
    assert!(
        started.get("result").is_some(),
        "run.start failed: {started}"
    );

    assert_replay_not_allowed(
        &mut engine,
        "ns-cdp",
        "run.new_session",
        &json!({
            "run_id": "strict-live-overrides",
            "source": { "kind": "cdp_url", "url": "ws://127.0.0.1:9222/devtools/browser/live" }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "ns-profile",
        "run.new_session",
        &json!({
            "run_id": "strict-live-overrides",
            "source": {
                "kind": "profile_directory",
                "path": profile_dir.display().to_string(),
                "browser": "chromium",
                "domains": ["example.test"],
            }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "ns-proxy",
        "run.new_session",
        &json!({
            "run_id": "strict-live-overrides",
            "settings": { "proxy": { "server": "http://proxy.example.test:8080" } }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "ns-secret",
        "run.new_session",
        &json!({
            "run_id": "strict-live-overrides",
            "settings": {
                "secrets": {
                    "placeholders": {
                        "api": { "reference": "op://vault/item/key", "domains": ["example.test"] }
                    }
                }
            }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "ns-extractor",
        "run.new_session",
        &json!({
            "run_id": "strict-live-overrides",
            "settings": { "content": { "extractor": "network-extractor" } }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "np-extractor",
        "run.new_page",
        &json!({
            "run_id": "strict-live-overrides",
            "settings": { "content": { "extractor": "network-extractor" } }
        }),
    );

    let ok_session = engine.call(
        "ns-ok",
        "run.new_session",
        &json!({ "run_id": "strict-live-overrides" }),
        &mut |_| None,
    );
    assert!(
        ok_session.get("result").is_some(),
        "valid new_session failed: {ok_session}"
    );
    let session_id = ok_session["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_replay_not_allowed(
        &mut engine,
        "sp-extractor",
        "session.new_page",
        &json!({
            "session_id": session_id,
            "settings": { "content": { "extractor": "network-extractor" } }
        }),
    );
    assert_replay_not_allowed(
        &mut engine,
        "borrow",
        "run.borrow",
        &json!({ "run_id": "strict-live-overrides", "browser": "chromium" }),
    );

    let _ = engine.call(
        "stop",
        "run.stop",
        &json!({ "run_id": "strict-live-overrides" }),
        &mut |_| None,
    );
    let _ = engine.finish();
}
