//! Chromium's launch through Collie's executable (spec #577, ticket #696,
//! issue #2370), over stdio through `goodfetch-protocol`'s types, against the
//! Proving ground's own observations: what identity a Run's headless or
//! headful browser shows the site, which the comparison with a window reads
//! where a virtual display runs (`virtual_display`), the headless shell's
//! launch, with macOS's refusal of the full build with no GUI session
//! (#3224), and `network.resolve` reaching Chromium via
//! `--host-resolver-rules` with zero DNS queries against the DNS fixture. The
//! headless identity and a background page's timers are the page suite's
//! `launch` cases.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_test_support::{
    ProvingGround, TestEnv, browser_cache_with_headless_shell, chrome_headless_shell,
};
use serde_json::{Map, Value, json};

use crate::page::{browser_command_lines, opened, started_with};

/// The Proving ground's own seed for these tests.
const SEED: u64 = 696;

/// What the identity page reports, beside that it ran.
const IDENTITY_CHECKS: [&str; 11] = [
    "user_agent",
    "brands",
    "full_version_list",
    "platform",
    "platform_version",
    "architecture",
    "bitness",
    "mobile",
    "model",
    "wow64",
    "form_factors",
];

/// How long a page's script may take to report.
const REPORTS_DEADLINE: Duration = Duration::from_secs(20);

/// The command lines of the browsers the test's engine launched, not of
/// their helper processes, which Chromium starts with a `--type`.
fn launched(env: &TestEnv) -> Vec<String> {
    browser_command_lines(env)
        .into_iter()
        .filter(|line| !line.contains("--type="))
        .collect()
}

/// The reports the Proving ground received from scripts of the page at
/// `path`, in order, as `(check, observed)`.
fn reports(proving_ground: &ProvingGround, path: &str) -> Vec<(String, String)> {
    proving_ground.observations().unwrap()["reports"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|report| report["page"] == path)
        .map(|report| {
            (
                report["check"].as_str().unwrap().to_owned(),
                report["observed"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// The reports of the page at `path` once `done` holds of them, or at the
/// deadline.
#[expect(
    clippy::disallowed_methods,
    reason = "the test polls the Proving ground on its own thread, never an async worker"
)]
fn reports_once(
    proving_ground: &ProvingGround,
    path: &str,
    done: impl Fn(&[(String, String)]) -> bool,
) -> Vec<(String, String)> {
    let started = Instant::now();
    loop {
        let seen = reports(proving_ground, path);
        if done(&seen) || started.elapsed() > REPORTS_DEADLINE {
            return seen;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A Run under `browser.headless_shell: true` launches the pinned
/// release's headless shell, not the full build, and its page loads with
/// the full Chromium build's reduced user agent and client hints (never
/// `HeadlessChrome`): the build that starts where the full build's headless
/// mode cannot, as on macOS with no GUI session (#3224, #3297).
///
/// Covers: setting:browser.headless_shell
#[test]
fn a_run_under_the_headless_shell_setting_launches_the_headless_shell() {
    let env = TestEnv::new();
    let cache = browser_cache_with_headless_shell(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut settings = Map::new();
    settings.insert("browser".to_owned(), json!({ "headless_shell": true }));
    let mut engine = started_with(&env, &cache, &proving_ground, "shell", &settings, |_| {});

    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "shell" })));
    let went = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("access.localhost", "/identity") }),
    );
    let languages_eval = engine.ask(
        4,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => ({ languages: Array.from(navigator.languages), locales: Array.from(navigator.languages).map((tag) => new Intl.Locale(tag).toString()) })",
        }),
    );
    let browsers = launched(&env);
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "shell" }));
    let _ = engine.finish();

    let shell = chrome_headless_shell(&cache).display().to_string();
    let received = proving_ground.received_requests().unwrap();
    let headers_named = |target: &str| -> BTreeSet<String> {
        received
            .every()
            .filter(|request| request.host.starts_with("access.localhost"))
            .flat_map(|request| request.headers.clone())
            .filter(|(name, _)| name.eq_ignore_ascii_case(target))
            .map(|(_, value)| value)
            .collect()
    };
    let user_agents = headers_named("user-agent");
    let sec_ch_ua = headers_named("sec-ch-ua");
    let accept_languages = headers_named("accept-language");
    let nav_languages: Vec<&str> = languages_eval["result"]["value"]["languages"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let intl_locales: Vec<&str> = languages_eval["result"]["value"]["locales"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        (
            went["result"]["response"]["status"].clone(),
            browsers.len(),
            browsers.iter().all(|line| line.starts_with(&shell)),
            !user_agents.is_empty()
                && user_agents
                    .iter()
                    .all(|agent| agent.contains("Chrome/") && !agent.contains("HeadlessChrome")),
            !sec_ch_ua.is_empty()
                && sec_ch_ua
                    .iter()
                    .all(|brands| brands.contains("\"Chromium\"")
                        && !brands.contains("HeadlessChrome")),
            !accept_languages.is_empty()
                && accept_languages.iter().all(|value| value.contains("en-US")
                    && value.contains("en")
                    && !value.contains(";q=")),
            !nav_languages.is_empty()
                && nav_languages.contains(&"en-US")
                && nav_languages.contains(&"en")
                && nav_languages.iter().all(|tag| !tag.contains(';'))
                && intl_locales.len() == nav_languages.len(),
        ),
        (json!(200), 1, true, true, true, true, true),
        "{went}\n{languages_eval}\n{browsers:#?}\nua={user_agents:?}\nsec-ch-ua={sec_ch_ua:?}\naccept-language={accept_languages:?}"
    );
}

