//! Tests that need the extra loopback addresses `127.0.0.2` to `127.0.0.9`
//! (TESTING.md, Storage, network and OS services): a host without them skips
//! this module.
//!
//! A crawl's local addresses on Foxhound's executable over stdio, against
//! the Proving ground (spec #565's stories 108 and 109; ADR 0044): every
//! request of a crawl on the `http` tier reaches the site from one of
//! `egress.local_addresses`, each Session from its own; a Session a block
//! retired is replaced by one outside every `/30` block blocked on its
//! domain, and, with every block blocked, by one within a block, which the
//! Run report warns of. A Run that sets a proxy reaches the site only
//! through it, from every Session, the replacement after a block included
//! (#1640), which leaves from another exit (#682), and a replacement serving its domain on the browser tier binds
//! its relay to the pool's address too.
//! Until the engine detects blocks itself (area 5), the test's handler
//! names the Block cause of the pages it is told to.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use goodfetch_test_support::ObservedRequest;
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, BrowserCacheError, ProvingGround, ReceivedRequests, TestEnv,
    browser_cache,
};
use serde_json::{Value, json};

use crate::attached_with;
use crate::frontier::{Inside, crawl_declaring, crawl_with};

/// The Proving ground's seed.
const SEED: u64 = 682;

/// The variable the engine's environment holds the proxies' password in.
const PASSWORD_VARIABLE: &str = "PROVING_GROUND_PROXY_PASSWORD";

/// The settings of a crawl on the `http` tier sending from `addresses`,
/// spread over `/30` blocks.
fn settings(proving_ground: &ProvingGround, addresses: &[&str]) -> Value {
    json!({
        "fetch": { "tier": "http" },
        "network": { "resolve": { "access.test": [proving_ground.address().ip().to_string()] } },
        "egress": {
            "private_ranges": ["access.test"],
            "local_addresses": addresses,
            "rotation_block": { "ipv4": 30 },
        },
    })
}

/// The source address of the connection each request `chosen` keeps came
/// on, in arrival order. Every request, robots.txt's included: the tests
/// claim where it leaves from, and read the observations once the crawl
/// finished, so after its robots.txt reading, which its pages waited on.
fn sources(observations: &Value, chosen: impl Fn(&ObservedRequest) -> bool) -> Vec<IpAddr> {
    let connections = observations["connections"].as_array().unwrap();
    ReceivedRequests::of(observations)
        .every()
        .filter(|request| chosen(request))
        .map(|request| {
            let connection = connections
                .iter()
                .find(|connection| connection["id"] == request.connection)
                .unwrap_or_else(|| panic!("no connection for {request:?}"));
            connection["source"]
                .as_str()
                .unwrap()
                .parse::<SocketAddr>()
                .unwrap()
                .ip()
        })
        .collect()
}

/// The source address of the connection each request for the target
/// `target` came on, in arrival order.
fn sources_of(observations: &Value, target: &str) -> Vec<IpAddr> {
    sources(observations, |request| request.target == target)
}

