//! URL identity conformance cases on Foxhound's executable against the Proving
//! ground (ADR 0120; pitfall U07; story:6-211): every URL a crawl admits (seeds
//! and enqueues spelled with IDNA hosts, explicit and default ports, hex and
//! single-number IPv4 hosts, dot segments, and percent-encoding kept and added)
//! is parsed once by the WHATWG URL Standard, and every fetch tier (`http`,
//! `browser`, `light_browser`, and `discovered_api` where it replays a call)
//! requests that exact admitted URL unchanged.
#![expect(
    clippy::disallowed_types,
    reason = "the test's own local port-80 forward proxy binds a loopback listener outside the engine (ADR 0060)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use goodfetch_test_client::Attached;
#[cfg(not(windows))]
use goodfetch_test_support::browser_cache_with_lightpanda;
use goodfetch_test_support::{ProvingGround, TestEnv};
use rstest::rstest;
use serde_json::{Value, json};

#[cfg(not(windows))]
use crate::fetch_tiers::engine_on;
use crate::fetch_tiers::{engine, settings, tiers};
use crate::frontier::{Inside, added, crawl_declaring};

/// The Proving ground's seed.
const SEED: u64 = 2387;

/// The tier under test for the shared URL-identity matrix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tier {
    Http,
    Browser,
    #[cfg(not(windows))]
    LightBrowser,
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Browser => "browser",
            #[cfg(not(windows))]
            Self::LightBrowser => "light_browser",
        }
    }

    fn engine(self, env: &TestEnv) -> Attached {
        match self {
            Self::Http => crate::attached(env),
            Self::Browser => engine(env),
            #[cfg(not(windows))]
            Self::LightBrowser => {
                let cache = browser_cache_with_lightpanda(env)
                    .expect("Chrome for Testing and Lightpanda are installed");
                engine_on(env, &cache)
            }
        }
    }

    fn fetch_settings(self) -> Value {
        match self {
            Self::Http => json!({ "tier": "http" }),
            Self::Browser => json!({ "tier": "browser" }),
            #[cfg(not(windows))]
            Self::LightBrowser => json!({ "tier": "light_browser", "light_browser": true }),
        }
    }
}

/// Settings reaching every Proving ground host plus literal `127.0.0.1`,
/// with `robots.txt` off and zero retries so every observed request belongs to
/// a single attempt.
fn tier_settings(proving_ground: &ProvingGround, fetch: &Value, extra: &Value) -> Value {
    let mut combined = settings(
        proving_ground,
        &json!({
            "fetch": fetch,
            "crawl": { "retry": { "max": 0 }, "scope": { "strategy": "all" } },
            "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
        }),
    );
    combined["egress"]["private_ranges"]
        .as_array_mut()
        .unwrap()
        .push(json!("127.0.0.1"));
    if let (Some(base), Some(extra)) = (combined.as_object_mut(), extra.as_object()) {
        base.extend(extra.clone());
    }
    combined
}

/// Observed `(Host header, target)` pairs received by the Proving ground under
/// `prefix`, in arrival order.
fn received_under(proving_ground: &ProvingGround, prefix: &str) -> Vec<(String, String)> {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.target.starts_with(prefix))
        .map(|request| {
            let host_header = request
                .header("host")
                .expect("HTTP/1.1 request carries a Host header")
                .to_owned();
            (host_header, request.target.clone())
        })
        .collect()
}

/// A minimal local HTTP forward proxy for default-port (`:80`) tests: accepts
/// absolute-form `http://` requests on port 80, records the raw request target,
/// and forwards them in origin form (preserving the client's `Host` header
/// unchanged) to `upstream`, the Proving ground's bound address.
struct Port80Proxy {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    targets: Arc<Mutex<Vec<String>>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Port80Proxy {
    #[expect(
        clippy::disallowed_methods,
        reason = "the test's local port-80 forward proxy runs on dedicated OS threads outside any async worker (ADR 0060)"
    )]
    fn start(upstream: SocketAddr) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let targets = Arc::new(Mutex::new(Vec::new()));
        let stop_loop = Arc::clone(&stop);
        let targets_loop = Arc::clone(&targets);
        let thread = thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                if stop_loop.load(Ordering::Acquire) {
                    break;
                }
                let targets = Arc::clone(&targets_loop);
                thread::spawn(move || {
                    let _ = relay_one(stream, upstream, &targets);
                });
            }
        });
        Self {
            address,
            stop,
            targets,
            thread: Some(thread),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    fn targets(&self) -> Vec<String> {
        self.targets.lock().unwrap().clone()
    }
}

