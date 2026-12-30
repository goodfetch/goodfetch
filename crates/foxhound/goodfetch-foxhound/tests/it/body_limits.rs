//! The limits on what the HTTP tiers read (ADR 0067, SC-05, pitfall H14),
//! on Foxhound's executable against the Proving ground: under a forced
//! `http` tier, each decompression bomb (stacked codings included), the
//! bodies past 64 MiB (a gzip one within the ratio included) and the
//! endless bodies of the hostile-input limits table end their crawl request
//! `failed` with `response_limit_exceeded` naming its setting, while the
//! page compressed within the ratio, the positive control, succeeds; a
//! handler's `page.request` on that page to a bomb or an endless body
//! answers the same refusal. The table's JSON past its depth is met as the
//! crawl reads its `TDMRep` file, the JSON it parses before it sends a request
//! under a Purpose, and `network.max_json_depth` decides.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_test_client::Attached;
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, ExpectedError, HostileTables, LimitSetting, ProvingGround,
    ReceivedRequests, ServedBy, TestEnv, process_tree_sum_pss_bytes, surviving_descendants,
};
use serde_json::{Value, json};

use crate::fetch_tiers::{engine, settings};
use crate::frontier::crawl_declaring;
use crate::{FOXHOUND, on_the_daemon};

/// The Proving ground's seed.
const SEED: u64 = 644;

/// Each page of the committed limits table that a Proving ground page serves
/// and whose refusal names a setting, with that setting.
fn refused() -> Vec<(String, LimitSetting)> {
    let tables = HostileTables::committed().unwrap();
    let refused: Vec<_> = tables
        .limits
        .cases
        .into_iter()
        .filter_map(|case| match (case.served_by, case.expected) {
            (ServedBy::Page(task), ExpectedError::ResponseLimitExceeded { setting }) => {
                Some((task, setting))
            }
            _ => None,
        })
        .collect();
    for setting in [
        LimitSetting::MaxBodySize,
        LimitSetting::MaxDecompressionRatio,
        LimitSetting::MaxJsonDepth,
    ] {
        assert!(
            refused.iter().any(|(_, served)| *served == setting),
            "the table serves no case naming {setting:?}"
        );
    }
    refused
}

/// The page compressed within the ratio.
const SAFE: &str = "bombs/6";

/// Each request's end by its URL: its kind, its error's code and the
/// setting its details name.
fn ended(engine: &mut Attached, run_id: &str) -> Vec<(String, Value, Value, Value)> {
    let answer = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let mut ended: Vec<_> = answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes: {answer}"))
        .iter()
        .map(|outcome| {
            (
                outcome["request"]["url"].as_str().unwrap().to_owned(),
                outcome["kind"].clone(),
                outcome["error"]["code"].clone(),
                outcome["error"]["details"]["setting"].clone(),
            )
        })
        .collect();
    ended.sort_by(|left, right| left.0.cmp(&right.0));
    ended
}

