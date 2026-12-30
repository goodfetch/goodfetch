//! Saved identities, Access mode, and `stealth.*` settings in crawl Session
//! pools (spec #600's story 236; ADRs 0035, 0093 and 0117; #1194), on
//! Foxhound's executable against the Proving ground and Chrome for Testing:
//! - a Run's `browser.access_mode` (`stealth`, `identified`) and `stealth.*`
//!   settings reach every Session of its pools, the Run's pool's, a Label's
//!   own pool's, and a retired Session's replacement alike;
//! - a pool Session opened from a Saved identity keeps the exact same
//!   Identity profile and hosted sticky proxy binding after retirement by use
//!   (`max_uses`), after retirement by age (`max_age`), and across account
//!   rotation (`session.pool.sources`);
//! - reusing a Saved identity under contradicting crawl settings fails with
//!   `saved_identity_mismatch` without sending requests to the site, as for a
//!   program.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use data_encoding::BASE64;
use goodfetch_engine::request_signing::{new_key, public_key};
use goodfetch_protocol::home::{RUN_TRACE_CDP_COMMANDS, RUN_TRACE_PROVENANCE};
use goodfetch_test_client::{Attached, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, ObservedRequest, ProvingGround, TestEnv, browser_cache,
    browser_cache_with_lightpanda,
};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::{PASSWORD_VARIABLE, direct, relayed};
use crate::attached_with;
use crate::fetch_tiers::{engine_on, settings, tiers};
use crate::frontier::crawl_declaring;

/// The Proving ground's seed for story 8-236 cases.
const SEED: u64 = 1194;

/// JavaScript reading the Identity profile fields applied to a browser page.
const READ_FP_JS: &str = "() => ({\
    ua: navigator.userAgent,\
    platform: navigator.platform,\
    screenWidth: screen.width,\
    screenHeight: screen.height,\
    cores: navigator.hardwareConcurrency,\
    languages: Array.from(navigator.languages || []),\
})";

/// Observed browser, HTTP, and hosted sticky-proxy baseline recorded when a
/// Saved identity was captured.
struct SavedBaseline {
    fp: Value,
    http_ua: String,
    cookie: String,
    sticky_username: Option<String>,
    sticky_token: Option<String>,
    exit: Option<String>,
}

/// User configuration declaring both `bright_data` and `oxylabs` hosted
/// providers against the Proving ground's sticky residential relay.
fn hosted_proxy_configuration(proving_ground: &ProvingGround) -> String {
    let fixtures = proving_ground.description().fixtures;
    let residential = &fixtures.proxies["residential"];
    let username = &fixtures.proxy_credentials.username;
    format!(
        "[settings.proxy.providers.bright_data]\n\
         username = \"{username}\"\n\
         password = \"env:{PASSWORD_VARIABLE}\"\n\
         endpoint = \"http://{residential}\"\n\
         [settings.proxy.providers.oxylabs]\n\
         username = \"{username}\"\n\
         password = \"env:{PASSWORD_VARIABLE}\"\n\
         endpoint = \"http://{residential}\"\n"
    )
}

/// Launches Foxhound's executable with Chrome for Testing and the Proving
/// ground proxy password in its environment.
fn engine_with_proxy(env: &TestEnv, cache: &Path, proxy_password: &str) -> Attached {
    let password = proxy_password.to_owned();
    attached_with(env, Some(Duration::from_secs(90)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, cache);
        command.env(PASSWORD_VARIABLE, &password);
    })
}

/// Reads `trace/provenance.jsonl` entries for `run_id`.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading a finished Run's provenance trace file"
)]
fn provenance_entries(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let file = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Counts `Target.disposeBrowserContext` commands recorded in `run_id`'s CDP
/// trace.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading a finished Run's CDP trace file"
)]
fn cdp_disposed_contexts(env: &TestEnv, run_id: &str) -> usize {
    let file = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_CDP_COMMANDS);
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|entry| entry["method"].as_str().map(str::to_owned))
                .as_deref()
                == Some("Target.disposeBrowserContext")
        })
        .count()
}

/// Reads `(pool, position, retired_because)` rows from `run_id`'s
/// `pool_sessions` table.
fn pool_session_rows(env: &TestEnv, run_id: &str) -> Vec<(String, i64, Option<String>)> {
    let conn = crate::run_file(env, run_id);
    let mut stmt = conn
        .prepare_cached(
            "SELECT pool, position, retired_because FROM pool_sessions ORDER BY pool, position",
        )
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Pauses synchronously past the 500 ms `session.pool.max_age` limit inside a
/// test handler.
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test handler waiting past the 500 ms max_age limit"
)]
fn pause_past_max_age() {
    std::thread::sleep(Duration::from_millis(650));
}

/// Finds a case-insensitive header value in an observed request.
fn header_of<'a>(request: &'a ObservedRequest, name: &str) -> Option<&'a str> {
    request
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// Finds the observed request on `host` whose target contains `marker`.
fn observed_with_marker(
    proving_ground: &ProvingGround,
    host: &str,
    marker: &str,
) -> ObservedRequest {
    proving_ground
        .received_requests()
        .unwrap()
        .every()
        .find(|req| req.host.split(':').next() == Some(host) && req.target.contains(marker))
        .cloned()
        .unwrap_or_else(|| panic!("no request recorded on {host} containing `{marker}`"))
}

/// Returns relayed proxy observations whose target contains `marker`.
fn relays_for(proving_ground: &ProvingGround, marker: &str) -> Vec<Value> {
    proving_ground.observations().unwrap()["relays"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|relay| {
            relay["outcome"] == json!("relayed")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains(marker))
        })
        .cloned()
        .collect()
}

/// Shared test harness environment for Saved-identity proxy crawls.
struct ProxyFixture<'a> {
    env: &'a TestEnv,
    proving_ground: &'a ProvingGround,
    cache: &'a Path,
    proxy_password: &'a str,
}

impl ProxyFixture<'_> {
    fn engine(&self) -> Attached {
        engine_with_proxy(self.env, self.cache, self.proxy_password)
    }
}

/// Expected fields of a `saved_identity_mismatch` crawl outcome.
struct MismatchExpectation<'a> {
    name: &'a str,
    field: &'a str,
    expected_substr: &'a str,
    actual_substr: &'a str,
}

/// Saves a Saved identity named `name` through Foxhound's Collie Session RPCs
/// under `run_settings`, seeding `sid_1194=<cookie>` on `scope.test` and
/// returning the observed browser `IdentityProfile`, HTTP `User-Agent`, and
/// hosted sticky-proxy binding (when `expect_hosted_proxy` is true).
fn save_identity_with(
    fixture: &ProxyFixture<'_>,
    run_id: &str,
    name: &str,
    cookie: &str,
    run_settings: &Value,
    expect_hosted_proxy: bool,
) -> SavedBaseline {
    let proving_ground = fixture.proving_ground;
    let mut engine = fixture.engine();
    let started = engine.call(
        "start",
        "run.start",
        &json!({ "run_id": run_id, "settings": settings(proving_ground, run_settings) }),
        &mut |_| None,
    );
    assert!(
        started.get("result").is_some(),
        "run.start failed: {started}"
    );

    let session = engine.call(
        "new_session",
        "run.new_session",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    let session_id = session["result"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("run.new_session failed: {session}"))
        .to_owned();

    let page = engine.call(
        "new_page",
        "session.new_page",
        &json!({ "session_id": session_id }),
        &mut |_| None,
    );
    let page_id = page["result"]["page_id"]
        .as_str()
        .unwrap_or_else(|| panic!("session.new_page failed: {page}"))
        .to_owned();

    let seed_url = proving_ground.url("scope.test", &format!("/storage?mark=save-{name}-seed"));
    let nav1 = engine.call(
        "goto_seed",
        "page.goto",
        &json!({ "page_id": page_id, "url": seed_url }),
        &mut |_| None,
    );
    assert!(
        nav1.get("result").is_some(),
        "page.goto seed failed: {nav1}"
    );

    let set_cookie = engine.call(
        "set_cookie",
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "(tok) => { document.cookie = 'sid_1194=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; return true; }",
            "arg": cookie,
        }),
        &mut |_| None,
    );
    assert!(
        set_cookie.get("result").is_some(),
        "set_cookie failed: {set_cookie}"
    );

    let fp_reply = engine.call(
        "read_fp",
        "page.evaluate",
        &json!({ "page_id": page_id, "function": READ_FP_JS }),
        &mut |_| None,
    );
    let fp = fp_reply["result"]["value"].clone();
    assert!(fp["ua"].is_string(), "missing fp.ua: {fp_reply}");

    let check_marker = format!("mark=save-{name}-check");
    let check_url = proving_ground.url("scope.test", &format!("/?{check_marker}"));
    let nav2 = engine.call(
        "goto_check",
        "page.goto",
        &json!({ "page_id": page_id, "url": check_url }),
        &mut |_| None,
    );
    assert!(
        nav2.get("result").is_some(),
        "page.goto check failed: {nav2}"
    );

    let saved = engine.call(
        "save",
        "session.save_identity",
        &json!({ "session_id": session_id, "name": name }),
        &mut |_| None,
    );
    assert_eq!(saved["result"]["name"], json!(name), "{saved}");

    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(finished.get("result").is_some(), "{finished}");
    assert!(engine.finished());

    let req = observed_with_marker(proving_ground, "scope.test", &check_marker);
    let http_ua = header_of(&req, "user-agent")
        .expect("check request carried User-Agent")
        .to_owned();

    let (sticky_username, sticky_token, exit) = if expect_hosted_proxy {
        let relays = relays_for(proving_ground, &check_marker);
        assert!(
            !relays.is_empty(),
            "expected relayed hosted proxy request for {check_marker}"
        );
        let relay = &relays[0];
        (
            Some(
                relay["username"]
                    .as_str()
                    .expect("hosted relay username")
                    .to_owned(),
            ),
            Some(
                relay["sticky"]["session"]
                    .as_str()
                    .expect("hosted relay sticky session token")
                    .to_owned(),
            ),
            Some(
                relay["exit"]
                    .as_str()
                    .expect("hosted relay exit")
                    .to_owned(),
            ),
        )
    } else {
        (None, None, None)
    };

    SavedBaseline {
        fp,
        http_ua,
        cookie: cookie.to_owned(),
        sticky_username,
        sticky_token,
        exit,
    }
}