impl Drop for Port80Proxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Relays one plain HTTP proxy request from `client` to `upstream`, stripping
/// only proxy hop-by-hop headers and rewriting the absolute-form target to
/// origin form while leaving the `Host` header untouched.
fn relay_one(
    mut client: TcpStream,
    upstream: SocketAddr,
    targets: &Mutex<Vec<String>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
        let read = client.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..read]);
    };
    let head_text = std::str::from_utf8(&buf[..head_end - 4]).unwrap_or_default();
    let mut lines = head_text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split(' ');
    let (Some(method), Some(raw_target), Some(version)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Ok(());
    };
    targets.lock().unwrap().push(raw_target.to_owned());
    let origin_target = raw_target
        .strip_prefix("http://")
        .map_or(raw_target, |rest| {
            rest.find('/').map_or("/", |idx| &rest[idx..])
        });
    let mut forwarded = format!("{method} {origin_target} {version}\r\n");
    for line in lines {
        let lower = line
            .split_once(':')
            .map_or("", |(name, _)| name)
            .to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "proxy-authorization" | "proxy-connection" | "connection" | "keep-alive"
        ) {
            continue;
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    let mut server = TcpStream::connect(upstream)?;
    server.write_all(forwarded.as_bytes())?;
    server.write_all(&buf[head_end..])?;
    server.flush()?;
    let mut response = Vec::new();
    server.read_to_end(&mut response)?;
    client.write_all(&response)?;
    client.flush()
}

/// One URL-identity case: the input URL as spelled by the program, the exact
/// admitted URL the WHATWG parser must produce, and the exact `(Host, target)`
/// the Proving ground must receive on the wire.
struct IdentityCase {
    input: String,
    admitted: String,
    host_header: String,
    target: String,
}

fn seed_cases(port: u16) -> Vec<IdentityCase> {
    vec![
        IdentityCase {
            input: format!("http://Bücher.tiers.test:{port}/url-identity/idna-seed"),
            admitted: format!("http://xn--bcher-kva.tiers.test:{port}/url-identity/idna-seed"),
            host_header: format!("xn--bcher-kva.tiers.test:{port}"),
            target: "/url-identity/idna-seed".to_owned(),
        },
        IdentityCase {
            input: format!("http://tiers.test:{port}/url-identity/explicit-port"),
            admitted: format!("http://tiers.test:{port}/url-identity/explicit-port"),
            host_header: format!("tiers.test:{port}"),
            target: "/url-identity/explicit-port".to_owned(),
        },
        IdentityCase {
            input: format!("http://0x7f.0.0.1:{port}/url-identity/ipv4-hex"),
            admitted: format!("http://127.0.0.1:{port}/url-identity/ipv4-hex"),
            host_header: format!("127.0.0.1:{port}"),
            target: "/url-identity/ipv4-hex".to_owned(),
        },
        IdentityCase {
            input: format!("http://tiers.test:{port}/url-identity/a/b/../c/./%2e%2e/dot-seed"),
            admitted: format!("http://tiers.test:{port}/url-identity/a/dot-seed"),
            host_header: format!("tiers.test:{port}"),
            target: "/url-identity/a/dot-seed".to_owned(),
        },
        IdentityCase {
            input: format!(
                "http://tiers.test:{port}/url-identity/wörter/a%2Fb/tilde%7e/space here?q=café&sp=a b&kept=c%20d&plus=e+f&slash=g%2fh&tilde=%7e"
            ),
            admitted: format!(
                "http://tiers.test:{port}/url-identity/w%C3%B6rter/a%2Fb/tilde%7e/space%20here?q=caf%C3%A9&sp=a%20b&kept=c%20d&plus=e+f&slash=g%2fh&tilde=%7e"
            ),
            host_header: format!("tiers.test:{port}"),
            target: "/url-identity/w%C3%B6rter/a%2Fb/tilde%7e/space%20here?q=caf%C3%A9&sp=a%20b&kept=c%20d&plus=e+f&slash=g%2fh&tilde=%7e".to_owned(),
        },
    ]
}