/// Every page of the limits table, crawled on a forced `http` tier under a
/// Label that reads `text/plain` (the type of the `body-limits` pages) and a
/// Purpose, which reads each host's `TDMRep` file first, ends `failed` with
/// `response_limit_exceeded` naming its setting, and the page within the
/// limits succeeds; the handler, which runs on that page alone, gets the same
/// refusal from `page.request` to a bomb, to an endless body and to a host
/// whose `TDMRep` file nests past the depth.
///
/// Covers: `story:4-107`, `row:SC-05`, `error:response_limit_exceeded`, `setting:fetch.tier`, `setting:tls.trusted_cas`, `setting:crawl.content_types`, `setting:site_preferences.purpose`, `setting:network.max_json_depth`, `operation:page.request`
#[test]
fn every_body_past_a_limit_fails_its_request_and_its_page_request_on_the_http_tier() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    // The `body-limits` pages, and the Brotli and zstd bombs, start over
    // `https://`.
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas.\"body-limits.test\" = ['{ca}']\ntls.trusted_cas.\"bombs.test\" = ['{ca}']\n"
    ));
    let mut engine = engine(&env);
    let url = |task: &str| proving_ground.start_url(task).unwrap();
    let refused = refused();
    let seeds: Vec<Value> = refused
        .iter()
        .map(|(task, _)| task.as_str())
        .chain([SAFE])
        .map(|task| json!({ "url": url(task), "label": "page" }))
        .collect();
    let requested = [url("bombs/5"), url("body-limits/2"), url("body-limits/4")];

    let mut answers = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "body-limits",
        &seeds,
        &json!({ "page": { "settings": { "crawl": { "content_types": ["text/html", "text/plain"] } } } }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": {
                    "respect_robots_txt": false,
                    "respect_use_signals": true,
                    "purpose": "ai-input",
                },
            }),
        ),
        &mut |inside, handle| {
            for target in &requested {
                let answer = inside.call(
                    "page.request",
                    &json!({ "page_id": handle["page_id"], "url": target }),
                );
                answers.push((
                    answer["error"]["data"]["code"].clone(),
                    answer["error"]["data"]["setting"].clone(),
                ));
            }
            json!({ "result": {} })
        },
    );
    let ended = ended(&mut engine, "body-limits");
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let mut expected: Vec<(String, Value, Value, Value)> = refused
        .iter()
        .map(|(task, setting)| {
            (
                url(task),
                json!("failed"),
                json!("response_limit_exceeded"),
                json!(setting),
            )
        })
        .chain([(url(SAFE), json!("succeeded"), Value::Null, Value::Null)])
        .collect();
    expected.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(ended, expected);
    assert_eq!(
        answers,
        [
            (
                json!("response_limit_exceeded"),
                json!("network.max_decompression_ratio")
            ),
            (
                json!("response_limit_exceeded"),
                json!("network.max_body_size")
            ),
            (
                json!("response_limit_exceeded"),
                json!("network.max_json_depth")
            ),
        ]
    );
}

/// A handler's navigation on the browser tier to a host whose `TDMRep` file
/// nests past the depth raises `response_limit_exceeded` naming the setting,
/// through the page's navigation gate, and never reaches the host's page.
///
/// Covers: `row:SC-05`, `error:response_limit_exceeded`, `setting:network.max_json_depth`, `setting:site_preferences.purpose`, `operation:page.goto`
#[test]
fn a_browsers_navigation_to_a_host_whose_tdmrep_file_is_too_deep_is_refused() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas.\"body-limits.test\" = ['{ca}']\n"
    ));
    let mut engine = engine(&env);
    let target = proving_ground.start_url("body-limits/4").unwrap();
    let mut answer = Value::Null;

    let finished = crawl_declaring(
        &mut engine,
        "browser-depth",
        &[json!({ "url": proving_ground.start_url(SAFE).unwrap(), "label": "page" })],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "crawl": { "retry": { "max": 0 } },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": {
                    "respect_robots_txt": false,
                    "respect_use_signals": true,
                    "purpose": "ai-input",
                },
            }),
        ),
        &mut |inside, handle| {
            answer = inside.call(
                "page.goto",
                &json!({ "page_id": handle["page_id"], "url": target }),
            );
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(
        (
            &answer["error"]["data"]["code"],
            &answer["error"]["data"]["setting"],
        ),
        (
            &json!("response_limit_exceeded"),
            &json!("network.max_json_depth"),
        ),
        "{answer}"
    );
    let observations = proving_ground.observations().unwrap();
    let asked: Vec<String> = ReceivedRequests::of(&observations)
        .every()
        .filter(|request| request.host.starts_with("4.body-limits.test"))
        .map(|request| request.target.clone())
        .filter(|target| target != "/robots.txt")
        .collect();
    assert_eq!(asked, ["/.well-known/tdmrep.json"]);
}