/// Every source address a request to the crawled site came from: the
/// test's own reading of the observations, from `127.0.0.1`, is no
/// request to it.
fn every_source(observations: &Value) -> BTreeSet<IpAddr> {
    sources(observations, |request| {
        request.host.starts_with("access.test")
    })
    .into_iter()
    .collect()
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

/// A handler's answer: the Error code `blocked` with `ip_block` for a page
/// whose path is in `blocked`, else a Record naming the page.
fn answer(inside: &mut Inside<'_>, params: &Value, blocked: &[&str]) -> Value {
    let url = params["crawl_request"]["url"].as_str().unwrap();
    if blocked.iter().any(|path| url.ends_with(path)) {
        json!({ "error": {
            "code": -32003,
            "message": "the page failed",
            "data": { "code": "blocked", "retryable": false, "cause": "ip_block" },
        } })
    } else {
        inside.push(params, "pages", json!({ "url": url }));
        json!({ "result": {} })
    }
}

/// Without a block, each Session sends from the next address in turn
/// across the blocks, robots.txt from the first, and nothing reaches the
/// site from another address. Growth is `eager`, so each page, drawn while
/// no other is in flight, opens a Session of its own.
///
/// Covers: `story:4-108`, `row:SA-25`, `story:4-44`, `story:4-47`
#[test]
fn a_crawl_reaches_the_site_from_its_sessions_local_addresses() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let pages = ["/consistency/1", "/consistency/2", "/version"];
    let seeds: Vec<Value> = pages
        .iter()
        .map(|path| json!({ "url": proving_ground.url("access.test", path), "label": "page" }))
        .collect();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let mut settings = settings(&proving_ground, &["127.0.0.2", "127.0.0.4"]);
    settings["session"] = json!({ "pool": { "growth": "eager" } });

    let report = crawl_with(
        &mut engine,
        "spread",
        &seeds,
        &settings,
        &mut |inside, handle| answer(inside, handle, &[]),
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    assert_eq!(
        (
            report["result"]["lifecycle"].clone(),
            sources_of(&observations, "/robots.txt"),
            pages.map(|page| sources_of(&observations, page)),
            every_source(&observations),
        ),
        (
            json!("finished"),
            vec![ip("127.0.0.2")],
            [
                vec![ip("127.0.0.2")],
                vec![ip("127.0.0.4")],
                vec![ip("127.0.0.2")],
            ],
            BTreeSet::from([ip("127.0.0.2"), ip("127.0.0.4")]),
        ),
        "{report}"
    );
}

/// A block retires its Session, and the next Session opened on the domain
/// skips the address in the blocked `/30` that round robin would give it;
/// with every block blocked, the replacement rotates within one, and the
/// Run report warns of it, naming the Session.
///
/// Covers: `story:4-109`
#[test]
fn a_replacement_after_a_block_reaches_the_site_from_an_unblocked_block() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let seeds = |pages: &[&str]| -> Vec<Value> {
        pages
            .iter()
            .map(|path| json!({ "url": proving_ground.url("access.test", path), "label": "page" }))
            .collect()
    };
    let mut engine = crate::site::engine_on(&env, &proving_ground);

    let outside = crawl_with(
        &mut engine,
        "outside",
        &seeds(&["/consistency/1", "/consistency/2", "/version"]),
        &settings(&proving_ground, &["127.0.0.2", "127.0.0.3", "127.0.0.4"]),
        &mut |inside, handle| answer(inside, handle, &["/consistency/1"]),
    );
    let first = proving_ground.observations().unwrap();
    let within = crawl_with(
        &mut engine,
        "within",
        &seeds(&["/probe", "/cdp-probe", "/identity"]),
        &settings(&proving_ground, &["127.0.0.5", "127.0.0.8"]),
        &mut |inside, handle| answer(inside, handle, &["/probe", "/cdp-probe"]),
    );
    let second = proving_ground.observations().unwrap();
    assert!(engine.finished());

    let warnings: Vec<Value> = within["result"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|warning| warning["code"] == "local_address_rotated_within_block")
        .map(|warning| warning["sessions"].clone())
        .collect();
    assert_eq!(
        (
            ["/consistency/1", "/consistency/2", "/version"].map(|page| sources_of(&first, page)),
            outside["result"]["warnings"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|warning| warning["code"] == "local_address_rotated_within_block"),
            ["/probe", "/cdp-probe", "/identity"].map(|page| sources_of(&second, page)),
            warnings,
        ),
        (
            [
                vec![ip("127.0.0.2")],
                vec![ip("127.0.0.4")],
                vec![ip("127.0.0.4")],
            ],
            false,
            [
                vec![ip("127.0.0.5")],
                vec![ip("127.0.0.8")],
                vec![ip("127.0.0.5")],
            ],
            vec![json!(["session-3"])],
        ),
        "{within}"
    );
}