/// A Run under `browser.headless_shell: true` turns a PDF navigation into a
/// download without writing to disk: `page.goto` answers `{ "response": null }`,
/// emits `page.download` with `suggested_filename: "report.pdf"`, and leaves
/// the page on its prior document (#3298).
///
/// Covers: setting:browser.headless_shell, event:page.download
#[test]
fn a_run_under_the_headless_shell_emits_page_download_for_a_pdf_navigation() {
    let env = TestEnv::new();
    let cache = browser_cache_with_headless_shell(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut settings = Map::new();
    settings.insert("browser".to_owned(), json!({ "headless_shell": true }));
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "shell-pdf",
        &settings,
        |_| {},
    );

    engine.send(
        &json!({ "jsonrpc": "2.0", "id": "events", "method": "events.subscribe", "params": {} }),
    );
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "events", "credits": 64 },
    }));

    let mut downloads = Vec::new();
    let mut ask = |id: u64, method: &str, params: &Value| -> Value {
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        loop {
            let message = engine.next().expect("engine responds before exit");
            if message.get("method").and_then(Value::as_str) == Some("$/events") {
                if let Some(events) = message["params"]["events"].as_array() {
                    for event in events {
                        if event["event"] == "page.download" {
                            downloads.push(event["data"].clone());
                        }
                    }
                }
                continue;
            }
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
        }
    };

    let page = opened(&ask(2, "run.new_page", &json!({ "run_id": "shell-pdf" })));
    let document = proving_ground.url("access.localhost", "/identity");
    let pdf_url = proving_ground.url("files.test", "/files/report.pdf");
    let first = ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": document }),
    );
    assert_eq!(first["result"]["response"]["status"], json!(200), "{first}");

    let goto_pdf = ask(
        4,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": pdf_url }),
    );
    assert_eq!(
        goto_pdf.get("result"),
        Some(&json!({ "response": null })),
        "{goto_pdf}"
    );

    let reloaded = ask(5, "page.reload", &json!({ "page_id": page.page_id }));
    assert_eq!(
        (
            reloaded["result"]["response"]["status"].clone(),
            reloaded["result"]["response"]["url"].clone(),
        ),
        (json!(200), json!(document)),
        "{reloaded}"
    );

    let _ = ask(6, "run.finish", &json!({ "run_id": "shell-pdf" }));
    let (rest, _) = engine.finish();
    for message in rest {
        if message.get("method").and_then(Value::as_str) == Some("$/events")
            && let Some(events) = message["params"]["events"].as_array()
        {
            for event in events {
                if event["event"] == "page.download" {
                    downloads.push(event["data"].clone());
                }
            }
        }
    }

    assert_eq!(
        downloads,
        vec![json!({
            "page_id": page.page_id,
            "url": pdf_url,
            "suggested_filename": "report.pdf",
        })],
        "{downloads:#?}"
    );
}