/// Asserts that the page observed at `marker` matches `baseline` on every
/// browser `IdentityProfile` field, HTTP `User-Agent`, cookie, and hosted
/// sticky proxy username/session/provider/country/exit.
fn assert_matches_baseline(
    proving_ground: &ProvingGround,
    marker: &str,
    seen_fp: &Value,
    baseline: &SavedBaseline,
) {
    assert_eq!(
        seen_fp, &baseline.fp,
        "Identity profile drifted at {marker}: got {seen_fp} vs baseline {}",
        baseline.fp
    );
    let req = observed_with_marker(proving_ground, "scope.test", marker);
    assert_eq!(
        header_of(&req, "user-agent"),
        Some(baseline.http_ua.as_str()),
        "HTTP User-Agent drifted at {marker}"
    );
    assert!(
        header_of(&req, "cookie").is_some_and(|c| c.contains(&baseline.cookie)),
        "saved cookie `{}` missing at {marker}: {:?}",
        baseline.cookie,
        header_of(&req, "cookie")
    );
    if baseline.sticky_username.is_some() {
        assert_matches_hosted_proxy(proving_ground, marker, baseline);
    }
}

/// Runs a contradicting-reuse crawl expecting `saved_identity_mismatch` on
/// attempt 1 (even with `crawl.retry.max: 2`), zero handler invocations, and
/// zero requests to `scope.test` for `marker`.
fn assert_crawl_mismatch(
    fixture: &ProxyFixture<'_>,
    run_id: &str,
    marker: &str,
    labels: &Value,
    run_settings: &Value,
    expected: &MismatchExpectation<'_>,
) {
    let proving_ground = fixture.proving_ground;
    let mut engine = fixture.engine();
    let url = proving_ground.url("scope.test", &format!("/?{marker}"));
    let mut handled = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        run_id,
        &[json!({ "url": url, "label": "account" })],
        labels,
        &settings(proving_ground, run_settings),
        &mut |_, handle| {
            handled.push(handle.clone());
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{run_id}: {finished}"
    );
    let outcomes = engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(engine.finished());

    assert!(
        handled.is_empty(),
        "mismatched Saved identity must never invoke handler ({run_id}): {handled:?}"
    );
    assert_outcome_is_mismatch(&outcomes["result"]["outcomes"][0], run_id, expected);

    let leaked_to_site = proving_ground
        .received_requests()
        .unwrap()
        .every()
        .any(|req| req.target.contains(marker));
    assert!(
        !leaked_to_site,
        "mismatched Saved identity must send nothing to site ({run_id}, {marker})"
    );
}

/// Asserts that a `run.outcomes` entry ended `failed` on attempt 1 with
/// `saved_identity_mismatch` and matching details.
fn assert_outcome_is_mismatch(
    outcome: &Value,
    context: &str,
    expected_mismatch: &MismatchExpectation<'_>,
) {
    assert_eq!(outcome["kind"], json!("failed"), "{context}: {outcome}");
    let error = &outcome["error"];
    assert_eq!(error["attempt"], json!(1), "{context}: {outcome}");
    assert_eq!(
        error["code"],
        json!("saved_identity_mismatch"),
        "{context}: {outcome}"
    );
    let details = &error["details"];
    assert_eq!(
        details["name"],
        json!(expected_mismatch.name),
        "{context}: {outcome}"
    );
    assert_eq!(
        details["field"],
        json!(expected_mismatch.field),
        "{context}: {outcome}"
    );
    let expected = details["expected"].as_str().unwrap_or_default();
    let actual = details["actual"].as_str().unwrap_or_default();
    assert!(
        expected.contains(expected_mismatch.expected_substr),
        "{context}: expected `{expected}` to contain `{}` in {outcome}",
        expected_mismatch.expected_substr
    );
    assert!(
        actual.contains(expected_mismatch.actual_substr),
        "{context}: expected `{actual}` to contain `{}` in {outcome}",
        expected_mismatch.actual_substr
    );
}