/// A Run that sets a Proxy provider has its `http` tier leave through it
/// from every Session's local address, the replacement after a block
/// included: the site sees only the proxy's own address, never one of the
/// Run's `egress.local_addresses`, and the proxy relayed every page and
/// robots.txt (#1640). The replacement holds a sticky session of its own,
/// so it leaves from another exit than the Session the block retired
/// (#682).
///
/// Covers: `story:4-109`, `setting:proxy.provider`
#[test]
fn a_run_that_sets_a_proxy_reaches_the_site_only_through_it_a_replacement_from_another_exit() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let fixtures = proving_ground.description().fixtures;
    env.user_configuration(&format!(
        "[settings.proxy.providers.oxylabs]\nusername = \"{}\"\npassword = \"env:{PASSWORD_VARIABLE}\"\nendpoint = \"http://{}\"\n",
        fixtures.proxy_credentials.username, fixtures.proxies["residential"],
    ));
    let pages = ["/consistency/1", "/consistency/2", "/version"];
    let seeds: Vec<Value> = pages
        .iter()
        .map(|path| json!({ "url": proving_ground.url("access.test", path), "label": "page" }))
        .collect();
    let mut settings = settings(&proving_ground, &["127.0.0.2", "127.0.0.3", "127.0.0.4"]);
    settings["proxy"] = json!({ "provider": "oxylabs" });
    let mut engine = attached_with(&env, None, |command| {
        command.env(PASSWORD_VARIABLE, &fixtures.proxy_credentials.password);
    })
    .settings_by_default(&crate::fetch_tiers::settings(
        &proving_ground,
        &json!({ "fetch": { "tier": "http" } }),
    ));

    let report = crawl_with(
        &mut engine,
        "proxied",
        &seeds,
        &settings,
        &mut |inside, handle| answer(inside, handle, &["/consistency/1"]),
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    // Each relayed target's sticky session and exit.
    let relays: Vec<(&str, (Option<&str>, &str))> = observations["relays"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relay| relay["outcome"] == "relayed" && relay["proxy"] == "residential")
        .filter_map(|relay| {
            let path = goodfetch_test_support::path_of(relay["target"].as_str()?)?;
            Some((
                path,
                (relay["sticky"]["session"].as_str(), relay["exit"].as_str()?),
            ))
        })
        .collect();
    let left_from = |page: &str| -> BTreeSet<(Option<&str>, &str)> {
        relays
            .iter()
            .filter(|(path, _)| *path == page)
            .map(|(_, left)| *left)
            .collect()
    };
    // The first Session read robots.txt before `/consistency/1`, which the
    // block retired it on; under ADR 0128 (`4f0377e5f0`) `/consistency/1` is
    // re-admitted on a replacement Session with a fresh sticky exit (also
    // blocked, spending the single-kind rotation budget and exhausting the
    // two `/30` local-address blocks), and `/consistency/2` and `/version`
    // each leave through the proxy on fresh sticky Sessions. The Proving
    // ground's `residential` proxy binds its three sticky exits to
    // `127.0.0.6..=127.0.0.8`, disjoint from `egress.local_addresses`
    // (`127.0.0.2..=127.0.0.4`).
    let left = pages.map(left_from);
    let robots_txt = left_from("/robots.txt");
    let stickies: BTreeSet<Option<&str>> =
        left.iter().flatten().map(|(sticky, _)| *sticky).collect();
    let exits: BTreeSet<&str> = left.iter().flatten().map(|(_, exit)| *exit).collect();
    let blocked_page_exits: BTreeSet<&str> = left[0].iter().map(|(_, exit)| *exit).collect();
    let site_sources = every_source(&observations);
    let local_addresses = BTreeSet::from([ip("127.0.0.2"), ip("127.0.0.3"), ip("127.0.0.4")]);
    let site_requests = sources(&observations, |request| {
        request.host.starts_with("access.test")
    })
    .len();
    assert_eq!(
        (
            site_sources.is_disjoint(&local_addresses),
            site_sources,
            site_requests,
            left.each_ref().map(BTreeSet::len),
            robots_txt.len() == 1 && robots_txt.is_subset(&left[0]),
            blocked_page_exits.len(),
            stickies.len(),
            stickies.contains(&None),
            exits.len(),
        ),
        (
            true,
            BTreeSet::from([ip("127.0.0.6"), ip("127.0.0.7"), ip("127.0.0.8")]),
            relays.len(),
            [2, 1, 1],
            true,
            2,
            4,
            false,
            3,
        ),
        "{report}\n{relays:?}"
    );
}