/// On macOS with no GUI session, as in the Release suite's macOS cells,
/// whose runner starts in the Background session, a Run that turns the
/// headless shell off fails its first page at once with
/// `browser_needs_gui_session`, whose fix names the shell, and launches no
/// browser (#3224). Elsewhere the full build starts, so the test exists on
/// macOS alone and skips there in a GUI session.
///
/// Covers: error:browser_needs_gui_session
#[cfg(target_os = "macos")]
#[test]
fn with_no_gui_session_on_macos_the_full_build_headless_needs_a_gui_session() {
    if !goodfetch_test_support::Variables::from_process().no_gui_session() {
        #[expect(
            clippy::print_stderr,
            reason = "a skipped test says why in its own output, which the test harness keeps"
        )]
        {
            eprintln!("skipped: only macOS with no GUI session refuses the full build headless");
        }
        return;
    }
    let env = TestEnv::new();
    let cache = goodfetch_test_support::browser_cache(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut settings = Map::new();
    settings.insert("browser".to_owned(), json!({ "headless_shell": false }));
    let mut engine = started_with(&env, &cache, &proving_ground, "full", &settings, |_| {});

    let refused = engine.ask(2, "run.new_page", &json!({ "run_id": "full" }));
    let browsers = launched(&env);
    let _ = engine.ask(3, "run.finish", &json!({ "run_id": "full" }));
    let _ = engine.finish();

    assert_eq!(
        (
            refused["error"]["data"]["code"].clone(),
            refused["error"]["data"]["fix"].clone(),
            browsers.len(),
        ),
        (
            json!("browser_needs_gui_session"),
            json!("set `browser.headless_shell: true`"),
            0
        ),
        "{refused}"
    );
}

/// What a site sees of a browser: the user agents and client hints its
/// requests carried, and what its page's script read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    /// The `User-Agent` and `Sec-CH-UA*` headers of every request to the
    /// identity page's host, by name, each with the values it took.
    pub(crate) headers: BTreeMap<String, BTreeSet<String>>,
    /// What the identity page's script reported, by check.
    pub(crate) read: BTreeMap<String, String>,
    /// Whether the browser's command line holds `--headless`.
    pub(crate) headless_flag: bool,
}

/// The identity a Run of Collie's executable shows the Proving ground's
/// identity page, its `browser` settings `browser`, its engine's command
/// changed by `change`.
pub(crate) fn identity_seen(
    env: &TestEnv,
    cache: &Path,
    browser: &Value,
    change: impl FnOnce(&mut std::process::Command),
) -> Identity {
    let proving_ground = ProvingGround::start(env, SEED).unwrap();
    let mut settings = Map::new();
    settings.insert("browser".to_owned(), browser.clone());
    let mut engine = started_with(env, cache, &proving_ground, "identity", &settings, change);
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "identity" })));
    let went = engine.ask(3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": proving_ground.url("access.localhost", "/identity") }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    let reported = reports_once(&proving_ground, "/identity", |seen| {
        IDENTITY_CHECKS
            .iter()
            .all(|check| seen.iter().any(|(reported, _)| reported == check))
    });
    let browsers = launched(env);
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "identity" }));
    let _ = engine.finish();

    let mut headers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for request in proving_ground
        .received_requests()
        .unwrap()
        .every()
        .filter(|request| request.host.starts_with("access.localhost"))
    {
        for (name, value) in &request.headers {
            let name = name.to_ascii_lowercase();
            if name == "user-agent" || name.starts_with("sec-ch-ua") {
                headers.entry(name).or_default().insert(value.clone());
            }
        }
    }
    Identity {
        headers,
        read: reported
            .into_iter()
            .filter(|(check, _)| IDENTITY_CHECKS.contains(&check.as_str()))
            .collect(),
        headless_flag: !browsers.is_empty()
            && browsers.iter().all(|line| line.contains("--headless")),
    }
}