/// `network.max_json_depth` decides what a crawl's read of JSON refuses: a Run
/// that raises it past the file's nesting sends the request, the file 128
/// deep passes the default, which the parser alone refused, and a Run that
/// lowers it below refuses that file.
///
/// Covers: `setting:network.max_json_depth`, `setting:site_preferences.purpose`
#[rstest::rstest]
#[case::raised_past_the_file("body-limits/4", Some(129), false)]
#[case::at_the_default("body-limits/5", None, false)]
#[case::lowered_below_the_file("body-limits/5", Some(127), true)]
fn the_runs_json_depth_decides_what_its_tdmrep_read_refuses(
    #[case] task: &str,
    #[case] depth: Option<u64>,
    #[case] is_refused: bool,
) {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let ca = proving_ground.description().ca.display().to_string();
    env.user_configuration(&format!(
        "tls.trusted_cas.\"body-limits.test\" = ['{ca}']\n"
    ));
    let mut engine = engine(&env);
    let url = proving_ground.start_url(task).unwrap();
    let mut settings = settings(
        &proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "crawl": { "retry": { "max": 0 } },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": {
                "respect_robots_txt": false,
                "respect_use_signals": true,
                "purpose": "ai-input",
            },
        }),
    );
    if let Some(depth) = depth {
        settings["network"]["max_json_depth"] = json!(depth);
    }

    let finished = crawl_declaring(
        &mut engine,
        "json-depth",
        &[json!({ "url": url, "label": "page" })],
        &json!({ "page": { "settings": { "crawl": { "content_types": ["application/json"] } } } }),
        &settings,
        &mut |_, _| json!({ "result": {} }),
    );
    let ended = ended(&mut engine, "json-depth");
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    let expected = if is_refused {
        (
            url,
            json!("failed"),
            json!("response_limit_exceeded"),
            json!("network.max_json_depth"),
        )
    } else {
        (url, json!("succeeded"), Value::Null, Value::Null)
    };
    assert_eq!(ended, [expected]);
}

/// A download is not counted against `network.max_body_size` (ADR 0067, SC-05):
/// under a 10-byte cap, navigating to the Proving ground's `downloads/1`
/// (~25-byte CSV served with `Content-Disposition: attachment`) turns into a
/// download (`response: null` and a `page.download` event) instead of failing
/// with `response_limit_exceeded`, while `page.request` to the exact same URL
/// on the same Run is refused with `response_limit_exceeded` naming
/// `network.max_body_size`.
///
/// Covers: `story:4-107`, `row:SC-05`, `setting:network.max_body_size`, `error:response_limit_exceeded`, `event:page.download`, `operation:page.goto`, `operation:page.request`
#[test]
fn a_download_is_not_counted_against_network_max_body_size() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let url = proving_ground.start_url("downloads/1").unwrap();
    let mut run_settings = settings(&proving_ground, &json!({}));
    run_settings["network"]["max_body_size"] = json!(10);
    let mut none = |_: &Value| None;
    let started = engine.call(
        "start",
        "run.start",
        &json!({ "run_id": "download-uncapped", "settings": run_settings }),
        &mut none,
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened = engine.call(
        "page",
        "run.new_page",
        &json!({ "run_id": "download-uncapped" }),
        &mut none,
    );
    let page_id = opened["result"]["page_id"].clone();

    let downloaded = engine.call(
        "goto",
        "page.goto",
        &json!({ "page_id": page_id, "url": url }),
        &mut none,
    );
    let fetched = engine.call(
        "request",
        "page.request",
        &json!({ "page_id": page_id, "url": url }),
        &mut none,
    );
    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": "download-uncapped" }),
        &mut none,
    );
    engine.subscribe_from_start("sub");
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "sub", "credits": 64 },
    }));
    let batch = engine.next().expect("the engine replays its events");
    let (_, exited) = engine.finish();
    assert!(exited);

    let downloads: Vec<Value> = batch["params"]["events"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|event| event["event"] == "page.download")
        .map(|event| event["data"].clone())
        .collect();

    assert_eq!(finished["result"]["lifecycle"], "finished", "{finished}");
    assert_eq!(
        downloaded["result"],
        json!({ "response": null }),
        "{downloaded}"
    );
    assert_eq!(
        downloads,
        [json!({
            "page_id": page_id,
            "download_id": "download-uncapped.download-1",
            "url": url,
            "suggested_filename": "export.csv",
        })]
    );
    assert_eq!(
        (
            &fetched["error"]["data"]["code"],
            &fetched["error"]["data"]["setting"],
            &fetched["error"]["data"]["limit"],
        ),
        (
            &json!("response_limit_exceeded"),
            &json!("network.max_body_size"),
            &json!(10),
        ),
        "{fetched}"
    );
}

// --- Mixed healthy + hostile DoS blast-radius containment (#4680) ---

/// Proving ground seed for mixed healthy + hostile `DoS` blast-radius proofs.
const DOS_BLAST_RADIUS_SEED: u64 = 4680;