/// A replacement that serves its domain on the browser tier, after a block
/// its Session met on the `http` tier, binds its browser's relay to the
/// address the pool gave it, outside the blocked `/30`, not to the one its
/// browser context's own count would draw (ADR 0044; #682).
///
/// Covers: `story:4-109`
#[test]
fn a_replacement_on_the_browser_tier_reaches_the_site_from_the_pools_unblocked_address() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    let seeds = [
        json!({ "url": proving_ground.url("access.test", "/consistency/1"), "label": "http" }),
        json!({ "url": proving_ground.url("access.test", "/corpus/article?n=1"), "label": "browser" }),
    ];
    let mut settings = settings(&proving_ground, &["127.0.0.2", "127.0.0.5"]);
    // Skip ADR 0048's forced-tier browser consent probe (issue 1638) so the
    // forced `http` seed draws only its own HTTP Session from the pool.
    settings["consent"] = json!({ "handling": "off" });
    settings["fetch"] = json!({});
    settings["session"] = json!({ "pool": { "max_size": 1 } });

    let report = crawl_declaring(
        &mut engine,
        "browser-replacement",
        &seeds,
        &json!({
            "http": { "settings": { "fetch": { "tier": "http" } } },
            "browser": { "settings": { "fetch": { "tier": "browser" } } },
        }),
        &settings,
        &mut |inside, handle| answer(inside, handle, &["/consistency/1"]),
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            ["/consistency/1", "/corpus/article?n=1"].map(|page| sources_of(&observations, page)),
        ),
        (
            &json!("finished"),
            [vec![ip("127.0.0.2")], vec![ip("127.0.0.5")]],
        ),
        "{report}"
    );
}

/// Over a crawl whose blocks retire several Sessions across distinct local
/// sources, the HTTP tier drops each closed Session's local-source transport
/// and never holds more transports than open Sessions (#2369).
///
/// Covers: `story:4-108`, `story:4-109`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "sync test reads the engine's trace log after the crawl ended"
)]
fn a_crawl_whose_blocks_retire_sessions_drops_closed_local_transports_and_bounds_kept_count() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let pages = [
        "/consistency/1",
        "/consistency/2",
        "/version",
        "/probe",
        "/cdp-probe",
    ];
    let seeds: Vec<Value> = pages
        .iter()
        .map(|path| json!({ "url": proving_ground.url("access.test", path), "label": "page" }))
        .collect();
    let mut settings = settings(&proving_ground, &["127.0.0.2", "127.0.0.4", "127.0.0.8"]);
    settings["session"] = json!({ "pool": { "max_size": 1 } });

    let report = crawl_with(
        &mut engine,
        "retire-transports",
        &seeds,
        &settings,
        &mut |inside, handle| {
            answer(
                inside,
                handle,
                &["/consistency/1", "/consistency/2", "/version", "/probe"],
            )
        },
    );
    assert!(engine.finished());

    let events: Vec<(String, u64, u64)> = std::fs::read_dir(env.home().join("logs"))
        .unwrap()
        .flat_map(|file| {
            std::fs::read_to_string(file.unwrap().path())
                .unwrap()
                .lines()
                .filter_map(|line| {
                    let parsed: Value = serde_json::from_str(line).ok()?;
                    if parsed["target"].as_str()? != "goodfetch::session_transports" {
                        return None;
                    }
                    let fields = &parsed["fields"];
                    Some((
                        fields["action"].as_str()?.to_owned(),
                        fields["kept"].as_u64()?,
                        fields["open_sessions"].as_u64()?,
                    ))
                })
                .collect::<Vec<_>>()
        })
        .collect();

    let built = events
        .iter()
        .filter(|(action, _, _)| action == "built")
        .count();
    let dropped = events
        .iter()
        .filter(|(action, _, _)| action == "dropped")
        .count();
    let bounded = events
        .iter()
        .all(|(_, kept, open)| kept <= open && *kept <= 1);
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            built >= 3,
            dropped >= 2,
            bounded
        ),
        (&json!("finished"), true, true, true),
        "events={events:?}\nreport={report}"
    );
}