/// A Run's `browser.access_mode: "stealth"` and `stealth.*` settings
/// (`fingerprint_method: "basic"`, `generated_identity: true`,
/// `identity.{device,brand}`, `human_input: true`, `allow_runtime: false`)
/// reach every Session of its pools: the Label `account`'s own pool, the
/// Run's pool (`public`), and the replacement Session opened after a 403
/// retires `session-1` (#1194).
///
/// Covers: `story:8-236`, `setting:browser.access_mode`,
/// `setting:stealth.fingerprint_method`, `setting:stealth.generated_identity`,
/// `setting:stealth.identity.device`, `setting:stealth.identity.brand`,
/// `setting:stealth.human_input`, `setting:stealth.allow_runtime`,
/// `error:capability_unavailable`, `operation:page.on`, `operation:page.evaluate`
#[test]
fn every_pool_session_takes_the_runs_stealth_access_mode_and_settings() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    let seed = |path: &str, label: &str| json!({ "url": proving_ground.url("access.test", path), "label": label });

    let mut sessions = Vec::new();
    let mut uas = Vec::new();
    let mut console_refusals = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "pool-stealth-basic",
        &[
            seed("/corpus/article?mark=account-1", "account"),
            seed("/corpus/article?mark=public-1", "public"),
            seed("/corpus/ip-block", "public"),
            seed("/corpus/vendor-script?mark=public-2", "public"),
        ],
        &json!({
            "account": { "settings": { "session": { "source": null } } },
            "public": {},
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser_cache": { "read_only": true },
                "session": { "pool": { "max_size": 1 } },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": {
                    "fingerprint_method": "basic",
                    "generated_identity": true,
                    "human_input": true,
                    "allow_runtime": false,
                    "identity": { "device": ["desktop"], "brand": ["edge"] },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let page_id = &handle["page_id"];
            let ua_reply = inside.call(
                "page.evaluate",
                &json!({ "page_id": page_id, "function": "() => navigator.userAgent" }),
            );
            let ua = ua_reply["result"]["value"].as_str().unwrap().to_owned();
            let on_reply = inside.call(
                "page.on",
                &json!({ "page_id": page_id, "event": "console" }),
            );
            sessions.push(sid);
            uas.push(ua);
            console_refusals.push((
                on_reply["error"]["data"]["code"].clone(),
                on_reply["error"]["data"]["kind"].clone(),
            ));
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        sessions,
        vec!["account.session-1", "session-1", "session-2"],
        "expected Label pool, Run pool, and replacement after 403"
    );
    assert!(
        uas.iter()
            .all(|ua| ua.contains("Edg/") && !ua.contains("HeadlessChrome")),
        "every pool Session must present the Run's Edge stealth UA without HeadlessChrome: {uas:?}"
    );
    assert_eq!(
        console_refusals,
        vec![
            (
                json!("capability_unavailable"),
                json!("runtime_under_stealth")
            ),
            (
                json!("capability_unavailable"),
                json!("runtime_under_stealth")
            ),
            (
                json!("capability_unavailable"),
                json!("runtime_under_stealth")
            ),
        ],
        "stealth.allow_runtime: false must refuse page.on(console) on every pool Session"
    );

    let prov = provenance_entries(&env, "pool-stealth-basic");
    let fp_sessions: BTreeSet<String> = prov
        .iter()
        .filter(|entry| {
            entry["action"] == json!("fingerprint_method")
                && entry["method"] == json!("basic")
                && entry["runtime_allowed"] == json!(false)
        })
        .filter_map(|entry| entry["session_id"].as_str().map(str::to_owned))
        .collect();
    let human_sessions: BTreeSet<String> = prov
        .iter()
        .filter(|entry| entry["action"] == json!("human_input"))
        .filter_map(|entry| entry["session_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        fp_sessions.len(),
        3,
        "expected fingerprint_method(basic) provenance for all 3 pool Sessions: {fp_sessions:?}"
    );
    assert_eq!(
        human_sessions, fp_sessions,
        "expected human_input provenance on the same 3 pool Sessions"
    );

    let warnings = finished["result"]["warnings"]
        .as_array()
        .expect("Run report warnings");
    let basic_warning_sessions: BTreeSet<String> = warnings
        .iter()
        .filter(|w| w["code"] == json!("fingerprint_basic"))
        .flat_map(|w| {
            w["sessions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_owned))
        })
        .collect();
    assert_eq!(
        basic_warning_sessions, fp_sessions,
        "fingerprint_basic warning must name all 3 pool Sessions: {warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|w| w["code"] == json!("stealth_runtime_allowed")),
        "stealth_runtime_allowed must not appear when allow_runtime is false: {warnings:?}"
    );
}

/// A Run setting `stealth.fingerprint_method: "js_injection"` and
/// `stealth.allow_runtime: true` delivers both settings to every pool Session
/// (Run pool and Label pool alike): `page.on("console")` succeeds and the Run
/// report carries `fingerprint_js_injection` and `stealth_runtime_allowed`
/// for both Sessions (#1194).
///
/// Covers: `story:8-236`, `setting:stealth.fingerprint_method`,
/// `setting:stealth.allow_runtime`, `operation:page.on`, `operation:page.evaluate`
#[test]
fn every_pool_session_takes_stealth_js_injection_and_allow_runtime() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
    });
    let seed = |path: &str, label: &str| json!({ "url": proving_ground.url("access.test", path), "label": label });

    let mut sessions = Vec::new();
    let mut uas = Vec::new();
    let mut console_ok = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "pool-stealth-js-runtime",
        &[
            seed("/corpus/article?mark=account-1", "account"),
            seed("/corpus/article?mark=public-1", "public"),
        ],
        &json!({
            "account": { "settings": { "session": { "source": null } } },
            "public": {},
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 1 } },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": {
                    "fingerprint_method": "js_injection",
                    "human_input": false,
                    "allow_runtime": true,
                    "identity": { "device": ["desktop"], "brand": ["edge"] },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let page_id = handle["page_id"].clone();
            let ua_reply = inside.call(
                "page.evaluate",
                &json!({ "page_id": page_id, "function": "() => navigator.userAgent" }),
            );
            // `page.on` is a streaming subscription: arm `console`, trigger a
            // real `console.log` on the page, verify the event arrives (proving
            // `Runtime` was enabled), then cancel the subscription cleanly.
            let sub_id = format!("sub-{}", sessions.len());
            let log_id = format!("log-{}", sessions.len());
            let rpc = inside.engine();
            rpc.send(&json!({
                "jsonrpc": "2.0",
                "id": sub_id,
                "method": "page.on",
                "params": { "page_id": page_id, "event": "console" },
            }));
            rpc.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": sub_id, "credits": 10 },
            }));
            rpc.send(&json!({
                "jsonrpc": "2.0",
                "id": log_id,
                "method": "page.evaluate",
                "params": {
                    "page_id": page_id,
                    "function": "() => { console.log('stealth-runtime-ok'); return true; }",
                },
            }));
            let mut saw_console_event = false;
            let mut saw_log_reply = false;
            let mut sub_ended = false;
            while !(saw_console_event && saw_log_reply) {
                let msg = rpc.next().expect("message during page.on(console)");
                if msg.get("id") == Some(&json!(sub_id)) {
                    panic!("page.on(console) failed unexpectedly: {msg}");
                } else if msg.get("id") == Some(&json!(log_id)) {
                    assert!(
                        msg.get("result").is_some(),
                        "console.log eval failed: {msg}"
                    );
                    saw_log_reply = true;
                } else if msg.get("method") == Some(&json!("$/events"))
                    && msg["params"]["id"] == json!(sub_id)
                    && msg["params"]["events"].as_array().is_some_and(|batch| {
                        batch.iter().any(|ev| {
                            ev["event"] == json!("page.console")
                                && ev["data"]["text"] == json!("stealth-runtime-ok")
                        })
                    })
                {
                    saw_console_event = true;
                }
            }
            rpc.send(&json!({
                "jsonrpc": "2.0",
                "method": "$/cancel",
                "params": { "id": sub_id },
            }));
            while !sub_ended {
                let msg = rpc.next().expect("cancel reply for page.on(console)");
                if msg.get("id") == Some(&json!(sub_id)) {
                    sub_ended = true;
                }
            }
            sessions.push(sid);
            uas.push(ua_reply["result"]["value"].as_str().unwrap().to_owned());
            console_ok.push(saw_console_event);
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(sessions, vec!["account.session-1", "session-1"]);
    assert!(
        uas.iter()
            .all(|ua| ua.contains("Edg/") && !ua.contains("HeadlessChrome")),
        "js_injection must mask UA on every pool Session: {uas:?}"
    );
    assert_eq!(
        console_ok,
        vec![true, true],
        "stealth.allow_runtime: true must allow page.on(console) on every pool Session"
    );

    let prov = provenance_entries(&env, "pool-stealth-js-runtime");
    let fp_sessions: BTreeSet<String> = prov
        .iter()
        .filter(|entry| {
            entry["action"] == json!("fingerprint_method")
                && entry["method"] == json!("js_injection")
                && entry["runtime_allowed"] == json!(true)
        })
        .filter_map(|entry| entry["session_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(fp_sessions.len(), 2, "{fp_sessions:?}");

    let warnings = finished["result"]["warnings"]
        .as_array()
        .expect("Run report warnings");
    let warning_sessions = |code: &str| -> BTreeSet<String> {
        warnings
            .iter()
            .filter(|w| w["code"] == json!(code))
            .flat_map(|w| {
                w["sessions"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str().map(str::to_owned))
            })
            .collect()
    };
    assert_eq!(
        warning_sessions("fingerprint_js_injection"),
        fp_sessions,
        "{warnings:?}"
    );
    assert_eq!(
        warning_sessions("stealth_runtime_allowed"),
        fp_sessions,
        "{warnings:?}"
    );
}

/// A Run's `browser.access_mode: "identified"` with `identified.signing_key`
/// and `identified.signature_agent` reaches every browser pool Session: the
/// Label `account`'s own pool, the Run's pool (`public`), and the replacement
/// Session opened after `max_uses: 1` retires `session-1`, each signing its
/// requests with a verified Web Bot Auth signature (#1194).
///
/// Covers: `story:8-236`, `setting:browser.access_mode`,
/// `setting:identified.signing_key`, `setting:identified.signature_agent`
#[test]
fn every_pool_session_takes_the_runs_identified_access_mode() {
    const KEY_ENV: &str = "BOT_TEST_POOL_IDENTIFIED_1194";
    const HOST: &str = "fetch-edge.test";

    let key = new_key().expect("a fresh Ed25519 key");
    let public = public_key(&key).expect("the key's public half");
    let directory = format!(
        "data:application/http-message-signatures-directory;base64,{}",
        BASE64.encode(json!({ "keys": [public] }).to_string().as_bytes())
    );

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
        command.env(KEY_ENV, key.expose_secret());
    });
    let seed = |mark: &str, label: &str| json!({ "url": proving_ground.url(HOST, &format!("/target?mark={mark}")), "label": label });

    let mut sessions = Vec::new();
    let finished = crawl_declaring(
        &mut engine,
        "pool-identified",
        &[
            seed("account-1", "account"),
            seed("public-1", "public"),
            seed("public-2", "public"),
        ],
        &json!({
            "account": { "settings": { "session": { "source": null } } },
            "public": {},
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "session": { "pool": { "max_size": 2, "max_uses": 1 } },
                "browser": { "access_mode": "identified" },
                "identified": {
                    "signing_key": format!("env:{KEY_ENV}"),
                    "signature_agent": directory,
                },
            }),
        ),
        &mut |_, handle| {
            sessions.push(handle["session"]["id"].as_str().unwrap().to_owned());
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    // `session-2` on the Run's pool is the Transport Session that fetched
    // `/robots.txt`, so the replacement browser Session after `max_uses: 1`
    // takes position 3 (`session-3`).
    assert_eq!(
        sessions,
        vec!["account.session-1", "session-1", "session-3"]
    );

    let verify_signed = |marker: &str| {
        let req = observed_with_marker(&proving_ground, HOST, marker);
        let sig = req
            .message_signature
            .as_ref()
            .unwrap_or_else(|| panic!("{marker} carried no Web Bot Auth signature"));
        assert_eq!(
            (
                &sig["verification"]["verified"],
                &sig["verification"]["key_id"]
            ),
            (&json!(true), &json!(public.kid)),
            "{marker}: {sig}"
        );
    };
    verify_signed("mark=account-1");
    verify_signed("mark=public-1");
    verify_signed("mark=public-2");
}