/// A page of a Run whose `network.resolve` maps a Proving ground host to
/// loopback loads that host, and the Proving ground's `dns_queries` record
/// holds no query for it, while a host the mapping leaves out is queried
/// (positive control) — both with the default egress relay and directly on
/// Chromium (`security.raw_cdp_egress_proxy: false`, where Chromium resolves
/// through `--host-resolver-rules` alone) (issue #2370, ADR 0067).
///
/// Runs on Linux in a `DnsNamespace` pointed at the Proving ground's DNS
/// fixture.
///
/// Covers: story:5-56, setting:network.resolve
#[cfg(target_os = "linux")]
#[test]
fn resolve_mapped_host_reaches_chromium_with_no_dns_query() {
    resolve_dns::run();
}

#[cfg(target_os = "linux")]
mod resolve_dns {
    use std::net::Ipv4Addr;

    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::Surface;
    use goodfetch_test_client::{Attached, Hello};
    use goodfetch_test_support::{
        BROWSERS_PATH_VARIABLE, DnsNamespace, ProvingGround, TestEnv, browser_cache,
    };
    use serde_json::{Value, json};

    use super::SEED;
    use crate::COLLIE;
    use crate::navigation_egress::PublicStandIn;
    use crate::page::{BROWSER_DEADLINE, opened};

    const CHILD: &str = "launch::resolve_dns::in_the_namespace_resolve_mapped_host_reaches_chromium_with_no_dns_query";

    /// Proving ground hosts used in the default (relayed) Run.
    const MAPPED_RELAYED_HOST: &str = "1.catalog.test";
    const UNMAPPED_RELAYED_HOST: &str = "2.catalog.test";

    /// Proving ground hosts used in the direct Chromium Run
    /// (`security.raw_cdp_egress_proxy: false`).
    const MAPPED_DIRECT_HOST: &str = "3.catalog.test";
    const UNMAPPED_DIRECT_HOST: &str = "launch.test";

    pub(super) fn run() {
        let env = TestEnv::new();
        let cache = browser_cache(&env).unwrap();
        let env = env.with_variable(BROWSERS_PATH_VARIABLE, cache.to_str().unwrap());
        let proving_ground = ProvingGround::start(&env, SEED).unwrap();
        for host in [
            MAPPED_RELAYED_HOST,
            UNMAPPED_RELAYED_HOST,
            MAPPED_DIRECT_HOST,
            UNMAPPED_DIRECT_HOST,
        ] {
            assert!(
                proving_ground.description().resolve.contains_key(host),
                "expected Proving ground host {host:?} in description.resolve"
            );
        }
        let fixture = proving_ground.description().fixtures.dns.parse().unwrap();
        let namespace = DnsNamespace::enter(&env, fixture).unwrap();

        let output = namespace
            .output(
                &env,
                std::env::current_exe().unwrap(),
                [CHILD, "--exact", "--include-ignored"],
            )
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );

        let observations = proving_ground.observations().unwrap();
        let mapped_relayed = ProvingGround::dns_query_sources(&observations, MAPPED_RELAYED_HOST);
        let unmapped_relayed =
            ProvingGround::dns_query_sources(&observations, UNMAPPED_RELAYED_HOST);
        let mapped_direct = ProvingGround::dns_query_sources(&observations, MAPPED_DIRECT_HOST);
        let unmapped_direct = ProvingGround::dns_query_sources(&observations, UNMAPPED_DIRECT_HOST);