/// A crawl on the `light_browser` tier with `egress.local_addresses` set sends
/// every upstream connection of the bridge from that address (issue 1657).
///
/// Covers: `story:5-108`, `story:5-120`, `setting:egress.local_addresses`, `setting:fetch.tier`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "sync test setup removes Chrome from the test's cache so forced light_browser runs directly"
)]
fn a_light_browser_crawl_sends_every_bridge_connection_from_the_sessions_local_address() {
    let env = TestEnv::new();
    let cache = match goodfetch_test_support::browser_cache_with_lightpanda(&env) {
        Ok(cache) => cache,
        Err(BrowserCacheError::NoBuild) => {
            // Platforms with no Lightpanda build (Windows, musl) refuse a
            // forced `light_browser` crawl at start with `capability_unavailable`.
            let proving_ground = ProvingGround::start(&env, SEED).unwrap();
            let mut engine = crate::attached(&env);
            let host = "tiers.test";
            let reply = engine.call(
                "start",
                "crawl.start",
                &json!({
                    "run_id": "light-local-address",
                    "labels": { "page": {} },
                    "seeds": [{
                        "url": proving_ground.url(host, "/tiers/scripted"),
                        "label": "page",
                    }],
                    "settings": {
                        "fetch": { "tier": "light_browser", "light_browser": true },
                        "site_preferences": { "respect_robots_txt": false },
                        "network": { "resolve": { host: [proving_ground.address().ip().to_string()] } },
                        "egress": {
                            "private_ranges": [host],
                            "local_addresses": ["127.0.0.2"],
                        },
                    },
                }),
                &mut |_| None,
            );
            assert!(engine.finished());
            assert_eq!(
                (
                    &reply["error"]["data"]["code"],
                    &reply["error"]["data"]["kind"],
                ),
                (&json!("capability_unavailable"), &json!("light_browser")),
                "{reply}"
            );
            return;
        }
        Err(other) => {
            panic!(
                "Playwright's Chrome for Testing and the tests' Lightpanda are installed: {other}"
            )
        }
    };
    for entry in std::fs::read_dir(cache.join("browser")).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().and_then(|name| name.to_str()) != Some("lightpanda") {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = attached_with(&env, None, |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    let host = "tiers.test";
    let settings = json!({
        "fetch": { "tier": "light_browser", "light_browser": true },
        "site_preferences": { "respect_robots_txt": false },
        "network": { "resolve": { host: [proving_ground.address().ip().to_string()] } },
        "egress": {
            "private_ranges": [host],
            "local_addresses": ["127.0.0.2"],
        },
    });
    let seeds = [json!({
        "url": proving_ground.url(host, "/tiers/scripted"),
        "label": "page",
    })];

    let finished = crawl_with(
        &mut engine,
        "light-local-address",
        &seeds,
        &settings,
        &mut |inside, handle| {
            inside.push(handle, "pages", json!({ "ok": true }));
            json!({ "result": {} })
        },
    );
    let observations = proving_ground.observations().unwrap();
    assert!(engine.finished());

    let seen: Vec<IpAddr> = sources(&observations, |request| request.host.starts_with(host));
    assert!(
        !seen.is_empty(),
        "expected bridge connections to {host}, got none"
    );
    assert_eq!(
        (
            &finished["result"]["lifecycle"],
            seen.iter().copied().collect::<BTreeSet<_>>()
        ),
        (&json!("finished"), BTreeSet::from([ip("127.0.0.2")])),
        "sources={seen:?}"
    );
}