/// A crawl pool Session opened from a Saved identity keeps the exact same
/// `IdentityProfile`, cookie, and hosted sticky proxy binding after retirement
/// by use (`session.pool.max_uses`) in the Run's pool and after retirement by
/// age (`session.pool.max_age`) in a Label's own pool (ADR 0035; #1194).
///
/// Covers: `story:8-236`, `setting:session.source`,
/// `setting:session.pool.max_uses`, `setting:session.pool.max_age`,
/// `setting:proxy.provider`, `setting:proxy.kind`, `setting:proxy.country`,
/// `operation:session.save_identity`, `operation:page.evaluate`
#[test]
fn saved_identity_in_crawl_pool_keeps_profile_and_proxy_binding_across_use_and_age_retirement() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    // 1. Save a `stealth` identity with a hosted sticky proxy (`bright_data`
    //    residential US) and a cookie canary.
    let alice = save_identity_with(
        &fixture,
        "save-alice-1194",
        "alice",
        "alice-cookie-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );
    assert!(
        !alice.fp["ua"]
            .as_str()
            .unwrap_or_default()
            .contains("HeadlessChrome"),
        "saved stealth UA leaked HeadlessChrome: {}",
        alice.fp
    );

    // 2. Retirement by use (`max_uses: 2`) on the Run's pool in a fresh engine
    //    process, omitting `stealth.identity` so saved narrowing + seed +
    //    sticky token must round-trip through `saved-identities.sqlite`.
    let mut use_engine = engine_with_proxy(&env, &cache, &proxy_password);
    let mut use_sessions = Vec::new();
    let mut use_fps: BTreeMap<String, Value> = BTreeMap::new();
    let use_finished = crawl_declaring(
        &mut use_engine,
        "crawl-use-retire",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=use-1"), "label": "page" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=use-2"), "label": "page" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=use-3"), "label": "page" }),
        ],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true, "cdp_command_log": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "session": {
                    "source": { "kind": "saved_identity", "name": "alice" },
                    "pool": { "max_size": 2, "max_uses": 2 },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            use_sessions.push(sid);
            let marker = url.split('?').nth(1).unwrap().to_owned();
            use_fps.insert(marker, fp);
            json!({ "result": {} })
        },
    );
    assert!(use_engine.finished());

    assert_eq!(use_finished["result"]["lifecycle"], json!("finished"));
    // `session-2` on the Run's pool is the Transport Session that fetched
    // `/robots.txt`, so the replacement browser Session after `max_uses: 2`
    // takes position 3 (`session-3`).
    assert_eq!(use_sessions, vec!["session-1", "session-1", "session-3"]);
    let use_rows = pool_session_rows(&env, "crawl-use-retire");
    assert!(
        use_rows.iter().any(|(pool, pos, reason)| pool.is_empty()
            && *pos == 1
            && reason.as_deref() == Some("max_uses")),
        "expected session-1 retired by max_uses in pool_sessions: {use_rows:?}"
    );
    assert!(
        cdp_disposed_contexts(&env, "crawl-use-retire") >= 1,
        "expected retired browser context disposed in CDP trace"
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=use-1",
        &use_fps["mark=use-1"],
        &alice,
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=use-2",
        &use_fps["mark=use-2"],
        &alice,
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=use-3",
        &use_fps["mark=use-3"],
        &alice,
    );

    let use_reused: Vec<Value> = provenance_entries(&env, "crawl-use-retire")
        .into_iter()
        .filter(|e| e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice"))
        .collect();
    assert_eq!(
        use_reused.len(),
        2,
        "expected saved_identity_reused provenance for both session-1 and replacement session-3: {use_reused:?}"
    );

    // 3. Retirement by age (`max_age: 500`, `max_uses: 50`) on a Label's own
    //    pool in a fresh engine process.
    let mut age_engine = engine_with_proxy(&env, &cache, &proxy_password);
    let mut age_sessions = Vec::new();
    let mut age_fps: BTreeMap<String, Value> = BTreeMap::new();
    let age_finished = crawl_declaring(
        &mut age_engine,
        "crawl-age-retire",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=age-1"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=age-2"), "label": "account" }),
        ],
        &json!({
            "account": {
                "settings": {
                    "session": { "source": { "kind": "saved_identity", "name": "alice" } }
                }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true, "cdp_command_log": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "session": {
                    "pool": { "max_size": 1, "max_age": 500, "max_uses": 50 },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            if age_sessions.is_empty() {
                pause_past_max_age();
            }
            age_sessions.push(sid);
            let marker = url.split('?').nth(1).unwrap().to_owned();
            age_fps.insert(marker, fp);
            json!({ "result": {} })
        },
    );
    assert!(age_engine.finished());

    assert_eq!(age_finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(age_sessions, vec!["account.session-1", "account.session-2"]);
    let age_rows = pool_session_rows(&env, "crawl-age-retire");
    assert!(
        age_rows.iter().any(|(pool, pos, reason)| pool == "account"
            && *pos == 1
            && reason.as_deref() == Some("max_age")),
        "expected account.session-1 retired by max_age in pool_sessions: {age_rows:?}"
    );
    assert!(
        cdp_disposed_contexts(&env, "crawl-age-retire") >= 1,
        "expected age-retired browser context disposed in CDP trace"
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=age-1",
        &age_fps["mark=age-1"],
        &alice,
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=age-2",
        &age_fps["mark=age-2"],
        &alice,
    );

    let age_reused: Vec<Value> = provenance_entries(&env, "crawl-age-retire")
        .into_iter()
        .filter(|e| e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice"))
        .collect();
    assert_eq!(
        age_reused.len(),
        2,
        "expected saved_identity_reused provenance for both account.session-1 and account.session-2: {age_reused:?}"
    );

    let relayed_reqs = relayed(&proving_ground);
    assert!(
        direct(&proving_ground, &relayed_reqs).is_empty(),
        "no crawl request may bypass the hosted proxy"
    );
}

/// Rotating accounts through `session.pool.sources` (`[alice, bob]`) across
/// `max_uses: 1` retirements keeps each Saved identity's own distinct
/// `IdentityProfile`, cookie, and hosted sticky proxy binding when the pool
/// rotates back to it (ADR 0035; #1194).
///
/// Covers: `story:8-236`, `setting:session.pool.sources`,
/// `setting:session.pool.max_uses`, `operation:session.save_identity`,
/// `operation:page.evaluate`
#[test]
fn saved_identities_in_pool_sources_keep_their_bindings_across_account_rotation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let alice = save_identity_with(
        &fixture,
        "save-rot-alice",
        "alice",
        "rot-alice-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );
    let bob = save_identity_with(
        &fixture,
        "save-rot-bob",
        "bob",
        "rot-bob-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["edge"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );
    assert_ne!(
        alice.fp, bob.fp,
        "alice and bob must have distinct profiles"
    );
    assert_ne!(
        alice.sticky_token, bob.sticky_token,
        "alice and bob must have distinct hosted sticky tokens"
    );

    let mut engine = engine_with_proxy(&env, &cache, &proxy_password);
    let mut sessions = Vec::new();
    let mut fps: BTreeMap<String, Value> = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        "crawl-account-rotation",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=rot-1"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=rot-2"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=rot-3"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=rot-4"), "label": "account" }),
        ],
        &json!({
            "account": {
                "settings": {
                    "session": {
                        "pool": {
                            "sources": [
                                { "kind": "saved_identity", "name": "alice" },
                                { "kind": "saved_identity", "name": "bob" },
                            ]
                        }
                    }
                }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "session": { "pool": { "max_size": 1, "max_uses": 1 } },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            sessions.push(sid);
            let marker = url.split('?').nth(1).unwrap().to_owned();
            fps.insert(marker, fp);
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert_eq!(
        sessions,
        vec![
            "account.session-1",
            "account.session-2",
            "account.session-3",
            "account.session-4",
        ]
    );
    let rows = pool_session_rows(&env, "crawl-account-rotation");
    let retired_by_use: Vec<i64> = rows
        .iter()
        .filter(|(pool, _, reason)| pool == "account" && reason.as_deref() == Some("max_uses"))
        .map(|(_, pos, _)| *pos)
        .collect();
    assert_eq!(retired_by_use, vec![1, 2, 3], "pool_sessions: {rows:?}");

    // Round 1: alice, bob; Round 2 after retirement: alice again, bob again.
    assert_matches_baseline(&proving_ground, "mark=rot-1", &fps["mark=rot-1"], &alice);
    assert_matches_baseline(&proving_ground, "mark=rot-2", &fps["mark=rot-2"], &bob);
    assert_matches_baseline(&proving_ground, "mark=rot-3", &fps["mark=rot-3"], &alice);
    assert_matches_baseline(&proving_ground, "mark=rot-4", &fps["mark=rot-4"], &bob);
}

/// Reusing a Saved identity in a crawl pool under contradicting Access mode
/// (`stealth` <-> `standard`, on both `fetch.tier: "browser"` and default
/// `fetch.tier: "auto"`) or contradicting proxy bindings (direct <-> proxy,
/// hosted provider/kind/country) fails on attempt 1 with
/// `saved_identity_mismatch` naming `name`, `field`, `expected`, and `actual`,
/// sends nothing to the site, and isolates a mismatched Label pool from an
/// anonymous sibling Label in the same crawl (ADR 0035; #1194).
///
/// Covers: `story:8-236`, `error:saved_identity_mismatch`,
/// `operation:session.save_identity`, `operation:run.outcomes`
#[test]
fn saved_identity_reused_under_contradicting_crawl_settings_fails_with_saved_identity_mismatch() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let fixtures = proving_ground.description().fixtures;
    let proxy_password = fixtures.proxy_credentials.password.clone();
    let open_proxy = fixtures.proxies["open"].clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    // Save three baseline identities once: stealth direct, standard direct,
    // and stealth hosted (`bright_data` residential US).
    let _stealth_direct = save_identity_with(
        &fixture,
        "save-mm-stealth-direct",
        "mm-stealth-direct",
        "mm-cookie-sd",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
        }),
        false,
    );
    let _standard_direct = save_identity_with(
        &fixture,
        "save-mm-standard-direct",
        "mm-standard-direct",
        "mm-cookie-std",
        &json!({ "browser": { "access_mode": "standard" } }),
        false,
    );
    let _stealth_hosted = save_identity_with(
        &fixture,
        "save-mm-stealth-hosted",
        "mm-stealth-hosted",
        "mm-cookie-sh",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );

    let account_label = |name: &str| {
        json!({
            "account": {
                "settings": { "session": { "source": { "kind": "saved_identity", "name": name } } }
            }
        })
    };

    // 1. Access mode mismatch: stealth saved under standard crawl (browser tier).
    assert_crawl_mismatch(
        &fixture,
        "mm-stealth-as-standard-browser",
        "mark=mm-1",
        &account_label("mm-stealth-direct"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "standard" },
        }),
        &MismatchExpectation {
            name: "mm-stealth-direct",
            field: "access_mode",
            expected_substr: "stealth",
            actual_substr: "standard",
        },
    );

    // 2. Access mode mismatch under default `fetch.tier: "auto"`.
    assert_crawl_mismatch(
        &fixture,
        "mm-stealth-as-standard-auto",
        "mark=mm-2",
        &account_label("mm-stealth-direct"),
        &json!({
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "standard" },
        }),
        &MismatchExpectation {
            name: "mm-stealth-direct",
            field: "access_mode",
            expected_substr: "stealth",
            actual_substr: "standard",
        },
    );

    // 3. Access mode mismatch: standard saved under stealth crawl.
    assert_crawl_mismatch(
        &fixture,
        "mm-standard-as-stealth",
        "mark=mm-3",
        &account_label("mm-standard-direct"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
        }),
        &MismatchExpectation {
            name: "mm-standard-direct",
            field: "access_mode",
            expected_substr: "standard",
            actual_substr: "stealth",
        },
    );

    // 4. Proxy mismatch: direct saved identity reused through proxy.server.
    assert_crawl_mismatch(
        &fixture,
        "mm-direct-as-proxy",
        "mark=mm-4",
        &account_label("mm-standard-direct"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "proxy": { "server": format!("http://{open_proxy}") },
        }),
        &MismatchExpectation {
            name: "mm-standard-direct",
            field: "proxy",
            expected_substr: "direct",
            actual_substr: &open_proxy,
        },
    );

    // 5. Proxy mismatch: hosted saved identity reused with direct egress.
    assert_crawl_mismatch(
        &fixture,
        "mm-hosted-as-direct",
        "mark=mm-5",
        &account_label("mm-stealth-hosted"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
        }),
        &MismatchExpectation {
            name: "mm-stealth-hosted",
            field: "proxy",
            expected_substr: "provider=bright_data",
            actual_substr: "direct",
        },
    );

    // 6. Proxy mismatch: hosted saved identity reused with another provider.
    assert_crawl_mismatch(
        &fixture,
        "mm-hosted-wrong-provider",
        "mark=mm-6",
        &account_label("mm-stealth-hosted"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "oxylabs", "kind": "residential", "country": "US" },
        }),
        &MismatchExpectation {
            name: "mm-stealth-hosted",
            field: "proxy",
            expected_substr: "provider=bright_data",
            actual_substr: "provider=oxylabs",
        },
    );

    // 7. Proxy mismatch: hosted saved identity reused with another proxy kind.
    assert_crawl_mismatch(
        &fixture,
        "mm-hosted-wrong-kind",
        "mark=mm-7",
        &account_label("mm-stealth-hosted"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "bright_data", "kind": "datacenter", "country": "US" },
        }),
        &MismatchExpectation {
            name: "mm-stealth-hosted",
            field: "proxy",
            expected_substr: "kind=residential",
            actual_substr: "kind=datacenter",
        },
    );

    // 8. Proxy mismatch: hosted saved identity reused with another country.
    assert_crawl_mismatch(
        &fixture,
        "mm-hosted-wrong-country",
        "mark=mm-8",
        &account_label("mm-stealth-hosted"),
        &json!({
            "fetch": { "tier": "browser" },
            "crawl": { "retry": { "max": 2 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "DE" },
        }),
        &MismatchExpectation {
            name: "mm-stealth-hosted",
            field: "proxy",
            expected_substr: "country=US",
            actual_substr: "country=DE",
        },
    );

    // 9. Mixed-Label crawl: a mismatched Label pool (`account`) fails with
    //    `saved_identity_mismatch` while a sibling Label (`public`) on the
    //    Run's pool still succeeds.
    let mut mixed_engine = fixture.engine();
    let mut handled_labels = Vec::new();
    let mixed_finished = crawl_declaring(
        &mut mixed_engine,
        "mm-mixed-labels",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=mm-9-account"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=mm-9-public"), "label": "public" }),
        ],
        &json!({
            "account": {
                "settings": {
                    "session": { "source": { "kind": "saved_identity", "name": "mm-stealth-direct" } }
                }
            },
            "public": {},
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "crawl": { "retry": { "max": 1 } },
                "browser": { "access_mode": "standard" },
            }),
        ),
        &mut |_, handle| {
            handled_labels.push(
                handle["crawl_request"]["label"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
            json!({ "result": {} })
        },
    );
    assert_eq!(mixed_finished["result"]["lifecycle"], json!("finished"));
    let mixed_outcomes = mixed_engine.call(
        "outcomes",
        "run.outcomes",
        &json!({ "run_id": "mm-mixed-labels" }),
        &mut |_| None,
    );
    assert!(mixed_engine.finished());

    assert_eq!(handled_labels, vec!["public"]);
    let outcomes = mixed_outcomes["result"]["outcomes"].as_array().unwrap();
    let account_outcome = outcomes
        .iter()
        .find(|o| o["request"]["label"] == json!("account"))
        .expect("account outcome");
    let public_outcome = outcomes
        .iter()
        .find(|o| o["request"]["label"] == json!("public"))
        .expect("public outcome");
    assert_outcome_is_mismatch(
        account_outcome,
        "mm-mixed-labels/account",
        &MismatchExpectation {
            name: "mm-stealth-direct",
            field: "access_mode",
            expected_substr: "stealth",
            actual_substr: "standard",
        },
    );
    assert_eq!(
        public_outcome["kind"],
        json!("succeeded"),
        "{mixed_outcomes}"
    );
    assert!(
        !proving_ground
            .received_requests()
            .unwrap()
            .every()
            .any(|req| req.target.contains("mark=mm-9-account")),
        "mismatched account URL must not reach site"
    );
}