/// Number of healthy `scale.test` and `catalog.test` pages crawled concurrently
/// alongside the hostile `DoS` endpoints.
const HEALTHY_SCALE_PAGES: usize = 10;
const HEALTHY_CATALOG_PAGES: usize = 6;

/// Per-request first-byte and total navigation timeouts (ms) for mixed `DoS` runs.
const DOS_FIRST_BYTE_TIMEOUT_MS: u64 = 1_500;
const DOS_NAVIGATION_TIMEOUT_MS: u64 = 3_000;

/// Upper bound on total mixed crawl wall-clock duration: proves hostile timeout
/// traps do not stall or starve concurrent healthy hosts.
const MAX_MIXED_DOS_ELAPSED: Duration = Duration::from_secs(20);

/// Upper bound on Foxhound daemon process-tree `sum(PSS)` while reading 5 MiB
/// single-line HTML/JSON payloads, parsing a 2 MiB adversarial `robots.txt`,
/// and defending against Slowloris / stalled-chunked / dropped-DNS traps.
const MAX_MIXED_DOS_PSS_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum time to wait for OS reaping of any child processes after `daemon.stop`.
const DOS_REAP_WAIT: Duration = Duration::from_secs(2);

/// Extracts `url -> outcome` from a `run.outcomes` response.
fn outcomes_by_url(answer: &Value) -> BTreeMap<String, Value> {
    answer["result"]["outcomes"]
        .as_array()
        .unwrap_or_else(|| panic!("no outcomes in response: {answer}"))
        .iter()
        .map(|outcome| {
            let url = outcome["request"]["url"]
                .as_str()
                .unwrap_or_else(|| panic!("outcome missing request.url: {outcome}"))
                .to_owned();
            (url, outcome.clone())
        })
        .collect()
}

/// Returns every observed request target recorded by `proving_ground` for `host`.
fn observed_targets_for(observations: &Value, host: &str) -> Vec<String> {
    ReceivedRequests::of(observations)
        .every()
        .filter(|request| request.host == host || request.host.starts_with(&format!("{host}:")))
        .map(|request| request.target.clone())
        .collect()
}

/// URLs exercised by a mixed healthy + hostile `DoS` blast-radius run.
struct MixedDosUrls {
    healthy: Vec<String>,
    slowloris: String,
    stalled_chunked: String,
    minified_html: String,
    minified_json: String,
    robots_page: String,
    robots_disallowed: String,
    drop_dns: String,
}

impl MixedDosUrls {
    fn from_proving_ground(proving_ground: &ProvingGround) -> Self {
        let healthy = (1..=HEALTHY_SCALE_PAGES)
            .map(|index| proving_ground.url("scale.test", &format!("/items/{index}")))
            .chain(
                (1..=HEALTHY_CATALOG_PAGES)
                    .map(|index| proving_ground.url("catalog.test", &format!("/catalog/{index}"))),
            )
            .collect();
        Self {
            healthy,
            slowloris: proving_ground.url("slowloris.dos.test", "/"),
            stalled_chunked: proving_ground.url("stalled-chunked.dos.test", "/"),
            minified_html: proving_ground.url("minified.dos.test", "/minified-5mib.html"),
            minified_json: proving_ground.url("minified.dos.test", "/minified-5mib.json"),
            robots_page: proving_ground.url("robots.dos.test", "/page"),
            robots_disallowed: proving_ground.url("robots.dos.test", "/disallowed"),
            drop_dns: format!("http://drop-dns.test:{}/", proving_ground.address().port()),
        }
    }

    fn seeds(&self, include_drop_dns: bool) -> Vec<Value> {
        let mut seeds: Vec<Value> = self
            .healthy
            .iter()
            .map(|url| json!({ "url": url, "label": "healthy" }))
            .collect();
        for url in [
            &self.slowloris,
            &self.stalled_chunked,
            &self.minified_html,
            &self.minified_json,
            &self.robots_page,
            &self.robots_disallowed,
        ] {
            seeds.push(json!({ "url": url, "label": "hostile" }));
        }
        if include_drop_dns {
            seeds.push(json!({ "url": &self.drop_dns, "label": "hostile" }));
        }
        seeds
    }
}