fn enqueue_cases(port: u16) -> Vec<IdentityCase> {
    vec![
        IdentityCase {
            input: format!("http://bücher.tiers.test:{port}/url-identity/idna-enqueue"),
            admitted: format!("http://xn--bcher-kva.tiers.test:{port}/url-identity/idna-enqueue"),
            host_header: format!("xn--bcher-kva.tiers.test:{port}"),
            target: "/url-identity/idna-enqueue".to_owned(),
        },
        IdentityCase {
            input: format!("http://2130706433:{port}/url-identity/ipv4-decimal"),
            admitted: format!("http://127.0.0.1:{port}/url-identity/ipv4-decimal"),
            host_header: format!("127.0.0.1:{port}"),
            target: "/url-identity/ipv4-decimal".to_owned(),
        },
        IdentityCase {
            input: format!("http://tiers.test:{port}/url-identity/x/%2E/y/../dot-enqueue"),
            admitted: format!("http://tiers.test:{port}/url-identity/x/dot-enqueue"),
            host_header: format!("tiers.test:{port}"),
            target: "/url-identity/x/dot-enqueue".to_owned(),
        },
        IdentityCase {
            input: format!(
                "http://tiers.test:{port}/url-identity\\Zürich/p%2Fq/k%7e?v=a%20b&p=1+2&u=ü"
            ),
            admitted: format!(
                "http://tiers.test:{port}/url-identity/Z%C3%BCrich/p%2Fq/k%7e?v=a%20b&p=1+2&u=%C3%BC"
            ),
            host_header: format!("tiers.test:{port}"),
            target: "/url-identity/Z%C3%BCrich/p%2Fq/k%7e?v=a%20b&p=1+2&u=%C3%BC".to_owned(),
        },
    ]
}

/// Seeds and enqueues spelled with an IDNA host, an explicit port, hex and
/// single-number IPv4 hosts, dot segments, and percent-encoding kept and added
/// are admitted at their WHATWG URL and reach the Proving ground unchanged on
/// `http`, `browser`, and `light_browser` (ADR 0120; pitfall U07).
///
/// Covers: `story:6-211`, `operation:run.seeds`, `operation:crawl.start`, `operation:crawl_request.enqueue`
#[rstest]
#[case::http(Tier::Http)]
#[case::browser(Tier::Browser)]
#[cfg_attr(not(windows), case::light_browser(Tier::LightBrowser))]
fn admitted_url_reaches_the_site_unchanged_on_each_tier(#[case] tier: Tier) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let port = proving_ground.address().port();
    let seeds = seed_cases(port);
    let enqueues = enqueue_cases(port);
    let seed_inputs: Vec<Value> = seeds
        .iter()
        .map(|case| json!({ "url": case.input, "label": "page" }))
        .collect();
    let run_id = format!("url-identity-{}", tier.as_str());
    let mut attached = tier.engine(&env);

    let mut did_enqueue = false;
    let mut enqueued_answers = Vec::new();
    let report = crawl_declaring(
        &mut attached,
        &run_id,
        &seed_inputs,
        &json!({ "page": {} }),
        &tier_settings(&proving_ground, &tier.fetch_settings(), &json!({})),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            if !did_enqueue {
                did_enqueue = true;
                for case in &enqueues {
                    enqueued_answers.push(inside.enqueue(handle, &case.input, "page", None));
                }
            }
            json!({ "result": {} })
        },
    );
    let seed_answers = attached.call(
        "seeds",
        "run.seeds",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let received = received_under(&proving_ground, "/url-identity/");
    let recorded_tiers = tiers(&env, &run_id);
    assert!(attached.finished());

    let expected_seeds: Vec<Value> = seeds
        .iter()
        .enumerate()
        .map(|(index, case)| added(&(index + 1).to_string(), &case.admitted))
        .collect();
    let expected_enqueues: Vec<Value> = enqueues
        .iter()
        .enumerate()
        .map(|(index, case)| added(&(seeds.len() + index + 1).to_string(), &case.admitted))
        .collect();
    let expected_received: BTreeSet<(String, String)> = seeds
        .iter()
        .chain(enqueues.iter())
        .map(|case| (case.host_header.clone(), case.target.clone()))
        .collect();
    let actual_received: BTreeSet<(String, String)> = received.into_iter().collect();

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["requests"]["failed"],
            &seed_answers["result"]["seeds"],
            enqueued_answers,
            actual_received,
            recorded_tiers
                .iter()
                .all(|entry| entry[1] == json!(tier.as_str())),
            recorded_tiers.len(),
        ),
        (
            &json!("finished"),
            &json!(0),
            &Value::Array(expected_seeds),
            expected_enqueues,
            expected_received,
            true,
            seeds.len() + enqueues.len(),
        ),
        "{report}\n{recorded_tiers:?}"
    );
}