/// Asserts that `relays_for(proving_ground, marker)` used `baseline`'s exact
/// hosted sticky proxy username, sticky token, provider, country, and exit.
fn assert_matches_hosted_proxy(
    proving_ground: &ProvingGround,
    marker: &str,
    baseline: &SavedBaseline,
) {
    let expected_user = baseline
        .sticky_username
        .as_deref()
        .expect("baseline has sticky username");
    let expected_tok = baseline
        .sticky_token
        .as_deref()
        .expect("baseline has sticky token");
    let expected_exit = baseline.exit.as_deref().expect("baseline has sticky exit");
    let relays = relays_for(proving_ground, marker);
    assert!(
        !relays.is_empty(),
        "expected hosted proxy relay at {marker}"
    );
    let relay = &relays[0];
    assert_eq!(
        relay["username"].as_str(),
        Some(expected_user),
        "hosted sticky username drifted at {marker}: {relay}"
    );
    assert_eq!(
        relay["sticky"]["session"].as_str(),
        Some(expected_tok),
        "hosted sticky session token drifted at {marker}: {relay}"
    );
    assert_eq!(
        relay["sticky"]["provider"],
        json!("bright_data"),
        "hosted provider drifted at {marker}: {relay}"
    );
    assert!(
        relay["sticky"]["country"]
            .as_str()
            .is_some_and(|c| c.eq_ignore_ascii_case("us")),
        "hosted country drifted at {marker}: {relay}"
    );
    assert_eq!(
        relay["exit"].as_str(),
        Some(expected_exit),
        "hosted exit drifted at {marker}: {relay}"
    );
}