/// Completed daemon crawl telemetry captured by [`run_daemon_crawl`].
struct DaemonCrawlResult {
    finished: Value,
    outcomes: BTreeMap<String, Value>,
    served_urls: BTreeSet<String>,
    elapsed: Duration,
}

/// Live Foxhound daemon client + peak `sum(PSS)` tracker for mixed `DoS` runs.
struct DaemonSession {
    connection: goodfetch_test_client::DaemonClient,
    daemon_pid: u32,
    peak_pss_bytes: u64,
}

impl DaemonSession {
    fn connect(daemon: &Daemon) -> Self {
        let daemon_pid = daemon.pid();
        let connection = on_the_daemon(daemon);
        let peak_pss_bytes = process_tree_sum_pss_bytes(daemon_pid).unwrap();
        Self {
            connection,
            daemon_pid,
            peak_pss_bytes,
        }
    }

    /// Starts `run_id`, drives every handler call while updating
    /// `peak_pss_bytes`, waits for `run.finish`, and reads `run.outcomes`.
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test measures wall-clock crawl duration outside async workers"
    )]
    fn run_crawl(
        &mut self,
        run_id: &str,
        seeds: &[Value],
        labels: &Value,
        run_settings: &Value,
    ) -> DaemonCrawlResult {
        let daemon_pid = self.daemon_pid;
        let peak_pss_bytes = &mut self.peak_pss_bytes;
        let mut served_urls: BTreeSet<String> = BTreeSet::new();
        let mut on_request = |params: &Value| {
            if let Some(url) = params["crawl_request"]["url"].as_str() {
                served_urls.insert(url.to_owned());
            }
            if let Ok(pss) = process_tree_sum_pss_bytes(daemon_pid) {
                *peak_pss_bytes = (*peak_pss_bytes).max(pss);
            }
            Some(json!({ "result": {} }))
        };

        let started = Instant::now();
        let start_reply = self.connection.call_handling(
            "start",
            "crawl.start",
            &json!({
                "run_id": run_id,
                "seeds": seeds,
                "labels": labels,
                "datasets": [],
                "settings": run_settings,
            }),
            &mut on_request,
        );
        assert!(
            start_reply.get("result").is_some(),
            "crawl.start failed for {run_id}: {start_reply}"
        );
        let finished = self.connection.call_handling(
            "finish",
            "run.finish",
            &json!({ "run_id": run_id }),
            &mut on_request,
        );
        let elapsed = started.elapsed();
        let outcomes_reply = self.connection.call_handling(
            "outcomes",
            "run.outcomes",
            &json!({ "run_id": run_id }),
            &mut on_request,
        );
        self.peak_pss_bytes = self
            .peak_pss_bytes
            .max(process_tree_sum_pss_bytes(daemon_pid).unwrap());

        DaemonCrawlResult {
            finished,
            outcomes: outcomes_by_url(&outcomes_reply),
            served_urls,
            elapsed,
        }
    }
}

/// Builds the mixed `DoS` run settings, ensuring `drop-dns.test` is absent from
/// `network.resolve` so it always queries real DNS in the Linux namespace.
fn mixed_dos_settings(proving_ground: &ProvingGround) -> Value {
    let mut run_settings = settings(
        proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "crawl": {
                "retry": { "max": 0 },
                "handler": { "concurrency": 8 },
            },
            "politeness": { "domain": { "concurrency": 4, "delay": 0 } },
            "site_preferences": { "respect_robots_txt": true },
            "timeout": {
                "first_byte": DOS_FIRST_BYTE_TIMEOUT_MS,
                "navigation": DOS_NAVIGATION_TIMEOUT_MS,
            },
        }),
    );
    if let Some(resolve) = run_settings["network"]["resolve"].as_object_mut() {
        resolve.remove("drop-dns.test");
    }
    run_settings
}