/// Seeds and enqueues spelled with an explicit default port (`:80`) have the
/// default port dropped by the WHATWG parser and reach the Proving ground with
/// no `:80` in `Host` or the proxy request target on `http` and `browser`
/// (ADR 0120; pitfall U07).
///
/// Covers: `story:6-211`, `operation:run.seeds`, `operation:crawl.start`, `operation:crawl_request.enqueue`
#[rstest]
#[case::http(Tier::Http)]
#[case::browser(Tier::Browser)]
fn explicit_default_port_is_dropped_on_the_wire(#[case] tier: Tier) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let proxy = Port80Proxy::start(proving_ground.address());
    let run_id = format!("url-identity-default-port-{}", tier.as_str());
    let seed_input = "http://tiers.test:80/url-identity/default-port-seed";
    let seed_admitted = "http://tiers.test/url-identity/default-port-seed";
    let enqueue_input = "http://Bücher.tiers.test:80/url-identity/a/../default-port-enqueue?q=café&sp=a%20b&plus=c+d&tilde=%7e";
    let enqueue_admitted = "http://xn--bcher-kva.tiers.test/url-identity/default-port-enqueue?q=caf%C3%A9&sp=a%20b&plus=c+d&tilde=%7e";
    let mut attached = tier.engine(&env);

    let mut did_enqueue = false;
    let mut enqueue_answer = Value::Null;
    let report = crawl_declaring(
        &mut attached,
        &run_id,
        &[json!({ "url": seed_input, "label": "page" })],
        &json!({ "page": {} }),
        &tier_settings(
            &proving_ground,
            &tier.fetch_settings(),
            &json!({ "proxy": { "server": proxy.url() } }),
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            if !did_enqueue {
                did_enqueue = true;
                enqueue_answer = inside.enqueue(handle, enqueue_input, "page", None);
            }
            json!({ "result": {} })
        },
    );
    let seed_answers = attached.call(
        "seeds",
        "run.seeds",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let received = received_under(&proving_ground, "/url-identity/");
    let proxy_targets = proxy.targets();
    let recorded_tiers = tiers(&env, &run_id);
    assert!(attached.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["requests"]["failed"],
            &seed_answers["result"]["seeds"],
            enqueue_answer,
            received,
            proxy_targets,
            recorded_tiers
                .iter()
                .all(|entry| entry[1] == json!(tier.as_str())),
            recorded_tiers.len(),
        ),
        (
            &json!("finished"),
            &json!(0),
            &json!([added("1", seed_admitted)]),
            added("2", enqueue_admitted),
            vec![
                (
                    "tiers.test".to_owned(),
                    "/url-identity/default-port-seed".to_owned(),
                ),
                (
                    "xn--bcher-kva.tiers.test".to_owned(),
                    "/url-identity/default-port-enqueue?q=caf%C3%A9&sp=a%20b&plus=c+d&tilde=%7e"
                        .to_owned(),
                ),
            ],
            vec![seed_admitted.to_owned(), enqueue_admitted.to_owned()],
            true,
            2,
        ),
        "{report}\n{recorded_tiers:?}"
    );
}

/// Arms `page.wait_for_request_finished` for the two pages of `/api/url-identity/list/`,
/// reloads the page so `discovered_api` replays the learned plan, and returns
/// the URLs the handler observed.
fn reload_list_and_collect_api_urls(inside: &mut Inside<'_>, handle: &Value) -> Vec<String> {
    let page_id = handle["page_id"].clone();
    let engine = inside.engine();
    let patterns = [
        ("finished-1", r"/api/url-identity/list/.*page=1$"),
        ("finished-2", r"/api/url-identity/list/.*page=2$"),
    ];
    for (id, pattern) in patterns {
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "page.wait_for_request_finished",
            "params": {
                "page_id": page_id,
                "url": { "kind": "regex", "pattern": pattern },
                "timeout": 15_000,
            },
        }));
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "reload",
        "method": "page.reload",
        "params": { "page_id": page_id },
    }));
    let mut replies = BTreeMap::new();
    while replies.len() < patterns.len() + 1 {
        let reply = engine.next().unwrap();
        let id = reply["id"].as_str().unwrap_or_default().to_owned();
        replies.insert(id, reply);
    }
    patterns
        .iter()
        .filter_map(|(id, _)| {
            replies[*id]
                .get("result")
                .and_then(|result| result["response"]["url"].as_str())
                .map(str::to_owned)
        })
        .collect()
}

/// Parameters for one `discovered_api` URL-identity case: a browser sample
/// URL, a second seed URL replayed on `discovered_api`, an enqueued URL
/// replayed on `discovered_api`, and the expected `(Host, target)` pairs for
/// every replayed API call.
struct DiscoveredApiCase {
    run_id: &'static str,
    use_port80_proxy: bool,
    sample_input: String,
    replay_seed_input: String,
    replay_enqueue_input: String,
    expected_admitted_seeds: [String; 2],
    expected_admitted_enqueue: String,
    expected_replayed_api: Vec<(String, String)>,
}