/// B1: Proxy-tier escalation on a 403 (`access.test/corpus/ip-block`) never
/// overrides a Saved identity's pinned proxy tier — neither on a same-pool 403
/// nor when a sibling Label (`public`) climbs `access.test` from `residential`
/// to `mobile` (ADRs 0021 and 0035; #1194).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:proxy.provider`,
/// `setting:proxy.kind`, `operation:session.save_identity`, `operation:page.evaluate`
#[test]
fn saved_identity_pool_keeps_proxy_binding_across_same_pool_and_cross_label_403_escalation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let alice = save_identity_with(
        &fixture,
        "save-b1-alice",
        "alice-b1",
        "b1-alice-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );

    // 1. Same-pool 403 on a Saved-identity pool retires the blocked Session
    //    without climbing `access.test` from `residential` to `mobile`, so the
    //    follow-up request on `access.test` keeps `alice-b1`'s exact sticky
    //    residential proxy and Identity profile (no `saved_identity_mismatch`).
    let mut same_engine = fixture.engine();
    let mut same_handled: Vec<(String, String, Value)> = Vec::new();
    let same_finished = crawl_declaring(
        &mut same_engine,
        "crawl-b1-same-pool",
        &[
            json!({
                "url": proving_ground.url("access.test", "/corpus/ip-block?mark=b1-same-403"),
                "label": "account",
            }),
            json!({
                "url": proving_ground.url("access.test", "/corpus/article?mark=b1-same-ok"),
                "label": "account",
            }),
        ],
        &json!({
            "account": {
                "settings": {
                    "session": { "source": { "kind": "saved_identity", "name": "alice-b1" } }
                }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": { "pool": { "max_size": 1 } },
                "crawl": { "retry": { "max": 0 } },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            same_handled.push((sid, url, fp));
            json!({ "result": {} })
        },
    );
    assert_eq!(same_finished["result"]["lifecycle"], json!("finished"));
    assert!(same_engine.finished());

    assert_eq!(same_handled.len(), 1, "same-pool handled: {same_handled:?}");
    assert_eq!(same_handled[0].0, "account.session-2");
    assert!(same_handled[0].1.contains("mark=b1-same-ok"));
    assert_eq!(same_handled[0].2, alice.fp);
    assert_matches_hosted_proxy(&proving_ground, "mark=b1-same-ok", &alice);
    let same_rows = pool_session_rows(&env, "crawl-b1-same-pool");
    assert!(
        same_rows.iter().any(|(pool, pos, reason)| pool == "account"
            && *pos == 1
            && reason.as_deref() == Some("blocked")),
        "expected account.session-1 retired as blocked: {same_rows:?}"
    );
    let same_tiers: Vec<(String, String)> = {
        let conn = crate::run_file(&env, "crawl-b1-same-pool");
        let mut stmt = conn
            .prepare_cached("SELECT domain_key, proxy_tier FROM pool_tiers")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(
        same_tiers.iter().all(|(_, tier)| tier != "mobile"),
        "Saved-identity pool 403 must not escalate pool_tiers to mobile: {same_tiers:?}"
    );

    // 2. Cross-Label 403: `public` (Run pool) hits `/corpus/ip-block` and
    //    escalates `access.test` from `residential` to `mobile`, while
    //    `account` (Saved identity `alice-b1`) stays pinned on `residential`
    //    and succeeds on `access.test` without `saved_identity_mismatch`.
    let mut cross_engine = fixture.engine();
    let mut cross_handled: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let cross_finished = crawl_declaring(
        &mut cross_engine,
        "crawl-b1-cross-label",
        &[
            json!({
                "url": proving_ground.url("access.test", "/corpus/ip-block?mark=b1-cross-403"),
                "label": "public",
            }),
            json!({
                "url": proving_ground.url("access.test", "/corpus/article?mark=b1-cross-pub"),
                "label": "public",
            }),
            json!({
                "url": proving_ground.url("access.test", "/corpus/article?mark=b1-cross-acct"),
                "label": "account",
            }),
        ],
        &json!({
            "public": {},
            "account": {
                "settings": {
                    "session": { "source": { "kind": "saved_identity", "name": "alice-b1" } }
                }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": { "pool": { "max_size": 1 } },
                "crawl": { "retry": { "max": 0 } },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            let marker = url.split('?').nth(1).unwrap().to_owned();
            cross_handled.insert(marker, (sid, fp));
            json!({ "result": {} })
        },
    );
    assert_eq!(cross_finished["result"]["lifecycle"], json!("finished"));
    assert!(cross_engine.finished());

    assert!(
        cross_handled.contains_key("mark=b1-cross-pub"),
        "expected public follow-up handled: {cross_handled:?}"
    );
    assert!(
        cross_handled.contains_key("mark=b1-cross-acct"),
        "expected Saved-identity account handled after cross-Label 403: {cross_handled:?}"
    );
    // Verify `public` genuinely escalated `access.test` to `mobile`!
    let pub_relays = relays_for(&proving_ground, "mark=b1-cross-pub");
    assert!(
        pub_relays.iter().any(|relay| relay["username"]
            .as_str()
            .is_some_and(|u| u.contains("-zone-mobile"))),
        "expected public follow-up on escalated mobile zone: {pub_relays:?}"
    );
    // Verify `account` stayed pinned to `alice-b1`'s residential sticky proxy & profile!
    assert_eq!(cross_handled["mark=b1-cross-acct"].1, alice.fp);
    assert_matches_hosted_proxy(&proving_ground, "mark=b1-cross-acct", &alice);
}

/// B2: Forced `fetch.tier: "http"` on a Saved-identity pool never silently
/// bypasses the Saved identity onto raw `reqwest` Transport: matching crawl
/// settings preserve cookies, HTTP User-Agent, and hosted sticky proxy binding
/// (both with `consent.handling: "off"` and default wall-probe handling), and
/// contradicting `browser.access_mode` or direct egress raises
/// `saved_identity_mismatch` with zero requests reaching the site (ADRs 0020
/// and 0035; #1194).
///
/// Covers: `story:8-236`, `setting:fetch.tier`, `setting:session.source`,
/// `error:saved_identity_mismatch`, `operation:session.save_identity`
#[test]
fn saved_identity_under_forced_http_tier_preserves_binding_and_refuses_mismatch() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let alice = save_identity_with(
        &fixture,
        "save-b2-alice",
        "alice-b2",
        "b2-alice-http-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );

    let account_label = json!({
        "account": {
            "settings": {
                "session": { "source": { "kind": "saved_identity", "name": "alice-b2" } }
            }
        }
    });

    // 1. Matching forced `fetch.tier: "http"` with `consent.handling: "off"`
    //    (pure `AttemptPlan::On(forced Http)` path — no `ForcedProbe`).
    let mut http_engine = fixture.engine();
    let mut handled_tiers: Vec<(String, Value)> = Vec::new();
    let finished = crawl_declaring(
        &mut http_engine,
        "crawl-b2-http-match",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=b2-match-1"), "label": "account" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=b2-match-2"), "label": "account" }),
        ],
        &account_label,
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "consent": { "handling": "off" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": { "pool": { "max_size": 1 } },
            }),
        ),
        &mut |_, handle| {
            handled_tiers.push((
                handle["crawl_request"]["url"].as_str().unwrap().to_owned(),
                handle["tier"].clone(),
            ));
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(http_engine.finished());
    assert_eq!(handled_tiers.len(), 2, "handled: {handled_tiers:?}");
    assert!(
        handled_tiers.iter().all(|(_, tier)| tier == &json!("http")),
        "expected handler tier `http`: {handled_tiers:?}"
    );
    let assert_http_match = |marker: &str| {
        let req = observed_with_marker(&proving_ground, "scope.test", marker);
        assert!(
            header_of(&req, "cookie").is_some_and(|c| c.contains(&alice.cookie)),
            "forced http must carry Saved identity cookie at {marker}: {:?}",
            header_of(&req, "cookie")
        );
        assert_eq!(
            header_of(&req, "user-agent"),
            Some(alice.http_ua.as_str()),
            "forced http must carry Saved identity UA at {marker}"
        );
        assert_matches_hosted_proxy(&proving_ground, marker, &alice);
    };
    assert_http_match("mark=b2-match-1");
    assert_http_match("mark=b2-match-2");
    let reused: Vec<Value> = provenance_entries(&env, "crawl-b2-http-match")
        .into_iter()
        .filter(|e| e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice-b2"))
        .collect();
    assert_eq!(
        reused.len(),
        1,
        "expected saved_identity_reused provenance under forced http: {reused:?}"
    );

    // 1b. Matching forced `fetch.tier: "http"` with default consent handling
    //     (`ForcedProbe` path) also routes through the Saved identity browser
    //     Session without bypassing onto raw transport.
    let mut probe_engine = fixture.engine();
    let probe_finished = crawl_declaring(
        &mut probe_engine,
        "crawl-b2-http-probe-match",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=b2-probe-1"), "label": "account" }),
        ],
        &account_label,
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": { "pool": { "max_size": 1 } },
            }),
        ),
        &mut |_, _| json!({ "result": {} }),
    );
    assert_eq!(probe_finished["result"]["lifecycle"], json!("finished"));
    assert!(probe_engine.finished());
    let probe_req = observed_with_marker(&proving_ground, "scope.test", "mark=b2-probe-1");
    assert!(
        header_of(&probe_req, "cookie").is_some_and(|c| c.contains(&alice.cookie)),
        "forced http with default wall probe must carry Saved identity cookie: {:?}",
        header_of(&probe_req, "cookie")
    );
    assert_matches_hosted_proxy(&proving_ground, "mark=b2-probe-1", &alice);

    // 2. Contradicting `browser.access_mode: "standard"` under forced
    //    `fetch.tier: "http"` + `consent.handling: "off"` fails with
    //    `saved_identity_mismatch` and sends zero requests to the site.
    assert_crawl_mismatch(
        &fixture,
        "crawl-b2-http-mm-mode",
        "mark=b2-mm-mode",
        &account_label,
        &json!({
            "fetch": { "tier": "http" },
            "consent": { "handling": "off" },
            "crawl": { "retry": { "max": 1 } },
            "browser": { "access_mode": "standard" },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        &MismatchExpectation {
            name: "alice-b2",
            field: "access_mode",
            expected_substr: "stealth",
            actual_substr: "standard",
        },
    );

    // 3. Contradicting direct egress (no proxy) under forced `fetch.tier: "http"`
    //    + `consent.handling: "off"` fails with `saved_identity_mismatch` and
    //    sends zero requests to the site.
    assert_crawl_mismatch(
        &fixture,
        "crawl-b2-http-mm-direct",
        "mark=b2-mm-direct",
        &account_label,
        &json!({
            "fetch": { "tier": "http" },
            "consent": { "handling": "off" },
            "crawl": { "retry": { "max": 1 } },
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": { "fingerprint_method": "basic", "human_input": false },
        }),
        &MismatchExpectation {
            name: "alice-b2",
            field: "proxy",
            expected_substr: "provider=bright_data",
            actual_substr: "direct",
        },
    );
}

/// B3: A Label declaring `secrets.placeholders` or `session.http_credentials`
/// without setting `session.source` or `session.pool.sources` gets its own
/// isolated Session pool while inheriting the Run's Saved identity (keeping
/// its Identity profile, cookie, and hosted sticky proxy), whereas an explicit
/// `session.source: null` Label still opens fresh without the Run's cookies
/// (ADRs 0035, 0092 and 0093; #1194).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:secrets.placeholders`,
/// `setting:session.http_credentials`, `operation:session.save_identity`
#[test]
fn label_declaring_secrets_placeholders_inherits_run_saved_identity() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let alice = save_identity_with(
        &fixture,
        "save-b3-alice",
        "alice-b3",
        "b3-alice-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );

    let password = proxy_password.clone();
    let mut engine = attached_with(&env, Some(Duration::from_secs(90)), |command| {
        command.env(BROWSERS_PATH_VARIABLE, &cache);
        command.env(PASSWORD_VARIABLE, &password);
        command.env("B3_TEST_SECRET_TOKEN", "s3cr3t-b3-val");
    });

    let mut seen: BTreeMap<String, (String, Value)> = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        "crawl-b3-secrets-inherit",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=b3-secret"), "label": "secret_lbl" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=b3-creds"), "label": "creds_lbl" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=b3-fresh"), "label": "fresh_lbl" }),
        ],
        &json!({
            "secret_lbl": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_tok": {
                                "reference": "env:B3_TEST_SECRET_TOKEN",
                                "domains": ["scope.test"],
                            }
                        }
                    }
                }
            },
            "creds_lbl": {
                "settings": {
                    "session": {
                        "http_credentials": [{
                            "domains": ["scope.test"],
                            "username": "b3-user",
                            "password": "env:B3_TEST_SECRET_TOKEN",
                        }]
                    }
                }
            },
            "fresh_lbl": {
                "settings": { "session": { "source": null } }
            },
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": {
                    "source": { "kind": "saved_identity", "name": "alice-b3" },
                    "pool": { "max_size": 1 },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            let marker = url.split('?').nth(1).unwrap().to_owned();
            seen.insert(marker, (sid, fp));
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(engine.finished());

    assert_eq!(seen["mark=b3-secret"].0, "secret_lbl.session-1");
    assert_eq!(seen["mark=b3-creds"].0, "creds_lbl.session-1");
    assert_eq!(seen["mark=b3-fresh"].0, "fresh_lbl.session-1");
    assert_matches_baseline(
        &proving_ground,
        "mark=b3-secret",
        &seen["mark=b3-secret"].1,
        &alice,
    );
    assert_matches_baseline(
        &proving_ground,
        "mark=b3-creds",
        &seen["mark=b3-creds"].1,
        &alice,
    );
    let fresh_req = observed_with_marker(&proving_ground, "scope.test", "mark=b3-fresh");
    assert!(
        header_of(&fresh_req, "cookie").is_none_or(|c| !c.contains(&alice.cookie)),
        "explicit session.source: null Label must not inherit Run Saved identity cookie: {:?}",
        header_of(&fresh_req, "cookie")
    );
    let reused_sessions: BTreeSet<String> = provenance_entries(&env, "crawl-b3-secrets-inherit")
        .into_iter()
        .filter(|e| e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice-b3"))
        .filter_map(|e| e["session_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        reused_sessions.len(),
        2,
        "expected saved_identity_reused for both inheriting Labels (and not fresh_lbl): {reused_sessions:?}"
    );
}

/// B4: A missing (`saved_identity_not_found`) or mismatched
/// (`saved_identity_mismatch`) Saved identity in `session.pool.sources` retires
/// its broken pool Session (`retired_because = "source_unavailable"`) instead
/// of poisoning the pool slot for `max_uses` consecutive failures, so the pool
/// rotates cleanly to the next valid Saved identity (`bob-3`) (ADR 0035; #1194).
///
/// Covers: `story:8-236`, `setting:session.pool.sources`,
/// `error:saved_identity_not_found`, `error:saved_identity_mismatch`,
/// `operation:session.save_identity`, `operation:run.outcomes`
#[test]
fn broken_saved_identity_in_pool_sources_retires_and_rotates_to_next_valid_source() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let bob3 = save_identity_with(
        &fixture,
        "save-b4-bob3",
        "bob-3",
        "b4-bob3-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["edge"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );
    let _wrong_mode = save_identity_with(
        &fixture,
        "save-b4-wrong",
        "wrong-mode-alice",
        "b4-wrong-1194",
        &json!({ "browser": { "access_mode": "standard" } }),
        false,
    );

    let assert_broken_source_rotates = |run_id: &str,
                                        broken_name: &str,
                                        expected_code: &str,
                                        prefix: &str| {
        let mut engine = fixture.engine();
        let mut handled: Vec<(String, String, Value)> = Vec::new();
        let finished = crawl_declaring(
            &mut engine,
            run_id,
            &[
                json!({ "url": proving_ground.url("scope.test", &format!("/?mark={prefix}-1")), "label": "account" }),
                json!({ "url": proving_ground.url("scope.test", &format!("/?mark={prefix}-2")), "label": "account" }),
                json!({ "url": proving_ground.url("scope.test", &format!("/?mark={prefix}-3")), "label": "account" }),
            ],
            &json!({
                "account": {
                    "settings": {
                        "session": {
                            "pool": {
                                "sources": [
                                    { "kind": "saved_identity", "name": broken_name },
                                    { "kind": "saved_identity", "name": "bob-3" },
                                ]
                            }
                        }
                    }
                }
            }),
            &settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "browser" },
                    "browser": { "access_mode": "stealth", "headless": true },
                    "stealth": { "fingerprint_method": "basic", "human_input": false },
                    "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                    "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                    "session": { "pool": { "max_size": 1, "max_uses": 5 } },
                    "crawl": { "retry": { "max": 0 } },
                }),
            ),
            &mut |inside, handle| {
                let sid = handle["session"]["id"].as_str().unwrap().to_owned();
                let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
                let fp = inside.call(
                    "page.evaluate",
                    &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
                )["result"]["value"]
                    .clone();
                handled.push((sid, url, fp));
                json!({ "result": {} })
            },
        );
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        let outcomes = engine.call(
            "outcomes",
            "run.outcomes",
            &json!({ "run_id": run_id }),
            &mut |_| None,
        );
        assert!(engine.finished());

        let list = outcomes["result"]["outcomes"].as_array().unwrap();
        let failed_one = list
            .iter()
            .find(|o| {
                o["request"]["url"]
                    .as_str()
                    .is_some_and(|u| u.contains(&format!("mark={prefix}-1")))
            })
            .expect("first request outcome");
        assert_eq!(failed_one["kind"], json!("failed"), "{outcomes}");
        assert_eq!(
            failed_one["error"]["code"],
            json!(expected_code),
            "{outcomes}"
        );

        assert_eq!(handled.len(), 2, "{run_id} handled: {handled:?}");
        assert_eq!(handled[0].0, "account.session-2");
        assert_eq!(handled[1].0, "account.session-2");
        assert_matches_baseline(
            &proving_ground,
            &format!("mark={prefix}-2"),
            &handled[0].2,
            &bob3,
        );
        assert_matches_baseline(
            &proving_ground,
            &format!("mark={prefix}-3"),
            &handled[1].2,
            &bob3,
        );

        let rows = pool_session_rows(&env, run_id);
        assert!(
            rows.iter().any(|(pool, pos, reason)| pool == "account"
                && *pos == 1
                && reason.as_deref() == Some("source_unavailable")),
            "expected broken account.session-1 retired with source_unavailable ({run_id}): {rows:?}"
        );
    };

    assert_broken_source_rotates(
        "crawl-b4-missing",
        "ghost-alice",
        "saved_identity_not_found",
        "b4-miss",
    );
    assert_broken_source_rotates(
        "crawl-b4-mismatch",
        "wrong-mode-alice",
        "saved_identity_mismatch",
        "b4-mm",
    );
}