/// Verifies every healthy and hostile outcome in the primary mixed `DoS` crawl.
fn assert_mixed_dos_outcomes(
    urls: &MixedDosUrls,
    result: &DaemonCrawlResult,
    include_drop_dns: bool,
) {
    assert_eq!(
        result.finished["result"]["lifecycle"], "finished",
        "mixed DoS crawl did not finish cleanly: {}",
        result.finished
    );
    assert!(
        result.elapsed < MAX_MIXED_DOS_ELAPSED,
        "mixed DoS crawl took {:?}, exceeding blast-radius ceiling {MAX_MIXED_DOS_ELAPSED:?}",
        result.elapsed
    );

    for url in &urls.healthy {
        let outcome = result
            .outcomes
            .get(url)
            .unwrap_or_else(|| panic!("missing outcome for healthy URL {url}"));
        assert_eq!(
            outcome["kind"], "succeeded",
            "healthy page {url} did not succeed: {outcome}"
        );
        assert!(
            result.served_urls.contains(url),
            "healthy page {url} did not invoke handler"
        );
    }

    let slowloris = &result.outcomes[&urls.slowloris];
    assert_eq!(
        (&slowloris["kind"], &slowloris["error"]["code"]),
        (&json!("failed"), &json!("deadline_exceeded")),
        "slowloris tarpit should fail with deadline_exceeded: {slowloris}"
    );
    assert!(
        matches!(
            slowloris["error"]["details"]["limit"]["key"].as_str(),
            Some("timeout.first_byte" | "timeout.navigation")
        ),
        "slowloris tarpit should name timeout.first_byte or timeout.navigation: {slowloris}"
    );

    let stalled = &result.outcomes[&urls.stalled_chunked];
    assert_eq!(
        (
            &stalled["kind"],
            &stalled["error"]["code"],
            &stalled["error"]["details"]["limit"]["key"],
        ),
        (
            &json!("failed"),
            &json!("deadline_exceeded"),
            &json!("timeout.navigation"),
        ),
        "stalled chunked transfer should fail on timeout.navigation: {stalled}"
    );

    for url in [&urls.minified_html, &urls.minified_json] {
        let outcome = &result.outcomes[url];
        assert_eq!(
            outcome["kind"], "succeeded",
            "5 MiB minified payload {url} should complete cleanly: {outcome}"
        );
        assert!(
            result.served_urls.contains(url),
            "5 MiB minified payload {url} must reach handler (not skipped)"
        );
    }

    let robots_page = &result.outcomes[&urls.robots_page];
    assert_eq!(
        robots_page["kind"], "succeeded",
        "robots.dos.test/page should succeed under oversized robots.txt: {robots_page}"
    );
    assert!(result.served_urls.contains(&urls.robots_page));

    let robots_disallowed = &result.outcomes[&urls.robots_disallowed];
    assert_eq!(
        (&robots_disallowed["kind"], &robots_disallowed["reason"]),
        (&json!("skipped"), &json!("robots_txt")),
        "robots.dos.test/disallowed should be skipped by parsed oversized robots.txt: {robots_disallowed}"
    );

    if include_drop_dns {
        let drop_dns = &result.outcomes[&urls.drop_dns];
        assert_ne!(
            drop_dns["kind"], "succeeded",
            "drop-dns.test/ must not succeed: {drop_dns}"
        );
    }
}

/// Runs a direct-fetch (`respect_robots_txt: false`) follow-up on the same
/// daemon proving `drop-dns.test/` fails with `deadline_exceeded` while healthy
/// `scale.test` continues succeeding.
fn assert_direct_drop_dns_run(
    session: &mut DaemonSession,
    proving_ground: &ProvingGround,
    run_id: &str,
    urls: &MixedDosUrls,
    labels: &Value,
    base_settings: &Value,
) {
    let mut direct_settings = base_settings.clone();
    direct_settings["site_preferences"]["respect_robots_txt"] = json!(false);
    let direct_healthy = proving_ground.url("scale.test", "/items/1");
    let direct_seeds = vec![
        json!({ "url": &direct_healthy, "label": "healthy" }),
        json!({ "url": &urls.drop_dns, "label": "hostile" }),
    ];
    let result = session.run_crawl(
        &format!("{run_id}-direct-dns"),
        &direct_seeds,
        labels,
        &direct_settings,
    );

    assert_eq!(
        result.finished["result"]["lifecycle"], "finished",
        "direct drop-dns crawl did not finish: {}",
        result.finished
    );
    assert!(
        result.elapsed < MAX_MIXED_DOS_ELAPSED,
        "direct drop-dns crawl took {:?}, exceeding {MAX_MIXED_DOS_ELAPSED:?}",
        result.elapsed
    );
    assert_eq!(
        result.outcomes[&direct_healthy]["kind"], "succeeded",
        "healthy page failed during direct drop-dns run: {}",
        result.outcomes[&direct_healthy]
    );
    assert!(result.served_urls.contains(&direct_healthy));

    let direct_drop = &result.outcomes[&urls.drop_dns];
    assert_eq!(
        (&direct_drop["kind"], &direct_drop["error"]["code"]),
        (&json!("failed"), &json!("deadline_exceeded")),
        "direct drop-dns.test/ should fail with deadline_exceeded: {direct_drop}"
    );
}