/// Splits an absolute `http://` URL into its `(Host header, target)` pair
/// without re-parsing or normalizing it.
fn host_and_target(url: &str) -> (String, String) {
    let rest = url.strip_prefix("http://").unwrap();
    let (host, target) = rest.split_at(rest.find('/').unwrap());
    (host.to_owned(), target.to_owned())
}

fn percent_and_dots_api_case(port: u16) -> DiscoveredApiCase {
    DiscoveredApiCase {
        run_id: "url-identity-api-percent-dots",
        use_port80_proxy: false,
        sample_input: format!(
            "http://tiers.test:{port}/url-identity/list/1/wörter/a%2Fb/tilde%7e/x/../s?q=café&sp=a b&kept=c%20d&plus=e+f&slash=g%2fh&tilde=%7e"
        ),
        replay_seed_input: format!(
            "http://tiers.test:{port}/url-identity/list/2/Zürich/c%2Fd/tilde%7e/y/../s?q=ü&sp=m n&kept=p%20q&plus=r+s&slash=t%2fu&tilde=%7e"
        ),
        replay_enqueue_input: format!(
            "http://tiers.test:{port}/url-identity/list/3/bücher/e%2Ff/tilde%7e/z/./../s?q=ö&sp=u v&kept=w%20x&plus=y+z&slash=a%2fb&tilde=%7e"
        ),
        expected_admitted_seeds: [
            format!(
                "http://tiers.test:{port}/url-identity/list/1/w%C3%B6rter/a%2Fb/tilde%7e/s?q=caf%C3%A9&sp=a%20b&kept=c%20d&plus=e+f&slash=g%2fh&tilde=%7e"
            ),
            format!(
                "http://tiers.test:{port}/url-identity/list/2/Z%C3%BCrich/c%2Fd/tilde%7e/s?q=%C3%BC&sp=m%20n&kept=p%20q&plus=r+s&slash=t%2fu&tilde=%7e"
            ),
        ],
        expected_admitted_enqueue: format!(
            "http://tiers.test:{port}/url-identity/list/3/b%C3%BCcher/e%2Ff/tilde%7e/s?q=%C3%B6&sp=u%20v&kept=w%20x&plus=y+z&slash=a%2fb&tilde=%7e"
        ),
        expected_replayed_api: vec![
            (
                format!("tiers.test:{port}"),
                "/api/url-identity/list/2/Z%C3%BCrich/c%2Fd/tilde%7e/s?q=%C3%BC&sp=m%20n&kept=p%20q&plus=r+s&slash=t%2fu&tilde=%7e&page=1".to_owned(),
            ),
            (
                format!("tiers.test:{port}"),
                "/api/url-identity/list/2/Z%C3%BCrich/c%2Fd/tilde%7e/s?q=%C3%BC&sp=m%20n&kept=p%20q&plus=r+s&slash=t%2fu&tilde=%7e&page=2".to_owned(),
            ),
            (
                format!("tiers.test:{port}"),
                "/api/url-identity/list/3/b%C3%BCcher/e%2Ff/tilde%7e/s?q=%C3%B6&sp=u%20v&kept=w%20x&plus=y+z&slash=a%2fb&tilde=%7e&page=1".to_owned(),
            ),
            (
                format!("tiers.test:{port}"),
                "/api/url-identity/list/3/b%C3%BCcher/e%2Ff/tilde%7e/s?q=%C3%B6&sp=u%20v&kept=w%20x&plus=y+z&slash=a%2fb&tilde=%7e&page=2".to_owned(),
            ),
        ],
    }
}