        assert_eq!(
            (
                mapped_relayed.is_empty(),
                unmapped_relayed.is_empty(),
                mapped_direct.is_empty(),
                unmapped_direct.is_empty(),
            ),
            (true, false, true, false),
            "expected no DNS queries for resolve-mapped hosts and at least one for unmapped hosts:\n\
             mapped_relayed={mapped_relayed:?}\n\
             unmapped_relayed={unmapped_relayed:?}\n\
             mapped_direct={mapped_direct:?}\n\
             unmapped_direct={unmapped_direct:?}\n\
             all_dns_queries={}",
            observations["dns_queries"]
        );
    }

    fn navigate_pair(
        engine: &mut Attached,
        next_id: &mut i64,
        run_id: &str,
        settings: &Value,
        mapped_host: &str,
        unmapped_host: &str,
        port: u16,
    ) {
        let mut ask = |method: &str, params: &Value| {
            *next_id += 1;
            engine.ask(*next_id, method, params)
        };
        let started = ask(
            "run.start",
            &json!({ "run_id": run_id, "settings": settings }),
        );
        assert!(started.get("result").is_some(), "{run_id}: {started}");
        let page = opened(&ask("run.new_page", &json!({ "run_id": run_id })))
            .page_id
            .0;

        let mapped = ask(
            "page.goto",
            &json!({ "page_id": page, "url": format!("http://{mapped_host}:{port}/mapped") }),
        );
        assert_eq!(
            mapped["result"]["response"]["status"],
            json!(200),
            "{run_id}: mapped host {mapped_host} failed to load: {mapped}"
        );

        let unmapped = ask(
            "page.goto",
            &json!({ "page_id": page, "url": format!("http://{unmapped_host}:{port}/unmapped") }),
        );
        assert_eq!(
            unmapped["result"]["response"]["status"],
            json!(200),
            "{run_id}: unmapped host {unmapped_host} failed to load: {unmapped}"
        );

        let _ = ask("run.finish", &json!({ "run_id": run_id }));
    }

    #[ignore = "run as a child by launch::resolve_mapped_host_reaches_chromium_with_no_dns_query"]
    #[test]
    fn in_the_namespace_resolve_mapped_host_reaches_chromium_with_no_dns_query() {
        let env = TestEnv::new();
        #[expect(
            clippy::disallowed_methods,
            reason = "the child test reads the browser cache path its parent passed in the namespace environment"
        )]
        let cache = std::path::PathBuf::from(std::env::var(BROWSERS_PATH_VARIABLE).unwrap());
        let site = PublicStandIn::start(Ipv4Addr::LOCALHOST);

        let mut engine = Attached::start_with(&env, COLLIE, BROWSER_DEADLINE, |command| {
            command.env(BROWSERS_PATH_VARIABLE, &cache);
        });
        engine.send(
            &Hello::needing(Product::Collie)
                .surface(Surface::SdkPython)
                .message(),
        );
        let _ = engine.next();
        let mut next_id = 0;

        navigate_pair(
            &mut engine,
            &mut next_id,
            "resolve-relayed",
            &json!({
                "network": {
                    "resolve": {
                        MAPPED_RELAYED_HOST: ["127.0.0.1"],
                    },
                },
                "egress": {
                    "allowed_domains": [MAPPED_RELAYED_HOST, UNMAPPED_RELAYED_HOST],
                    "private_ranges": ["127.0.0.1"],
                },
            }),
            MAPPED_RELAYED_HOST,
            UNMAPPED_RELAYED_HOST,
            site.port,
        );

        navigate_pair(
            &mut engine,
            &mut next_id,
            "resolve-direct",
            &json!({
                "security": {
                    "raw_cdp_egress_proxy": false,
                },
                "network": {
                    "resolve": {
                        MAPPED_DIRECT_HOST: ["127.0.0.1"],
                    },
                },
                "egress": {
                    "allowed_domains": [MAPPED_DIRECT_HOST, UNMAPPED_DIRECT_HOST],
                    "private_ranges": ["127.0.0.1"],
                },
            }),
            MAPPED_DIRECT_HOST,
            UNMAPPED_DIRECT_HOST,
            site.port,
        );

        let _ = engine.finish();
        assert!(
            site.connections() >= 4,
            "expected at least 4 connections to loopback site, got {}",
            site.connections()
        );
    }
}