/// Confirms Proving ground observations recorded real requests to every healthy
/// and hostile host (non-vacuous coverage).
fn assert_mixed_dos_observations(proving_ground: &ProvingGround) {
    let observations = proving_ground.observations().unwrap();
    let scale_targets = observed_targets_for(&observations, "scale.test");
    let catalog_targets = observed_targets_for(&observations, "catalog.test");
    let slowloris_targets = observed_targets_for(&observations, "slowloris.dos.test");
    let stalled_targets = observed_targets_for(&observations, "stalled-chunked.dos.test");
    let minified_targets = observed_targets_for(&observations, "minified.dos.test");
    let robots_targets = observed_targets_for(&observations, "robots.dos.test");

    assert!(
        scale_targets
            .iter()
            .filter(|target| target.starts_with("/items/"))
            .count()
            >= HEALTHY_SCALE_PAGES,
        "expected >= {HEALTHY_SCALE_PAGES} scale.test item requests, saw {scale_targets:?}"
    );
    assert!(
        catalog_targets
            .iter()
            .filter(|target| target.starts_with("/catalog/"))
            .count()
            >= HEALTHY_CATALOG_PAGES,
        "expected >= {HEALTHY_CATALOG_PAGES} catalog.test requests, saw {catalog_targets:?}"
    );
    assert!(
        slowloris_targets.iter().any(|target| target == "/"),
        "slowloris.dos.test never received '/': {slowloris_targets:?}"
    );
    assert!(
        stalled_targets.iter().any(|target| target == "/"),
        "stalled-chunked.dos.test never received '/': {stalled_targets:?}"
    );
    assert!(
        minified_targets
            .iter()
            .any(|target| target == "/minified-5mib.html")
            && minified_targets
                .iter()
                .any(|target| target == "/minified-5mib.json"),
        "minified.dos.test must observe both 5 MiB HTML and 5 MiB JSON requests: {minified_targets:?}"
    );
    assert!(
        robots_targets.iter().any(|target| target == "/robots.txt")
            && robots_targets.iter().any(|target| target == "/page")
            && !robots_targets.iter().any(|target| target == "/disallowed"),
        "robots.dos.test must observe /robots.txt and /page without fetching /disallowed: {robots_targets:?}"
    );
}

/// Stops `daemon` cleanly and verifies zero surviving descendants remain.
#[expect(
    clippy::disallowed_methods,
    reason = "integration test waits briefly for OS child reaping outside async workers"
)]
fn assert_clean_daemon_stop(daemon: Daemon, daemon_pid: u32, env: &TestEnv) {
    daemon.stop(env).unwrap();

    let reap_start = Instant::now();
    let mut survivors = surviving_descendants(daemon_pid, Some(env.home()));
    while !survivors.is_empty() && reap_start.elapsed() < DOS_REAP_WAIT {
        std::thread::sleep(Duration::from_millis(50));
        survivors = surviving_descendants(daemon_pid, Some(env.home()));
    }
    assert!(
        survivors.is_empty(),
        "expected zero surviving descendants after daemon.stop, found: {survivors:?}"
    );
}