fn origin_api_case(
    run_id: &'static str,
    use_port80_proxy: bool,
    inputs: [&str; 3],
    admitted_authority: &str,
) -> DiscoveredApiCase {
    DiscoveredApiCase {
        run_id,
        use_port80_proxy,
        sample_input: format!("http://{}/url-identity/list/1", inputs[0]),
        replay_seed_input: format!("http://{}/url-identity/list/2", inputs[1]),
        replay_enqueue_input: format!("http://{}/url-identity/list/3", inputs[2]),
        expected_admitted_seeds: [
            format!("http://{admitted_authority}/url-identity/list/1"),
            format!("http://{admitted_authority}/url-identity/list/2"),
        ],
        expected_admitted_enqueue: format!("http://{admitted_authority}/url-identity/list/3"),
        expected_replayed_api: vec![
            (
                admitted_authority.to_owned(),
                "/api/url-identity/list/2?page=1".to_owned(),
            ),
            (
                admitted_authority.to_owned(),
                "/api/url-identity/list/2?page=2".to_owned(),
            ),
            (
                admitted_authority.to_owned(),
                "/api/url-identity/list/3?page=1".to_owned(),
            ),
            (
                admitted_authority.to_owned(),
                "/api/url-identity/list/3?page=2".to_owned(),
            ),
        ],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiscoveredApiKind {
    PercentAndDots,
    Idna,
    Ipv4,
    DefaultPort,
}

fn discovered_api_case(kind: DiscoveredApiKind, port: u16) -> DiscoveredApiCase {
    match kind {
        DiscoveredApiKind::PercentAndDots => percent_and_dots_api_case(port),
        DiscoveredApiKind::Idna => origin_api_case(
            "url-identity-api-idna",
            false,
            [
                &format!("Bücher.tiers.test:{port}"),
                &format!("bücher.tiers.test:{port}"),
                &format!("BÜCHER.tiers.test:{port}"),
            ],
            &format!("xn--bcher-kva.tiers.test:{port}"),
        ),
        DiscoveredApiKind::Ipv4 => origin_api_case(
            "url-identity-api-ipv4",
            false,
            [
                &format!("0x7f.0.0.1:{port}"),
                &format!("2130706433:{port}"),
                &format!("0x7f000001:{port}"),
            ],
            &format!("127.0.0.1:{port}"),
        ),
        DiscoveredApiKind::DefaultPort => origin_api_case(
            "url-identity-api-default-port",
            true,
            ["tiers.test:80", "tiers.test:80", "tiers.test:80"],
            "tiers.test",
        ),
    }
}

/// On the `discovered_api` tier, replayed calls preserve the admitted URL's
/// host (including IDNA and IPv4), port (explicit or default dropped), resolved
/// dot segments, and percent-encoding kept and added (ADR 0120; pitfall U07).
///
/// Covers: `story:6-211`, `operation:run.seeds`, `operation:crawl.start`, `operation:crawl_request.enqueue`
#[rstest]
#[case::percent_encoding_and_dot_segments(DiscoveredApiKind::PercentAndDots)]
#[case::idna_host(DiscoveredApiKind::Idna)]
#[case::ipv4_forms(DiscoveredApiKind::Ipv4)]
#[case::explicit_default_port(DiscoveredApiKind::DefaultPort)]
fn discovered_api_replays_at_the_admitted_url_unchanged(#[case] kind: DiscoveredApiKind) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let case = discovered_api_case(kind, proving_ground.address().port());
    let proxy = case
        .use_port80_proxy
        .then(|| Port80Proxy::start(proving_ground.address()));
    let extra = match &proxy {
        Some(proxy) => {
            json!({ "proxy": { "server": proxy.url() }, "consent": { "handling": "off" } })
        }
        None => json!({ "consent": { "handling": "off" } }),
    };
    let mut attached = engine(&env);

    let mut did_enqueue = false;
    let mut enqueue_answer = Value::Null;
    let mut replayed_urls = Vec::new();
    let report = crawl_declaring(
        &mut attached,
        case.run_id,
        &[
            json!({ "url": case.sample_input, "label": "list" }),
            json!({ "url": case.replay_seed_input, "label": "list" }),
        ],
        &json!({ "list": {} }),
        &tier_settings(
            &proving_ground,
            &json!({ "tier": "discovered_api" }),
            &extra,
        ),
        &mut |inside: &mut Inside<'_>, handle: &Value| {
            let api_urls = reload_list_and_collect_api_urls(inside, handle);
            if handle["tier"] == "discovered_api" {
                replayed_urls.extend(api_urls);
            }
            if !did_enqueue {
                did_enqueue = true;
                enqueue_answer = inside.enqueue(handle, &case.replay_enqueue_input, "list", None);
            }
            json!({ "result": {} })
        },
    );
    let seed_answers = attached.call(
        "seeds",
        "run.seeds",
        &json!({ "run_id": case.run_id }),
        &mut |_| None,
    );
    let received_docs: BTreeSet<(String, String)> =
        received_under(&proving_ground, "/url-identity/list/")
            .into_iter()
            .collect();
    let received_api = received_under(&proving_ground, "/api/url-identity/list/");
    let recorded_tiers: Vec<(Value, Value)> = tiers(&env, case.run_id)
        .into_iter()
        .map(|entry| (entry[1].clone(), entry[2].clone()))
        .collect();
    let proxy_targets = proxy.as_ref().map(Port80Proxy::targets);
    assert!(attached.finished());

    let expected_docs: BTreeSet<(String, String)> = [
        host_and_target(&case.expected_admitted_seeds[0]),
        host_and_target(&case.expected_admitted_seeds[1]),
        host_and_target(&case.expected_admitted_enqueue),
    ]
    .into_iter()
    .collect();
    let expected_replayed_urls: Vec<String> = case
        .expected_replayed_api
        .iter()
        .map(|(host, target)| format!("http://{host}{target}"))
        .collect();
    let missing_api: Vec<&(String, String)> = case
        .expected_replayed_api
        .iter()
        .filter(|expected| !received_api.contains(expected))
        .collect();
    if let Some(proxy_targets) = &proxy_targets {
        let leaked_default_port: Vec<&String> = proxy_targets
            .iter()
            .filter(|target| {
                (target.contains("/url-identity/") || target.contains("/api/url-identity/"))
                    && target.contains(":80")
            })
            .collect();
        let expected_proxy_targets: Vec<&String> = case
            .expected_admitted_seeds
            .iter()
            .chain(std::iter::once(&case.expected_admitted_enqueue))
            .chain(expected_replayed_urls.iter())
            .collect();
        let missing_proxy_targets: Vec<&&String> = expected_proxy_targets
            .iter()
            .filter(|expected| !proxy_targets.contains(*expected))
            .collect();
        assert!(
            leaked_default_port.is_empty() && missing_proxy_targets.is_empty(),
            "proxy_targets={proxy_targets:?}\nleaked_default_port={leaked_default_port:?}\nmissing_proxy_targets={missing_proxy_targets:?}"
        );
    }
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["requests"]["failed"],
            &seed_answers["result"]["seeds"],
            enqueue_answer,
            recorded_tiers,
            received_docs,
            replayed_urls,
            missing_api,
        ),
        (
            &json!("finished"),
            &json!(0),
            &json!([
                added("1", &case.expected_admitted_seeds[0]),
                added("2", &case.expected_admitted_seeds[1]),
            ]),
            added("3", &case.expected_admitted_enqueue),
            vec![
                (json!("browser"), json!("sample")),
                (json!("discovered_api"), json!("forced")),
                (json!("discovered_api"), json!("forced")),
            ],
            expected_docs,
            expected_replayed_urls,
            Vec::new(),
        ),
        "{report}\nreceived_api={received_api:?}"
    );
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeSet;
    use std::io;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use goodfetch_test_support::{
        BROWSERS_PATH_VARIABLE, ProvingGround, RECORDS_VARIABLE, TOOLS_VARIABLE, TestEnv,
        Variables, allowed_unshare, browser_cache_with_lightpanda,
    };
    use serde_json::{Value, json};

    use super::{SEED, received_under, tier_settings};
    use crate::fetch_tiers::{engine_on, tiers};
    use crate::frontier::{Inside, added, crawl_declaring};

    const CHILD: &str =
        "url_identity::linux::in_the_namespace_light_browser_drops_explicit_default_port";

    /// Raw TCP forwarder on `127.0.0.1:80` inside the user+network namespace,
    /// piping bytes verbatim to `upstream` (the Proving ground) so `light_browser`
    /// connects directly to port 80 without any `proxy.server`.
    struct RawPort80Relay {
        stop: Arc<AtomicBool>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl RawPort80Relay {
        #[expect(
            clippy::disallowed_methods,
            reason = "the test's local port-80 TCP relay runs on dedicated OS threads outside any async worker (ADR 0060)"
        )]
        fn start(upstream: SocketAddr) -> Self {
            let listener = TcpListener::bind("127.0.0.1:80").unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_loop = Arc::clone(&stop);
            let thread = thread::spawn(move || {
                while let Ok((client, _)) = listener.accept() {
                    if stop_loop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::spawn(move || {
                        let Ok(server) = TcpStream::connect(upstream) else {
                            return;
                        };
                        let Ok(mut client_read) = client.try_clone() else {
                            return;
                        };
                        let Ok(mut server_write) = server.try_clone() else {
                            return;
                        };
                        let up = thread::spawn(move || {
                            let _ = io::copy(&mut client_read, &mut server_write);
                            let _ = server_write.shutdown(std::net::Shutdown::Write);
                        });
                        let mut server_read = server;
                        let mut client_write = client;
                        let _ = io::copy(&mut server_read, &mut client_write);
                        let _ = client_write.shutdown(std::net::Shutdown::Write);
                        let _ = up.join();
                    });
                }
            });
            Self {
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for RawPort80Relay {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect("127.0.0.1:80");
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// On `light_browser` (which disallows `proxy.server`), seeds and enqueues
    /// spelled with explicit default port `:80` reach the Proving ground on
    /// port 80 inside a user+network namespace with `:80` dropped from `Host`
    /// (ADR 0120; pitfall U07).
    ///
    /// Covers: `story:6-211`, `operation:run.seeds`, `operation:crawl.start`, `operation:crawl_request.enqueue`
    #[test]
    fn light_browser_drops_explicit_default_port_on_the_wire() {
        let env = TestEnv::new();
        let cache = browser_cache_with_lightpanda(&env)
            .expect("Chrome for Testing and Lightpanda are installed");
        let unshare = allowed_unshare(&env);
        let exe = std::env::current_exe().unwrap();
        let mut command = env.process_command(unshare);
        command
            .env("PATH", "/usr/sbin:/sbin:/usr/bin:/bin")
            .env(BROWSERS_PATH_VARIABLE, &cache)
            .args([
                "-r",
                "-n",
                "--",
                "sh",
                "-c",
                "ip link set lo up && exec \"$@\"",
                "--",
            ])
            .arg(&exe)
            .args(["--exact", "--ignored", "--nocapture", CHILD]);
        let vars = Variables::from_process();
        command.envs(
            [
                TOOLS_VARIABLE,
                RECORDS_VARIABLE,
                "NEXTEST_BINARY_ID",
                "NEXTEST_TEST_NAME",
            ]
            .into_iter()
            .filter_map(|name| vars.get(name).map(|value| (name, value))),
        );
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && !stdout.contains("running 0 tests"),
            "child failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status,
        );
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the child test reads the browser cache path passed by its parent process"
    )]
    #[ignore = "run as a child by url_identity::linux::light_browser_drops_explicit_default_port_on_the_wire"]
    #[test]
    fn in_the_namespace_light_browser_drops_explicit_default_port() {
        let env = TestEnv::new();
        let cache = PathBuf::from(std::env::var(BROWSERS_PATH_VARIABLE).unwrap());
        let proving_ground = ProvingGround::start(&env, SEED).unwrap();
        let _relay = RawPort80Relay::start(proving_ground.address());
        let run_id = "url-identity-default-port-light-browser";
        let seed_input = "http://tiers.test:80/url-identity/default-port-seed";
        let seed_admitted = "http://tiers.test/url-identity/default-port-seed";
        let enqueue_input = "http://Bücher.tiers.test:80/url-identity/a/../default-port-enqueue?q=café&sp=a%20b&plus=c+d&tilde=%7e";
        let enqueue_admitted = "http://xn--bcher-kva.tiers.test/url-identity/default-port-enqueue?q=caf%C3%A9&sp=a%20b&plus=c+d&tilde=%7e";
        let mut attached = engine_on(&env, &cache);

        let mut did_enqueue = false;
        let mut enqueue_answer = Value::Null;
        let report = crawl_declaring(
            &mut attached,
            run_id,
            &[json!({ "url": seed_input, "label": "page" })],
            &json!({ "page": {} }),
            &tier_settings(
                &proving_ground,
                &json!({ "tier": "light_browser", "light_browser": true }),
                &json!({}),
            ),
            &mut |inside: &mut Inside<'_>, handle: &Value| {
                if !did_enqueue {
                    did_enqueue = true;
                    enqueue_answer = inside.enqueue(handle, enqueue_input, "page", None);
                }
                json!({ "result": {} })
            },
        );
        let seed_answers = attached.call(
            "seeds",
            "run.seeds",
            &json!({ "run_id": run_id }),
            &mut |_| None,
        );
        let received: BTreeSet<(String, String)> =
            received_under(&proving_ground, "/url-identity/")
                .into_iter()
                .collect();
        let recorded_tiers = tiers(&env, run_id);
        assert!(attached.finished());

        assert_eq!(
            (
                &report["result"]["lifecycle"],
                &report["result"]["requests"]["failed"],
                &seed_answers["result"]["seeds"],
                enqueue_answer,
                received,
                recorded_tiers
                    .iter()
                    .all(|entry| entry[1] == json!("light_browser")),
                recorded_tiers.len(),
            ),
            (
                &json!("finished"),
                &json!(0),
                &json!([added("1", seed_admitted)]),
                added("2", enqueue_admitted),
                BTreeSet::from([
                    (
                        "tiers.test".to_owned(),
                        "/url-identity/default-port-seed".to_owned(),
                    ),
                    (
                        "xn--bcher-kva.tiers.test".to_owned(),
                        "/url-identity/default-port-enqueue?q=caf%C3%A9&sp=a%20b&plus=c+d&tilde=%7e"
                            .to_owned(),
                    ),
                ]),
                true,
                2,
            ),
            "{report}\n{recorded_tiers:?}"
        );
    }
}