/// B5: A Run-level Saved identity with `session.pool.max_size: 1`,
/// `max_uses: 2`, and default `site_preferences.respect_robots_txt: true` does
/// not let the `robots.txt` transport draw evict `session-1` with `pool_full`:
/// `session-1` serves requests 1 and 2 before rotating cleanly by `max_uses`
/// to `session-2` on request 3, while keeping `alice-b5`'s Identity profile,
/// cookie, and hosted sticky proxy (ADRs 0035 and 0086; #1194).
///
/// Covers: `story:8-236`, `setting:session.source`, `setting:session.pool.max_size`,
/// `setting:session.pool.max_uses`, `operation:session.save_identity`
#[test]
fn run_saved_identity_with_max_size_one_and_default_robots_txt_reuses_session_before_rotating() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&hosted_proxy_configuration(&proving_ground));
    let proxy_password = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();
    let cache = browser_cache(&env).expect("Playwright's Chrome for Testing is installed");
    let fixture = ProxyFixture {
        env: &env,
        proving_ground: &proving_ground,
        cache: &cache,
        proxy_password: &proxy_password,
    };

    let alice = save_identity_with(
        &fixture,
        "save-b5-alice",
        "alice-b5",
        "b5-alice-1194",
        &json!({
            "browser": { "access_mode": "stealth", "headless": true },
            "stealth": {
                "fingerprint_method": "basic",
                "human_input": false,
                "identity": { "device": ["desktop"], "brand": ["chrome"] },
            },
            "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
        }),
        true,
    );

    let mut engine = fixture.engine();
    let mut sessions = Vec::new();
    let mut fps: BTreeMap<String, Value> = BTreeMap::new();
    let finished = crawl_declaring(
        &mut engine,
        "crawl-b5-max-size-1",
        &[
            json!({ "url": proving_ground.url("scope.test", "/?mark=b5-1"), "label": "page" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=b5-2"), "label": "page" }),
            json!({ "url": proving_ground.url("scope.test", "/?mark=b5-3"), "label": "page" }),
        ],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "browser" },
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "fingerprint_method": "basic", "human_input": false },
                "proxy": { "provider": "bright_data", "kind": "residential", "country": "US" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": {
                    "source": { "kind": "saved_identity", "name": "alice-b5" },
                    "pool": { "max_size": 1, "max_uses": 2 },
                },
            }),
        ),
        &mut |inside, handle| {
            let sid = handle["session"]["id"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let fp = inside.call(
                "page.evaluate",
                &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
            )["result"]["value"]
                .clone();
            sessions.push(sid);
            let marker = url.split('?').nth(1).unwrap().to_owned();
            fps.insert(marker, fp);
            json!({ "result": {} })
        },
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(engine.finished());

    assert_eq!(sessions, vec!["session-1", "session-1", "session-2"]);
    let rows = pool_session_rows(&env, "crawl-b5-max-size-1");
    assert_eq!(
        rows,
        vec![
            (String::new(), 1, Some("max_uses".to_owned())),
            (String::new(), 2, None),
        ],
        "expected zero pool_full evictions under max_size: 1 with default robots.txt: {rows:?}"
    );
    assert_matches_baseline(&proving_ground, "mark=b5-1", &fps["mark=b5-1"], &alice);
    assert_matches_baseline(&proving_ground, "mark=b5-2", &fps["mark=b5-2"], &alice);
    assert_matches_baseline(&proving_ground, "mark=b5-3", &fps["mark=b5-3"], &alice);
    let reused: Vec<Value> = provenance_entries(&env, "crawl-b5-max-size-1")
        .into_iter()
        .filter(|e| e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice-b5"))
        .collect();
    assert_eq!(
        reused.len(),
        2,
        "expected saved_identity_reused provenance for session-1 and replacement session-2: {reused:?}"
    );
    let relayed_reqs = relayed(&proving_ground);
    assert!(
        relayed_reqs
            .iter()
            .any(|(_, target)| target == "/robots.txt"),
        "expected default robots.txt fetched through proxy: {relayed_reqs:?}"
    );
    assert!(
        direct(&proving_ground, &relayed_reqs).is_empty(),
        "no request (including robots.txt) may bypass the hosted proxy"
    );
}

/// Saves a direct-egress (no proxy) Saved identity on `tiers.test` with
/// `sid_1194=<cookie>`, returning its browser `IdentityProfile` and HTTP
/// `User-Agent`.
fn save_direct_identity_on_tiers(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    cache: &Path,
    run_id: &str,
    name: &str,
    cookie: &str,
) -> SavedBaseline {
    let mut engine = engine_on(env, cache);
    let run_settings = settings(
        proving_ground,
        &json!({
            "browser": { "access_mode": "standard", "headless": true },
        }),
    );
    let started = engine.call(
        "start",
        "run.start",
        &json!({ "run_id": run_id, "settings": run_settings }),
        &mut |_| None,
    );
    assert!(
        started.get("result").is_some(),
        "run.start failed: {started}"
    );

    let session_id = engine.call(
        "new_session",
        "run.new_session",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    )["result"]["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();
    let page_id = engine.call(
        "new_page",
        "session.new_page",
        &json!({ "session_id": session_id }),
        &mut |_| None,
    )["result"]["page_id"]
        .as_str()
        .expect("page_id")
        .to_owned();

    let seed_url = proving_ground.url("tiers.test", &format!("/blog/0?mark=save-{name}-seed"));
    let nav1 = engine.call(
        "goto_seed",
        "page.goto",
        &json!({ "page_id": page_id, "url": seed_url }),
        &mut |_| None,
    );
    assert!(
        nav1.get("result").is_some(),
        "page.goto seed failed: {nav1}"
    );

    let set_cookie = engine.call(
        "set_cookie",
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "(tok) => { document.cookie = 'sid_1194=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; return true; }",
            "arg": cookie,
        }),
        &mut |_| None,
    );
    assert!(
        set_cookie.get("result").is_some(),
        "set_cookie failed: {set_cookie}"
    );

    let fp = engine.call(
        "read_fp",
        "page.evaluate",
        &json!({ "page_id": page_id, "function": READ_FP_JS }),
        &mut |_| None,
    )["result"]["value"]
        .clone();
    assert!(fp["ua"].is_string(), "missing fp.ua: {fp}");

    let check_marker = format!("mark=save-{name}-check");
    let check_url = proving_ground.url("tiers.test", &format!("/blog/0?{check_marker}"));
    let nav2 = engine.call(
        "goto_check",
        "page.goto",
        &json!({ "page_id": page_id, "url": check_url }),
        &mut |_| None,
    );
    assert!(
        nav2.get("result").is_some(),
        "page.goto check failed: {nav2}"
    );

    let saved = engine.call(
        "save",
        "session.save_identity",
        &json!({ "session_id": session_id, "name": name }),
        &mut |_| None,
    );
    assert_eq!(saved["result"]["name"], json!(name), "{saved}");

    let finished = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |_| None,
    );
    assert!(finished.get("result").is_some(), "{finished}");
    assert!(engine.finished());

    let req = observed_with_marker(proving_ground, "tiers.test", &check_marker);
    let http_ua = header_of(&req, "user-agent")
        .expect("check request carried User-Agent")
        .to_owned();
    assert!(
        header_of(&req, "cookie").is_some_and(|c| c.contains(cookie)),
        "expected seeded cookie on check request: {:?}",
        header_of(&req, "cookie")
    );

    SavedBaseline {
        fp,
        http_ua,
        cookie: cookie.to_owned(),
        sticky_username: None,
        sticky_token: None,
        exit: None,
    }
}