/// Runs a mixed healthy + hostile Foxhound `Daemon` crawl targeting healthy
/// `scale.test` and `catalog.test` pages concurrently alongside every hostile
/// `DoS` endpoint, proving bounded `sum(PSS)`, per-request timeouts, non-vacuous
/// observations, and zero surviving descendants after shutdown.
fn assert_mixed_dos_blast_radius(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    run_id: &str,
    include_drop_dns: bool,
) {
    let daemon = Daemon::start_program(env, Path::new(FOXHOUND), DAEMON_DEADLINE).unwrap();
    let mut session = DaemonSession::connect(&daemon);

    let urls = MixedDosUrls::from_proving_ground(proving_ground);
    let seeds = urls.seeds(include_drop_dns);
    let run_settings = mixed_dos_settings(proving_ground);
    let labels = json!({
        "healthy": {},
        "hostile": {
            "settings": {
                "crawl": {
                    "content_types": ["text/html", "application/json"],
                },
            },
        },
    });

    let result = session.run_crawl(run_id, &seeds, &labels, &run_settings);
    assert_mixed_dos_outcomes(&urls, &result, include_drop_dns);

    if include_drop_dns {
        assert_direct_drop_dns_run(
            &mut session,
            proving_ground,
            run_id,
            &urls,
            &labels,
            &run_settings,
        );
    }

    assert!(
        session.peak_pss_bytes > 0 && session.peak_pss_bytes <= MAX_MIXED_DOS_PSS_BYTES,
        "peak process-tree sum(PSS) {} bytes out of bounds (0..={MAX_MIXED_DOS_PSS_BYTES})",
        session.peak_pss_bytes
    );
    assert_mixed_dos_observations(proving_ground);

    let daemon_pid = session.daemon_pid;
    drop(session);
    assert_clean_daemon_stop(daemon, daemon_pid, env);
}

/// Mixed healthy-plus-hostile Foxhound crawl targeting `scale.test` and
/// `catalog.test` concurrently with Slowloris, stalled-chunked, 5 MiB minified
/// HTML/JSON, and 2 MiB adversarial `robots.txt` endpoints completes every
/// healthy page within per-request timeouts and bounded `sum(PSS)` and exits
/// with zero surviving child processes (`#4680`).
#[test]
fn mixed_healthy_and_hostile_dos_crawl_contains_blast_radius() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, DOS_BLAST_RADIUS_SEED).unwrap();
    assert_mixed_dos_blast_radius(&env, &proving_ground, "mixed-dos-http", false);
}

/// Linux `DnsNamespace` blast-radius proof (`#4680`): adds silently dropped DNS
/// (`drop-dns.test/`) routed to an outer Proving ground DNS fixture alongside
/// healthy hosts (`scale.test`, `catalog.test`) and every hostile HTTP `DoS`
/// endpoint served by an inner Proving ground inside the namespace.
#[cfg(target_os = "linux")]
mod linux {
    use goodfetch_test_support::{DnsNamespace, ProvingGround, TOOLS_VARIABLE, TestEnv, Variables};

    use super::{DOS_BLAST_RADIUS_SEED, assert_mixed_dos_blast_radius};

    const CHILD: &str = "body_limits::linux::in_the_namespace_mixed_healthy_and_hostile_dos_crawl_contains_drop_dns";

    #[test]
    fn on_linux_mixed_healthy_and_hostile_dos_crawl_contains_drop_dns_blast_radius() {
        let mut env = TestEnv::new();
        if let Some(tools) = Variables::from_process().get(TOOLS_VARIABLE) {
            env = env.with_variable(TOOLS_VARIABLE, tools);
        }
        let outer = ProvingGround::start(&env, DOS_BLAST_RADIUS_SEED).unwrap();
        let fixture = outer.description().fixtures.dns.parse().unwrap();
        let namespace = DnsNamespace::enter(&env, fixture).unwrap();

        let output = namespace
            .output(
                &env,
                std::env::current_exe().unwrap(),
                [CHILD, "--include-ignored"],
            )
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && !stdout.contains("running 0 tests"),
            "status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );

        let outer_observations = outer.observations().unwrap();
        let drop_dns_queries =
            ProvingGround::dns_query_sources(&outer_observations, "drop-dns.test");
        assert!(
            !drop_dns_queries.is_empty(),
            "outer DNS fixture never observed a query for drop-dns.test: {outer_observations}"
        );
    }

    #[ignore = "run as a child by body_limits::linux::on_linux_mixed_healthy_and_hostile_dos_crawl_contains_drop_dns_blast_radius"]
    #[test]
    fn in_the_namespace_mixed_healthy_and_hostile_dos_crawl_contains_drop_dns() {
        let env = TestEnv::new();
        let proving_ground = ProvingGround::start(&env, DOS_BLAST_RADIUS_SEED).unwrap();
        assert_mixed_dos_blast_radius(&env, &proving_ground, "mixed-dos-dns", true);
    }
}