/// Asserts that starting a crawl forcing `fetch.tier: "light_browser"` on a
/// Saved-identity pool fails at `crawl.start` with `setting_not_applicable`
/// naming `fetch.tier` and sends zero requests to `tiers.test`.
fn assert_forced_light_refused(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    cache: &Path,
    run_id: &str,
    marker: &str,
    run_settings: &Value,
    labels: &Value,
) {
    let mut engine = engine_on(env, cache);
    let refused = engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [{
                "url": proving_ground.url("tiers.test", &format!("/blog/1?{marker}")),
                "label": "account",
            }],
            "labels": labels,
            "settings": settings(proving_ground, run_settings),
        }),
        &mut |_| None,
    );
    assert!(engine.finished());
    let data = &refused["error"]["data"];
    assert_eq!(
        (&data["code"], &data["key"], &data["layer"]),
        (
            &json!("setting_not_applicable"),
            &json!("fetch.tier"),
            &json!("run")
        ),
        "{run_id}: expected setting_not_applicable on fetch.tier: {refused}"
    );
    assert!(
        !proving_ground
            .received_requests()
            .unwrap()
            .every()
            .any(|req| req.target.contains(marker)),
        "{run_id}: refused forced light_browser must send zero requests to tiers.test"
    );
}

/// R2-B1: A direct-egress Saved identity with `fetch.light_browser: true` never
/// leaks through Lightpanda (`source: Some(None)`):
/// 1. Forcing `fetch.tier: "light_browser"` at the Run or Label level on a
///    Saved-identity pool is refused at `crawl.start` with
///    `setting_not_applicable` naming `fetch.tier`, sending zero requests to
///    the site.
/// 2. Under `fetch.tier: "auto"` with `fetch.light_browser: true`, the
///    Saved-identity Label (`account`) skips `light_sampled`, sends zero
///    Lightpanda requests, learns `browser` on script-rendered `/blog/*`,
///    keeps its Saved identity cookie, Identity profile, and
///    `saved_identity_reused` Provenance on every request — while a sibling
///    non-login Label (`public`, `session.source: null`) in the same Run still
///    probes and learns `light_browser` on Lightpanda (ADRs 0020, 0035 and
///    0056; #1194).
///
/// Covers: `story:8-236`, `setting:fetch.light_browser`, `setting:fetch.tier`,
/// `setting:session.source`, `error:setting_not_applicable`, `operation:session.save_identity`
#[test]
fn direct_egress_saved_identity_refuses_forced_light_browser_and_stays_on_browser_under_auto() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache_with_lightpanda(&env)
        .expect("Playwright's Chrome for Testing and the tests' Lightpanda are installed");

    let alice = save_direct_identity_on_tiers(
        &env,
        &proving_ground,
        &cache,
        "save-r2b1-alice",
        "alice-light",
        "r2b1-alice-1194",
    );

    // 1. Forced `fetch.tier: "light_browser"` (both Run-level and Label-level)
    //    on a direct-egress Saved identity is refused at `crawl.start`.
    assert_forced_light_refused(
        &env,
        &proving_ground,
        &cache,
        "crawl-r2b1-forced-run",
        "mark=r2b1-forced-run",
        &json!({
            "fetch": { "tier": "light_browser", "light_browser": true },
            "browser": { "access_mode": "standard", "headless": true },
            "session": { "source": { "kind": "saved_identity", "name": "alice-light" } },
        }),
        &json!({ "account": {} }),
    );
    assert_forced_light_refused(
        &env,
        &proving_ground,
        &cache,
        "crawl-r2b1-forced-label",
        "mark=r2b1-forced-label",
        &json!({
            "fetch": { "tier": "auto", "light_browser": true },
            "browser": { "access_mode": "standard", "headless": true },
        }),
        &json!({
            "account": {
                "settings": {
                    "fetch": { "tier": "light_browser" },
                    "session": { "source": { "kind": "saved_identity", "name": "alice-light" } },
                }
            }
        }),
    );

    // 2. Under `fetch.tier: "auto"` with `fetch.light_browser: true`, the
    //    Saved-identity Label (`account`) skips `light_sampled` and stays on
    //    the browser with `alice-light`'s cookie, Identity profile, and
    //    `saved_identity_reused` Provenance, while the non-login sibling Label
    //    (`public`, `session.source: null`) still probes and learns
    //    `light_browser` on Lightpanda.
    let mut engine = engine_on(&env, &cache);
    let mut account_fps: BTreeMap<String, Value> = BTreeMap::new();
    let mut handled_tiers: Vec<(String, String, String)> = Vec::new();
    let crawl_seeds: Vec<Value> = [
        ("/blog/1?mark=r2b1-acct-1", "account"),
        ("/blog/2?mark=r2b1-acct-2", "account"),
        ("/blog/3?mark=r2b1-acct-3", "account"),
        ("/blog/4?mark=r2b1-acct-4", "account"),
        ("/blog/11?mark=r2b1-pub-1", "public"),
        ("/blog/12?mark=r2b1-pub-2", "public"),
        ("/blog/13?mark=r2b1-pub-3", "public"),
        ("/blog/14?mark=r2b1-pub-4", "public"),
    ]
    .into_iter()
    .map(|(path, label)| json!({ "url": proving_ground.url("tiers.test", path), "label": label }))
    .collect();

    let finished = crawl_declaring(
        &mut engine,
        "crawl-r2b1-auto-light",
        &crawl_seeds,
        &json!({
            "account": {},
            "public": { "settings": { "session": { "source": null } } },
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "auto", "light_browser": true, "http_from": "browser" },
                "browser": { "access_mode": "standard", "headless": true },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "session": { "source": { "kind": "saved_identity", "name": "alice-light" } },
                "site_preferences": { "respect_robots_txt": false },
                "crawl": { "retry": { "max": 0 } },
            }),
        ),
        &mut |inside, handle| {
            let label = handle["crawl_request"]["label"]
                .as_str()
                .unwrap()
                .to_owned();
            let tier = handle["tier"].as_str().unwrap().to_owned();
            let url = handle["crawl_request"]["url"].as_str().unwrap().to_owned();
            let marker = url.split('?').nth(1).unwrap().to_owned();
            let html = inside.call(
                "page.formats",
                &json!({ "page_id": handle["page_id"], "formats": { "html": { "kind": "raw" } } }),
            )["result"]["html"]
                .as_str()
                .expect("raw HTML")
                .to_owned();
            let items: Vec<String> = html
                .split("<li class=\"item\">")
                .skip(1)
                .filter_map(|rest| rest.split('<').next())
                .map(str::to_owned)
                .collect();
            if label == "account" && tier == "browser" {
                let fp = inside.call(
                    "page.evaluate",
                    &json!({ "page_id": handle["page_id"], "function": READ_FP_JS }),
                )["result"]["value"]
                    .clone();
                account_fps.insert(marker.clone(), fp);
            }
            handled_tiers.push((label, marker, tier));
            inside.push(handle, "pages", json!({ "items": items }));
            json!({ "result": {} })
        },
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert!(engine.finished());

    let tier_lines = |label: &str| -> Vec<String> {
        tiers(&env, "crawl-r2b1-auto-light")
            .into_iter()
            .filter(|entry| entry[0] == label)
            .map(|entry| {
                format!(
                    "{} {} {}",
                    entry[0].as_str().unwrap(),
                    entry[1].as_str().unwrap(),
                    entry[2].as_str().unwrap()
                )
            })
            .collect()
    };
    let account_lines = tier_lines("account");
    let public_lines = tier_lines("public");
    assert_eq!(
        account_lines,
        vec![
            "account browser_fetch sample",
            "account browser sample",
            "account browser_fetch sample",
            "account browser sample",
            "account browser_fetch sample",
            "account browser sample",
            "account browser compared",
        ],
        "Saved-identity Label must never probe or learn light_browser"
    );
    assert_eq!(
        public_lines,
        vec![
            "public browser_fetch sample",
            "public light_browser sample",
            "public browser sample",
            "public browser_fetch sample",
            "public light_browser sample",
            "public browser sample",
            "public browser_fetch sample",
            "public light_browser sample",
            "public browser sample",
            "public light_browser compared",
        ],
        "non-login sibling Label must still probe and learn light_browser"
    );
    assert!(
        handled_tiers
            .iter()
            .any(|(l, m, t)| l == "account" && m == "mark=r2b1-acct-4" && t == "browser"),
        "4th account request must run on browser: {handled_tiers:?}"
    );
    assert!(
        handled_tiers
            .iter()
            .any(|(l, m, t)| l == "public" && m == "mark=r2b1-pub-4" && t == "light_browser"),
        "4th public request must run on light_browser: {handled_tiers:?}"
    );

    let received = proving_ground.received_requests().unwrap();
    for n in 1..=4 {
        let marker = format!("mark=r2b1-acct-{n}");
        assert_eq!(
            account_fps.get(&marker),
            Some(&alice.fp),
            "Saved identity profile drifted at {marker}"
        );
        let matching: Vec<&ObservedRequest> = received
            .every()
            .filter(|req| {
                req.host.split(':').next() == Some("tiers.test") && req.target.contains(&marker)
            })
            .collect();
        assert!(
            !matching.is_empty(),
            "expected observed requests for {marker}"
        );
        for req in matching {
            let ua = header_of(req, "user-agent").unwrap_or_default();
            assert!(
                !ua.contains("Lightpanda/"),
                "Lightpanda must never send requests for Saved-identity {marker}: {ua}"
            );
            assert_eq!(
                ua, alice.http_ua,
                "HTTP User-Agent drifted for Saved-identity {marker}"
            );
            assert!(
                header_of(req, "cookie").is_some_and(|c| c.contains(&alice.cookie)),
                "Saved identity cookie missing at {marker}: {:?}",
                header_of(req, "cookie")
            );
        }
    }
    let public_lightpanda_hits = received
        .every()
        .filter(|req| {
            req.host.split(':').next() == Some("tiers.test")
                && req.target.contains("mark=r2b1-pub-")
                && header_of(req, "user-agent").is_some_and(|ua| ua.contains("Lightpanda/"))
        })
        .count();
    assert!(
        public_lightpanda_hits >= 4,
        "expected Lightpanda requests on non-login public Label, saw {public_lightpanda_hits}"
    );

    let reused: Vec<Value> = provenance_entries(&env, "crawl-r2b1-auto-light")
        .into_iter()
        .filter(|e| {
            e["action"] == json!("saved_identity_reused") && e["name"] == json!("alice-light")
        })
        .collect();
    assert!(
        !reused.is_empty(),
        "expected saved_identity_reused provenance for alice-light"
    );
}
