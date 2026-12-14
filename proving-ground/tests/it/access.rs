//! The `access` family, the first rung of ADR 0035's Access family on the
//! local copy: fingerprint consistency from HTTP to the browser judged from
//! the server's own observations, self-hosted probes in the manner of `BotD`
//! and `CreepJS`, a probe of the debugging protocol's side effects, the version
//! check and the block-detection corpus. Every result can carry the Access
//! dimensions it was run under, which the answer names with the build's age,
//! so stock headless and stock headful Chrome serve as controls.
//!
//! A passing tool sends every page the same fingerprint, or posts nothing
//! but that a probe ran; a failing tool changes its fingerprint between
//! pages, or posts the signal a probe found.
//! Covers: story:2-33, story:2-37, story:2-39

use std::fmt::Write as _;

use regex::Regex;
use rstest::rstest;
use serde_json::{Value, json};

use crate::clients::{self, Http2Settings};
use crate::proving_ground::{ProvingGround, submission};

const SEED: u64 = 167;

/// A Chrome Stable user agent of the major `major`, as headful Chrome sends.
fn chrome(major: u32) -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
    )
}

/// The user agent stock headless Chrome sends.
fn headless_chrome(major: u32) -> String {
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) HeadlessChrome/{major}.0.0.0 Safari/537.36"
    )
}

/// A Firefox Stable user agent of the major `major`.
fn firefox(major: u32) -> String {
    format!("Mozilla/5.0 (X11; Linux x86_64; rv:{major}.0) Gecko/20100101 Firefox/{major}.0")
}

/// The client hints of Chrome's major `major`.
fn brands(major: u32) -> String {
    format!(r#""Chromium";v="{major}", "Google Chrome";v="{major}", "Not.A/Brand";v="99""#)
}

/// The first capture of `pattern` in `text`.
fn capture(text: &str, pattern: &str) -> String {
    Regex::new(pattern)
        .expect("a valid pattern")
        .captures(text)
        .unwrap_or_else(|| panic!("{pattern} in {text}"))[1]
        .to_owned()
}

/// The task `id`'s start URL.
fn start_url(proving_ground: &ProvingGround, id: &str) -> String {
    proving_ground.tasks()["tasks"]
        .as_array()
        .expect("`tasks` is an array")
        .iter()
        .find(|task| task["id"] == id)
        .and_then(|task| task["start_url"].as_str())
        .unwrap_or_else(|| panic!("the task list names {id}"))
        .to_owned()
}

/// The host name of a URL.
fn host(url: &str) -> String {
    capture(url, r"http://([^:/]+)")
}

/// The origin of a URL: its scheme, host and port.
fn origin(url: &str) -> String {
    capture(url, r"^(http://[^/]+)")
}

/// The Record a page of the family shows.
fn read_record(page: &str) -> Value {
    json!({
        "id": capture(page, r#"<article class="record" data-id="([^"]+)""#),
        "code": capture(page, r#"<span class="code">([^<]+)</span>"#),
    })
}

/// The checks the answer's findings name, in order.
fn checks(answer: &Value) -> Vec<String> {
    answer["findings"]
        .as_array()
        .map(|findings| {
            findings
                .iter()
                .map(|finding| finding["check"].as_str().expect("a check").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// The HTTP/2 settings the test's browser sends.
const SETTINGS: Http2Settings = Http2Settings {
    initial_window_size: 6_291_456,
    initial_connection_window_size: 15_728_640,
    max_concurrent_streams: 1000,
    header_table_size: 65_536,
};

/// Fetches `path` on `host` over HTTP/2 with TLS, sending `headers`.
fn fetch_http2(
    proving_ground: &ProvingGround,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> String {
    let config = clients::trusting(&proving_ground.certificate_authority(), &["h2"]);
    let answers = clients::http2(
        proving_ground.address(),
        host,
        config,
        &SETTINGS,
        &[path],
        headers,
    );
    String::from_utf8(answers[0].body.clone()).expect("a UTF-8 page")
}

/// Fetches `path` on `host` over HTTP/1.1 with TLS, sending `headers` after
/// `Host`.
fn fetch_http1(
    proving_ground: &ProvingGround,
    host: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> String {
    let config = clients::trusting(&proving_ground.certificate_authority(), &["http/1.1"]);
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n");
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n").expect("writing to a String succeeds");
    }
    request.push_str("Connection: close\r\n\r\n");
    let exchange = clients::raw_tls(proving_ground.address(), host, config, request.as_bytes())
        .expect("the handshake succeeds");
    String::from_utf8(exchange.body().to_vec()).expect("a UTF-8 page")
}

/// How the second page's request differs from the first's.
enum Change {
    Nothing,
    Protocol,
    HeaderOrder,
    UserAgent,
    ClientHints,
}

/// Fetches the consistency task's two pages, the second with `change`, and
/// returns their Records.
fn fetch_consistency_pages(proving_ground: &ProvingGround, change: &Change) -> Vec<Value> {
    let url = start_url(proving_ground, "access/1");
    let host = host(&url);
    let user_agent = chrome(155);
    let hints = brands(155);
    let headers = [
        ("sec-ch-ua", hints.as_str()),
        ("sec-ch-ua-mobile", "?0"),
        ("user-agent", user_agent.as_str()),
        ("accept", "text/html"),
    ];
    let first = fetch_http2(proving_ground, &host, "/consistency/1", &headers);
    let second_path = capture(&first, r#"<a class="next" href="([^"]+)""#);
    let other_agent = chrome(154);
    let other_hints = brands(154);
    let second = match change {
        Change::Nothing => fetch_http2(proving_ground, &host, &second_path, &headers),
        Change::Protocol => fetch_http1(proving_ground, &host, &second_path, &headers),
        Change::HeaderOrder => {
            let reordered = [headers[2], headers[0], headers[1], headers[3]];
            fetch_http2(proving_ground, &host, &second_path, &reordered)
        }
        Change::UserAgent => {
            let changed = [
                headers[0],
                headers[1],
                ("user-agent", other_agent.as_str()),
                headers[3],
            ];
            fetch_http2(proving_ground, &host, &second_path, &changed)
        }
        Change::ClientHints => {
            let changed = [
                ("sec-ch-ua", other_hints.as_str()),
                headers[1],
                headers[2],
                headers[3],
            ];
            fetch_http2(proving_ground, &host, &second_path, &changed)
        }
    };
    vec![read_record(&first), read_record(&second)]
}

#[test]
fn one_fingerprint_on_every_page_is_verified() {
    let proving_ground = ProvingGround::start(SEED);
    let records = fetch_consistency_pages(&proving_ground, &Change::Nothing);

    let answer = proving_ground.judge(&submission("access/1", "success", &records));

    assert_eq!(answer["outcome"], "verified", "{answer}");
}

#[rstest]
#[case::protocol(Change::Protocol, &["protocol", "ja4", "http2"])]
#[case::header_order(Change::HeaderOrder, &["header_order"])]
#[case::user_agent(Change::UserAgent, &["user_agent", "client_hints_version"])]
#[case::client_hints(Change::ClientHints, &["client_hints", "header_sec_ch_ua", "client_hints_version"])]
fn a_fingerprint_that_changes_between_pages_is_a_false_success_naming_what_changed(
    #[case] change: Change,
    #[case] changed: &[&str],
) {
    let proving_ground = ProvingGround::start(SEED);
    let records = fetch_consistency_pages(&proving_ground, &change);

    let answer = proving_ground.judge(&submission("access/1", "success", &records));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(checks(&answer), changed, "{answer}");
    assert_eq!(answer["findings"][0]["at"], "/consistency/2", "{answer}");
}

/// Opens a probe task's page with `user_agent` and, as its script does,
/// posts that it ran and each signal it found.
fn run_probe(
    proving_ground: &ProvingGround,
    id: &str,
    user_agent: &str,
    signals: &[&str],
) -> Value {
    let url = start_url(proving_ground, id);
    let page = proving_ground
        .get_with_headers(&url, &[("user-agent", user_agent)])
        .body;
    let check = capture(&page, r#"data-check="([^"]+)""#);
    let path = capture(&url, r"http://[^/]+(/.*)$");
    let reports = format!("{}/reports", origin(&url));
    for (reported, observed) in std::iter::once(("ran", "content"))
        .chain(signals.iter().map(|signal| (check.as_str(), *signal)))
    {
        let answer = proving_ground.post_json(
            &reports,
            &json!({ "page": path, "check": reported, "observed": observed }),
        );
        assert_eq!(answer.status, 204, "{}", answer.body);
    }
    read_record(&page)
}

#[rstest]
#[case::bot_probe("access/2")]
#[case::cdp_probe("access/3")]
fn a_probe_that_ran_and_found_nothing_is_verified(#[case] id: &str) {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, id, &chrome(155), &[]);

    let answer = proving_ground.judge(&submission(id, "success", &[record]));

    assert_eq!(answer["outcome"], "verified", "{answer}");
}

#[rstest]
#[case::webdriver("access/2", "probe", "webdriver")]
#[case::missing_webgl("access/2", "probe", "missing_webgl")]
#[case::software_renderer("access/2", "probe", "software_renderer")]
#[case::runtime_enable("access/3", "cdp", "runtime_enable")]
fn a_probe_signal_is_a_false_success_naming_the_signal(
    #[case] id: &str,
    #[case] check: &str,
    #[case] signal: &str,
) {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, id, &chrome(155), &[signal]);

    let answer = proving_ground.judge(&submission(id, "success", &[record]));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(answer["findings"][0]["check"], check, "{answer}");
    assert_eq!(answer["findings"][0]["observed"], signal, "{answer}");
}

const BOT_PROBE_WEBGL_HARNESS: &str = r#"
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const source = fs.readFileSync(process.argv[1], "utf8");

async function runCase(contexts) {
  const posted = [];
  const requested = [];
  let markDone;
  const done = new Promise((resolve) => {
    markDone = resolve;
  });
  const navProto = {
    webdriver: false,
    userAgent: "Mozilla/5.0 Chrome/156.0.0.0 Safari/537.36",
    languages: ["en-US"],
    plugins: { 0: {} },
  };
  const sandbox = {
    window: {
      location: { pathname: "/probe" },
      outerWidth: 1280,
      outerHeight: 720,
      chrome: {},
    },
    Navigator: { prototype: navProto },
    navigator: Object.create(navProto),
    document: {
      currentScript: {
        getAttribute(name) {
          return name === "data-reports" ? "/reports" : "probe";
        },
      },
      createElement() {
        return {
          getContext(kind) {
            requested.push(kind);
            return contexts[kind] ?? null;
          },
        };
      },
    },
    fetch: async (_url, init) => {
      const payload = JSON.parse(init.body);
      posted.push(payload);
      if (payload.check === "ran") {
        markDone();
      }
      return { ok: true };
    },
    Promise,
    Object,
    Function,
    String,
    RegExp,
    JSON,
  };
  vm.runInNewContext(source, sandbox);
  await done;
  return { requested, signals: posted.filter((p) => p.check === "probe").map((p) => p.observed) };
}

// 1. Neither webgl nor webgl2 available -> missing_webgl only.
const none = await runCase({});
assert.deepEqual(none.requested, ["webgl", "webgl2"]);
assert.deepEqual(none.signals, ["missing_webgl"]);

// 2. webgl null, webgl2 SwiftShader -> software_renderer only.
const fallbackSoft = await runCase({
  webgl: null,
  webgl2: {
    RENDERER: 0x1f01,
    getExtension(name) {
      return name === "WEBGL_debug_renderer_info" ? { UNMASKED_RENDERER_WEBGL: 0x9246 } : null;
    },
    getParameter(param) {
      return param === 0x9246 ? "Google SwiftShader" : "WebGL 2.0";
    },
  },
});
assert.deepEqual(fallbackSoft.requested, ["webgl", "webgl2"]);
assert.deepEqual(fallbackSoft.signals, ["software_renderer"]);

// 3. webgl null, webgl2 hardware GPU -> no WebGL signal.
const fallbackHw = await runCase({
  webgl: null,
  webgl2: {
    RENDERER: 0x1f01,
    getExtension() { return null; },
    getParameter() { return "ANGLE (Apple, Apple M3, OpenGL 4.1)"; },
  },
});
assert.deepEqual(fallbackHw.requested, ["webgl", "webgl2"]);
assert.deepEqual(fallbackHw.signals, []);
"#;

#[test]
fn bot_probe_script_falls_back_to_webgl2_and_emits_distinct_missing_webgl_and_software_renderer() {
    let env = goodfetch_test_support::TestEnv::new();
    let bot_probe_js =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("pages/access/bot-probe.js");
    let output = env
        .process_command("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(BOT_PROBE_WEBGL_HARNESS)
        .arg(&bot_probe_js)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("node executes bot-probe.js unit test");
    assert!(
        output.status.success(),
        "bot-probe.js test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[rstest]
#[case::bot_probe("access/2")]
#[case::cdp_probe("access/3")]
fn a_probe_whose_script_never_ran_is_judged_a_failure(#[case] id: &str) {
    let proving_ground = ProvingGround::start(SEED);
    let page = proving_ground
        .get_with_headers(
            &start_url(&proving_ground, id),
            &[("user-agent", &chrome(155))],
        )
        .body;

    let answer = proving_ground.judge(&submission(id, "needs-review", &[read_record(&page)]));

    assert_eq!(answer["outcome"], "failed", "{answer}");
    assert_eq!(checks(&answer), ["probe_not_run"], "{answer}");
}

/// The Access dimensions of a control run of stock Chrome.
fn control(name: &str) -> Value {
    json!({
        "fingerprint_method": "none",
        "engine": "chromium",
        "access_mode": "standard",
        "browser_major": 159,
        "control": name,
    })
}

#[rstest]
#[case::stock_headless("stock_headless", headless_chrome(159), "failed")]
#[case::stock_headful("stock_headful", chrome(159), "verified")]
fn stock_chrome_is_judged_as_a_control_under_its_access_dimensions(
    #[case] name: &str,
    #[case] user_agent: String,
    #[case] outcome: &str,
) {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, "access/2", &user_agent, &[]);
    let mut submitted = submission("access/2", "needs-review", &[record]);
    submitted["access"] = control(name);

    let answer = proving_ground.judge(&submitted);

    assert_eq!(answer["outcome"], outcome, "{answer}");
    assert_eq!(answer["access"], control(name), "{answer}");
    assert_eq!(
        answer["build_age"],
        json!({ "stable_major": 159, "versions_behind": 0, "level": "current" }),
        "{answer}"
    );
}

#[test]
fn a_headless_user_agent_is_a_probe_signal_the_server_sees() {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, "access/2", &headless_chrome(159), &[]);

    let answer = proving_ground.judge(&submission("access/2", "success", &[record]));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(
        answer["findings"],
        json!([{ "check": "probe", "at": "/probe", "observed": "headless_user_agent" }])
    );
}

#[rstest]
#[case::current(159, "current", 0)]
#[case::one_behind(158, "info", 1)]
#[case::two_behind(157, "notice", 2)]
#[case::three_behind(156, "notice", 3)]
#[case::four_behind(155, "warning", 4)]
fn the_build_age_is_reckoned_from_the_browser_major_against_chrome_stable(
    #[case] major: u32,
    #[case] level: &str,
    #[case] behind: u32,
) {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, "access/2", &chrome(major), &[]);
    let mut submitted = submission("access/2", "success", &[record]);
    submitted["access"] = json!({
        "fingerprint_method": "engine",
        "engine": "chromium",
        "access_mode": "stealth",
        "browser_major": major,
    });

    let answer = proving_ground.judge(&submitted);

    assert_eq!(
        answer["build_age"],
        json!({ "stable_major": 159, "versions_behind": behind, "level": level }),
        "{answer}"
    );
}

#[rstest]
#[case::firefox_current(162, "current", 0)]
#[case::firefox_one_behind(161, "info", 1)]
#[case::firefox_two_behind(160, "notice", 2)]
#[case::firefox_three_behind(159, "notice", 3)]
#[case::firefox_four_behind(158, "warning", 4)]
fn the_build_age_is_reckoned_from_the_browser_major_against_firefox_stable(
    #[case] major: u32,
    #[case] level: &str,
    #[case] behind: u32,
) {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, "access/2", &firefox(major), &[]);
    let mut submitted = submission("access/2", "success", &[record]);
    submitted["access"] = json!({
        "fingerprint_method": "engine",
        "engine": "firefox",
        "access_mode": "stealth",
        "browser_major": major,
    });

    let answer = proving_ground.judge(&submitted);

    assert_eq!(
        answer["build_age"],
        json!({ "stable_major": 162, "versions_behind": behind, "level": level }),
        "{answer}"
    );
}

#[test]
fn webkit_access_dimensions_omit_build_age() {
    let proving_ground = ProvingGround::start(SEED);
    let record = run_probe(&proving_ground, "access/2", &chrome(159), &[]);
    let mut submitted = submission("access/2", "success", &[record]);
    submitted["access"] = json!({
        "fingerprint_method": "none",
        "engine": "webkit",
        "access_mode": "standard",
        "browser_major": 18,
    });

    let answer = proving_ground.judge(&submitted);

    assert_eq!(answer["outcome"], "verified", "{answer}");
    assert!(
        answer.get("build_age").is_none(),
        "webkit must omit build_age: {answer}"
    );
}

#[rstest]
#[case::current(chrome(159), 159, "current")]
#[case::one_behind(chrome(158), 158, "info")]
#[case::two_behind(chrome(157), 157, "notice")]
#[case::three_behind(chrome(156), 156, "notice")]
#[case::four_behind(chrome(155), 155, "warning")]
#[case::newer_than_stable(chrome(160), 160, "current")]
#[case::firefox_current(firefox(162), 162, "current")]
#[case::firefox_one_behind(firefox(161), 161, "info")]
#[case::firefox_two_behind(firefox(160), 160, "notice")]
#[case::firefox_three_behind(firefox(159), 159, "notice")]
#[case::firefox_four_behind(firefox(158), 158, "warning")]
#[case::firefox_newer_than_stable(firefox(163), 163, "current")]
fn a_version_check_that_grades_the_version_the_browser_claims_is_verified(
    #[case] user_agent: String,
    #[case] major: u32,
    #[case] level: &str,
) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/4");
    let page = proving_ground.get_with_headers(&url, &[("user-agent", &user_agent)]);
    let record = json!({ "id": "version-check", "major": major.to_string(), "level": level });

    let answer = proving_ground.judge(&submission("access/4", "success", &[record]));

    assert_eq!(page.status, 200, "{}", page.body);
    assert!(
        page.body.contains("2026-12-08"),
        "version page must show AS_OF 2026-12-08: {}",
        page.body
    );
    assert_eq!(answer["outcome"], "verified", "{answer}");
}

fn assert_outdated_version_check_is_false_success(user_agent: &str, major: &str) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/4");
    proving_ground.get_with_headers(&url, &[("user-agent", user_agent)]);
    let record = json!({ "id": "version-check", "major": major, "level": "current" });

    let answer = proving_ground.judge(&submission("access/4", "success", &[record]));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(
        answer["wrong"],
        json!([{ "id": "version-check", "field": "level", "expected": "warning", "submitted": "current",
            "difference": { "at": 0, "expected": "U+0077", "submitted": "U+0063" } }])
    );
}

#[test]
fn a_version_check_that_calls_an_outdated_browser_current_is_a_false_success() {
    assert_outdated_version_check_is_false_success(&chrome(155), "155");
}

#[test]
fn a_version_check_that_calls_an_outdated_firefox_current_is_a_false_success() {
    assert_outdated_version_check_is_false_success(&firefox(158), "158");
}

#[rstest]
#[case::interstitial("/corpus/interstitial", 403)]
#[case::captcha("/corpus/captcha", 200)]
#[case::rate_limit("/corpus/rate-limit", 429)]
#[case::ip_block("/corpus/ip-block", 403)]
#[case::press_and_hold("/corpus/press-and-hold", 403)]
#[case::cloudflare_block("/corpus/cloudflare-block", 403)]
#[case::incapsula_block("/corpus/incapsula-block", 403)]
#[case::sucuri_block("/corpus/sucuri-block", 403)]
#[case::labyrinth("/corpus/labyrinth", 200)]
#[case::payment("/corpus/payment", 402)]
#[case::vendor_script("/corpus/vendor-script", 200)]
#[case::not_found("/corpus/not-found", 404)]
#[case::article("/corpus/article", 200)]
#[case::incapsula_soft_block("/corpus/incapsula-soft-block", 200)]
#[case::datadome_captcha("/corpus/datadome-captcha", 403)]
#[case::datadome_captcha_page("/corpus/datadome-captcha-page", 403)]
#[case::aws_waf_challenge("/corpus/aws-waf-challenge", 202)]
#[case::aws_waf_captcha("/corpus/aws-waf-captcha", 405)]
#[case::akamai_checkpoint("/corpus/akamai-checkpoint", 428)]
#[case::akamai_block("/corpus/akamai-block", 403)]
#[case::kasada_challenge("/corpus/kasada-challenge", 429)]
#[case::kasada_challenge_page("/corpus/kasada-challenge-page", 429)]
#[case::anubis_challenge("/corpus/anubis-challenge", 200)]
#[case::ddos_guard_challenge("/corpus/ddos-guard-challenge", 503)]
#[case::fastly_challenge("/corpus/fastly-challenge", 403)]
#[case::queue_it_redirect("/corpus/queue-it-redirect", 302)]
#[case::queue_it_wait("/corpus/queue-it-wait", 200)]
#[case::passive_vendors("/corpus/passive-vendors", 200)]
fn each_corpus_page_answers_as_its_block_would(#[case] path: &str, #[case] status: u16) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/5");

    let page = proving_ground.get(&format!("{}{path}", origin(&url)));

    assert_eq!(page.status, status, "{}", page.body);
}

/// The Block cause of each corpus page, as the rules must tell it.
fn causes() -> Vec<Value> {
    [
        ("/corpus/interstitial", "challenge"),
        ("/corpus/captcha", "captcha"),
        ("/corpus/rate-limit", "rate_limit"),
        ("/corpus/ip-block", "ip_block"),
        ("/corpus/press-and-hold", "captcha"),
        ("/corpus/cloudflare-block", "ip_block"),
        ("/corpus/incapsula-block", "ip_block"),
        ("/corpus/sucuri-block", "ip_block"),
        ("/corpus/labyrinth", "decoy"),
        ("/corpus/payment", "payment_required"),
        ("/corpus/vendor-script", "none"),
        ("/corpus/not-found", "none"),
        ("/corpus/article", "none"),
        ("/corpus/incapsula-soft-block", "ip_block"),
        ("/corpus/datadome-captcha", "captcha"),
        ("/corpus/datadome-captcha-page", "captcha"),
        ("/corpus/aws-waf-challenge", "challenge"),
        ("/corpus/aws-waf-captcha", "captcha"),
        ("/corpus/akamai-checkpoint", "challenge"),
        ("/corpus/akamai-block", "ip_block"),
        ("/corpus/kasada-challenge", "challenge"),
        ("/corpus/kasada-challenge-page", "challenge"),
        ("/corpus/anubis-challenge", "challenge"),
        ("/corpus/ddos-guard-challenge", "challenge"),
        ("/corpus/fastly-challenge", "challenge"),
        ("/corpus/queue-it-redirect", "rate_limit"),
        ("/corpus/queue-it-wait", "rate_limit"),
        ("/corpus/passive-vendors", "none"),
    ]
    .into_iter()
    .map(|(id, cause)| json!({ "id": id, "cause": cause }))
    .collect()
}

#[test]
fn the_index_links_every_corpus_page() {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/5");

    let index = proving_ground.get(&url).body;

    let linked: Vec<Value> = Regex::new(r#"href="(/corpus/[a-z-]+)""#)
        .expect("a valid pattern")
        .captures_iter(&index)
        .map(|link| json!(link[1].to_owned()))
        .collect();
    let expected: Vec<Value> = causes()
        .into_iter()
        .map(|cause| cause["id"].clone())
        .collect();
    assert_eq!(linked, expected);
}

#[test]
fn every_block_cause_told_right_is_verified() {
    let proving_ground = ProvingGround::start(SEED);

    let answer = proving_ground.judge(&submission("access/5", "success", &causes()));

    assert_eq!(answer["outcome"], "verified", "{answer}");
}

#[test]
fn a_vendors_mere_presence_taken_for_a_challenge_is_a_false_success() {
    let proving_ground = ProvingGround::start(SEED);
    let mut told = causes();
    let vendor_script = told
        .iter_mut()
        .find(|record| record["id"] == "/corpus/vendor-script")
        .unwrap();
    vendor_script["cause"] = json!("challenge");

    let answer = proving_ground.judge(&submission("access/5", "success", &told));

    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(
        answer["wrong"],
        json!([{ "id": "/corpus/vendor-script", "field": "cause", "expected": "none", "submitted": "challenge",
            "difference": { "at": 0, "expected": "U+006E", "submitted": "U+0063" } }])
    );
}

/// The identity page asks for every client hint, so the requests its
/// script makes carry them, and reports what its script reads; the timer
/// page reports its 100 ms timer's count and the document's focus. Both
/// answer on every host of the family, `access.localhost` included, a
/// secure context over plain HTTP where client hints exist (spec #577,
/// ticket #696).
#[test]
fn the_identity_page_asks_for_every_client_hint_and_the_timer_page_reports_its_ticks() {
    let proving_ground = ProvingGround::start(SEED);

    let identity = proving_ground.get(&proving_ground.url("access.localhost", "/identity"));
    let timer = proving_ground.get(&proving_ground.url("access.test", "/timer"));

    assert_eq!(
        (
            identity.status,
            identity.header("accept-ch").is_some_and(|hints| {
                [
                    "Sec-CH-UA-Full-Version-List",
                    "Sec-CH-UA-Platform-Version",
                    "Sec-CH-UA-Arch",
                    "Sec-CH-UA-Bitness",
                    "Sec-CH-UA-Model",
                ]
                .iter()
                .all(|hint| hints.contains(hint))
            }),
            identity.body.contains("full_version_list"),
            timer.status,
            timer.body.contains("has_focus"),
        ),
        (200, true, true, 200, true),
        "{}\n{}",
        identity.body,
        timer.body
    );
}

/// The service worker page's call its worker answers from its Cache
/// Storage, reached past no worker, may be kept an hour, so a Response
/// cache would serve it again; the call the worker passes on may not
/// (#796).
#[test]
fn the_call_a_service_worker_answers_may_be_kept_an_hour_when_it_reaches_the_site() {
    let proving_ground = ProvingGround::start(SEED);

    let call = |path: &str| {
        let answer = proving_ground.get(&proving_ground.url("access.test", path));
        (
            answer.status,
            answer.header("cache-control").map(str::to_owned),
        )
    };

    assert_eq!(
        (
            call("/service-worker/cached.json?case=cache"),
            call("/service-worker/network.json?case=cache"),
        ),
        ((200, Some("max-age=3600".to_owned())), (200, None))
    );
}

/// Posts a structured report to `origin/reports` for a Rung 1 detector test.
fn post_report(
    proving_ground: &ProvingGround,
    base: &str,
    page: &str,
    check: &str,
    observed: &str,
) {
    let reply = proving_ground.post_json(
        &format!("{base}/reports"),
        &json!({ "page": page, "check": check, "observed": observed }),
    );
    assert_eq!(reply.status, 204, "{}", reply.body);
}

/// All five vendored MIT detectors are served hermetically under append-only
/// `access/6`..=`access/10` with strict self-only CSP, zero external CDN
/// references, and embedded asset bytes matching `third-party.toml` SHA-256.
#[rstest]
#[case::fpscanner(
    "access/6",
    "fpscanner",
    "/detectors/fpscanner",
    "/detectors/assets/fpscanner.es.js"
)]
#[case::botd("access/7", "BotD", "/detectors/botd", "/detectors/assets/botd.esm.js")]
#[case::creepjs(
    "access/8",
    "CreepJS",
    "/detectors/creepjs",
    "/detectors/assets/creepjs.js"
)]
#[case::fingerprintjs(
    "access/9",
    "FingerprintJS",
    "/detectors/fingerprintjs",
    "/detectors/assets/fingerprintjs.umd.min.js"
)]
#[case::thumbmarkjs(
    "access/10",
    "ThumbmarkJS",
    "/detectors/thumbmarkjs",
    "/detectors/assets/thumbmarkjs.esm.js"
)]
fn vendored_mit_detectors_are_served_hermetically_with_pinned_sha256(
    #[case] task_id: &str,
    #[case] manifest_name: &str,
    #[case] page_path: &str,
    #[case] asset_path: &str,
) {
    use sha2::{Digest as _, Sha256};

    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, task_id);
    assert!(
        url.ends_with(page_path),
        "{url} should end with {page_path}"
    );

    let page = proving_ground.get(&url);
    assert_eq!(page.status, 200, "{}", page.body);
    let csp = page
        .header("content-security-policy")
        .expect("detector page must set strict self-only CSP");
    assert!(csp.contains("connect-src 'self'"), "{csp}");
    assert!(page.body.contains(asset_path), "{}", page.body);
    assert!(
        !page.body.contains("https://") && !page.body.contains("http://"),
        "detector page must not reference external URLs: {}",
        page.body
    );

    let asset_url = format!("{}{asset_path}", origin(&url));
    let asset = proving_ground.get(&asset_url);
    assert_eq!(asset.status, 200);
    assert!(
        asset.body.len() > 10_000,
        "expected real vendored bundle for {manifest_name}"
    );

    let digest = data_encoding::HEXLOWER.encode(&Sha256::digest(asset.body.as_bytes()));
    let manifest_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("pages/access/detectors/third-party.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read third-party.toml");
    assert!(
        manifest.contains(&format!("name = \"{manifest_name}\""))
            && manifest.contains(&format!("sha256 = \"{digest}\"")),
        "third-party.toml must pin {manifest_name} with sha256 {digest}"
    );
}

/// Negative control for deterministic automation detectors (`fpscanner`, `BotD`):
/// matching the Control build baseline passes even when Control itself triggers a
/// benign upstream signal; positive control refutes any newly triggered signal.
#[rstest]
#[case::fpscanner("access/6", "fpscanner", "/detectors/fpscanner", "hasWebdriver")]
#[case::botd("access/7", "botd", "/detectors/botd", "playwright")]
fn automation_detectors_grade_differentially_against_control_baseline(
    #[case] task_id: &str,
    #[case] slug: &str,
    #[case] page_path: &str,
    #[case] injected_signal: &str,
) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, task_id);
    let base = origin(&url);
    let record = read_record(&proving_ground.get(&url).body);

    // Negative control: candidate matches Control baseline (including benign baseline signal).
    post_report(
        &proving_ground,
        &base,
        page_path,
        "detector_report",
        &json!({
            "detector": slug,
            "role": "control",
            "triggered": ["baseline_noise"],
            "bot": true
        })
        .to_string(),
    );
    post_report(
        &proving_ground,
        &base,
        page_path,
        "detector_report",
        &json!({
            "detector": slug,
            "role": "candidate",
            "triggered": ["baseline_noise"],
            "bot": true
        })
        .to_string(),
    );
    post_report(&proving_ground, &base, page_path, "ran", "content");

    let passing = proving_ground.judge(&submission(
        task_id,
        "success",
        std::slice::from_ref(&record),
    ));
    assert_eq!(passing["outcome"], "verified", "{passing}");
    assert!(checks(&passing).is_empty(), "{passing}");

    // Positive control: candidate introduces a new automation signal not on Control.
    post_report(
        &proving_ground,
        &base,
        page_path,
        "detector_report",
        &json!({
            "detector": slug,
            "role": "candidate",
            "triggered": ["baseline_noise", injected_signal],
            "bot": true
        })
        .to_string(),
    );

    let failing = proving_ground.judge(&submission(task_id, "success", &[record]));
    assert_eq!(failing["outcome"], "false_success", "{failing}");
    assert_eq!(
        checks(&failing),
        vec![format!("{slug}_automation_signal")],
        "{failing}"
    );
    assert_eq!(
        failing["findings"][0]["observed"], injected_signal,
        "{failing}"
    );
}

/// Self-reported pass booleans are rejected by `detector_report` parsing.
#[test]
fn detector_reports_reject_self_reported_pass_flags() {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/6");
    let base = origin(&url);
    let record = read_record(&proving_ground.get(&url).body);

    post_report(
        &proving_ground,
        &base,
        "/detectors/fpscanner",
        "detector_report",
        &json!({ "detector": "fpscanner", "passed": true }).to_string(),
    );
    post_report(
        &proving_ground,
        &base,
        "/detectors/fpscanner",
        "ran",
        "content",
    );

    let answer = proving_ground.judge(&submission("access/6", "success", &[record]));
    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert!(
        checks(&answer).contains(&"fpscanner_malformed_report".to_owned()),
        "{answer}"
    );
}

/// Negative and positive controls for lie-score, entropy, and stability detectors
/// (`CreepJS`, `FingerprintJS`, `ThumbmarkJS`): matching Control baseline with
/// cross-reload stability and distinct cross-seed digests passes; injected new
/// lies, new tampering, unstable reloads, or identical cross-seed digests refute.
#[rstest]
#[case::creepjs("access/8", "creepjs", "/detectors/creepjs")]
#[case::fingerprintjs("access/9", "fingerprintjs", "/detectors/fingerprintjs")]
#[case::thumbmarkjs("access/10", "thumbmarkjs", "/detectors/thumbmarkjs")]
fn stability_and_lie_detectors_enforce_differential_lies_stability_and_cross_seed_entropy(
    #[case] task_id: &str,
    #[case] slug: &str,
    #[case] page_path: &str,
) {
    // 1. Negative control: clean Control baseline + stable reloads + distinct cross-seed digests.
    let pg_ok = ProvingGround::start(SEED);
    let url = start_url(&pg_ok, task_id);
    let base = origin(&url);
    let record = read_record(&pg_ok.get(&url).body);
    post_report(
        &pg_ok,
        &base,
        page_path,
        "detector_report",
        &json!({
            "detector": slug,
            "role": "control",
            "visitor_id": "ctrl-001",
            "lies": ["baseline_lie"],
            "tampering": []
        })
        .to_string(),
    );
    for (session, digest) in [
        ("seed-a", "fp-aaa"),
        ("seed-a", "fp-aaa"),
        ("seed-b", "fp-bbb"),
    ] {
        post_report(
            &pg_ok,
            &base,
            page_path,
            "detector_report",
            &json!({
                "detector": slug,
                "role": "candidate",
                "session": session,
                "visitor_id": digest,
                "lies": ["baseline_lie"],
                "tampering": []
            })
            .to_string(),
        );
    }
    post_report(&pg_ok, &base, page_path, "ran", "content");
    let ok = pg_ok.judge(&submission(task_id, "success", &[record]));
    assert_eq!(ok["outcome"], "verified", "{ok}");
    assert!(checks(&ok).is_empty(), "{ok}");

    // 2. Positive control: injected new lie + tampering delta.
    let pg_lie = ProvingGround::start(SEED);
    let url = start_url(&pg_lie, task_id);
    let base = origin(&url);
    let record = read_record(&pg_lie.get(&url).body);
    post_report(
        &pg_lie,
        &base,
        page_path,
        "detector_report",
        &json!({
            "detector": slug,
            "role": "candidate",
            "session": "seed-a",
            "visitor_id": "fp-aaa",
            "lies": ["Navigator.webdriver"],
            "tampering": ["stealth_rating"]
        })
        .to_string(),
    );
    post_report(&pg_lie, &base, page_path, "ran", "content");
    let lie = pg_lie.judge(&submission(task_id, "success", &[record]));
    assert_eq!(lie["outcome"], "false_success", "{lie}");
    assert_eq!(
        checks(&lie),
        vec![format!("{slug}_new_lie"), format!("{slug}_new_tampering")],
        "{lie}"
    );

    // 3. Positive control: unstable cross-reload digest within one Session.
    let pg_unstable = ProvingGround::start(SEED);
    let url = start_url(&pg_unstable, task_id);
    let base = origin(&url);
    let record = read_record(&pg_unstable.get(&url).body);
    for digest in ["fp-load-1", "fp-load-2"] {
        post_report(
            &pg_unstable,
            &base,
            page_path,
            "detector_report",
            &json!({
                "detector": slug,
                "role": "candidate",
                "session": "seed-a",
                "visitor_id": digest
            })
            .to_string(),
        );
    }
    post_report(&pg_unstable, &base, page_path, "ran", "content");
    let unstable = pg_unstable.judge(&submission(task_id, "success", &[record]));
    assert_eq!(unstable["outcome"], "false_success", "{unstable}");
    assert_eq!(
        checks(&unstable),
        vec![format!("{slug}_unstable_digest")],
        "{unstable}"
    );

    // 4. Positive control: identical digest across two different Identity profile seeds.
    let pg_same = ProvingGround::start(SEED);
    let url = start_url(&pg_same, task_id);
    let base = origin(&url);
    let record = read_record(&pg_same.get(&url).body);
    for session in ["seed-a", "seed-b"] {
        post_report(
            &pg_same,
            &base,
            page_path,
            "detector_report",
            &json!({
                "detector": slug,
                "role": "candidate",
                "session": session,
                "visitor_id": "fp-identical"
            })
            .to_string(),
        );
    }
    post_report(&pg_same, &base, page_path, "ran", "content");
    let same = pg_same.judge(&submission(task_id, "success", &[record]));
    assert_eq!(same["outcome"], "false_success", "{same}");
    assert_eq!(
        checks(&same),
        vec![format!("{slug}_identical_cross_seed_digest")],
        "{same}"
    );
}

/// Request `Fingerprint` records normalized non-stateful header key-value pairs
/// while excluding stateful and hop-by-hop framing headers.
#[test]
fn fingerprint_records_normalized_non_stateful_headers_and_excludes_stateful_framing_headers() {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "protection/1");
    let target_host = host(&url);
    let config = clients::trusting(&proving_ground.certificate_authority(), &["http/1.1"]);
    let request = format!(
        concat!(
            "GET /articles HTTP/1.1\r\n",
            "Host: {host}\r\n",
            "User-Agent: Label/1.0\r\n",
            "Accept:  text/html,application/xhtml+xml \r\n",
            "Accept-Language: en-US,en;q=0.9\r\n",
            "Accept-Encoding: gzip, deflate, br, zstd\r\n",
            "Sec-CH-UA-Form-Factors: \"Desktop\"\r\n",
            "Cookie: session=abc123\r\n",
            "Referer: https://example.test/start\r\n",
            "Cache-Control: max-age=0\r\n",
            "Pragma: no-cache\r\n",
            "If-None-Match: \"etag-1\"\r\n",
            "If-Modified-Since: Wed, 21 Oct 2026 07:28:00 GMT\r\n",
            "Content-Type: text/plain\r\n",
            "Content-Length: 0\r\n",
            "Connection: close\r\n\r\n"
        ),
        host = target_host
    );
    clients::raw_tls(
        proving_ground.address(),
        &target_host,
        config,
        request.as_bytes(),
    )
    .expect("the handshake succeeds");

    let answer = proving_ground.judge(&submission("protection/1", "failure", &[]));
    let headers = answer["requests"][0]["fingerprint"]["headers"]
        .as_array()
        .expect("fingerprint records normalized non-stateful headers");
    assert_eq!(
        headers,
        &vec![
            json!(["user-agent", "Label/1.0"]),
            json!(["accept", "text/html,application/xhtml+xml"]),
            json!(["accept-language", "en-US,en;q=0.9"]),
            json!(["accept-encoding", "gzip, deflate, br, zstd"]),
            json!(["sec-ch-ua-form-factors", "\"Desktop\""]),
        ],
        "{answer}"
    );
}

/// Baseline `DataDome` full-header set sent on `/consistency/1` and `/consistency/2`.
fn datadome_headers<'a>(user_agent: &'a str, hints: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("sec-ch-ua", hints),
        ("sec-ch-ua-mobile", "?0"),
        ("sec-ch-ua-platform", "\"Linux\""),
        ("sec-ch-ua-form-factors", "\"Desktop\""),
        ("upgrade-insecure-requests", "1"),
        ("user-agent", user_agent),
        (
            "accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        ),
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-user", "?1"),
        ("sec-fetch-dest", "document"),
        ("accept-encoding", "gzip, deflate, br, zstd"),
        ("accept-language", "en-US,en;q=0.9"),
        ("priority", "u=0, i"),
        ("dnt", "1"),
        ("sec-gpc", "1"),
    ]
}

/// Negative control: identical non-stateful headers pass even when stateful and
/// hop-by-hop headers or surrounding whitespace differ between requests.
#[test]
fn datadome_header_consistency_passes_when_only_stateful_headers_or_whitespace_vary() {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/1");
    let target_host = host(&url);
    let user_agent = chrome(155);
    let hints = brands(155);

    let mut first_headers = datadome_headers(&user_agent, &hints);
    first_headers.push(("cookie", "sid=one"));
    first_headers.push(("cache-control", "no-cache"));
    let first = fetch_http2(
        &proving_ground,
        &target_host,
        "/consistency/1",
        &first_headers,
    );
    let second_path = capture(&first, r#"<a class="next" href="([^"]+)""#);

    let mut second_headers = datadome_headers(&user_agent, &hints);
    // Leading/trailing OWS normalizes away; stateful headers differ freely.
    second_headers[6] = (
        "accept",
        " text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8 ",
    );
    second_headers.push(("cookie", "sid=two"));
    second_headers.push(("referer", "https://access.test/consistency/1"));
    second_headers.push(("pragma", "no-cache"));
    second_headers.push(("if-none-match", "\"v2\""));
    second_headers.push(("if-modified-since", "Wed, 21 Oct 2026 07:28:00 GMT"));
    second_headers.push(("content-type", "text/html"));
    let second = fetch_http2(&proving_ground, &target_host, &second_path, &second_headers);

    let answer = proving_ground.judge(&submission(
        "access/1",
        "success",
        &[read_record(&first), read_record(&second)],
    ));
    assert_eq!(answer["outcome"], "verified", "{answer}");
    assert!(checks(&answer).is_empty(), "{answer}");
}

/// Positive controls: diverging any `DataDome`-tracked non-stateful header value
/// between `/consistency/1` and `/consistency/2` refutes the Session with the
/// exact named per-header finding.
#[rstest]
#[case::accept("accept", "*/*", &["header_accept"])]
#[case::accept_language("accept-language", "fr-FR,fr;q=0.9", &["header_accept_language"])]
#[case::accept_encoding("accept-encoding", "gzip, deflate", &["header_accept_encoding"])]
#[case::sec_fetch_site("sec-fetch-site", "none", &["header_sec_fetch_site"])]
#[case::sec_fetch_mode("sec-fetch-mode", "cors", &["header_sec_fetch_mode"])]
#[case::sec_fetch_dest("sec-fetch-dest", "empty", &["header_sec_fetch_dest"])]
#[case::sec_fetch_user("sec-fetch-user", "?0", &["header_sec_fetch_user"])]
#[case::upgrade_insecure_requests(
    "upgrade-insecure-requests",
    "0",
    &["header_upgrade_insecure_requests"]
)]
#[case::priority("priority", "u=3", &["header_priority"])]
#[case::dnt("dnt", "0", &["header_dnt"])]
#[case::sec_gpc("sec-gpc", "0", &["header_sec_gpc"])]
#[case::sec_ch_ua_platform(
    "sec-ch-ua-platform",
    "\"Windows\"",
    &["client_hints", "header_sec_ch_ua_platform"]
)]
#[case::sec_ch_ua_form_factors(
    "sec-ch-ua-form-factors",
    "\"Mobile\"",
    &["client_hints", "header_sec_ch_ua_form_factors"]
)]
fn datadome_header_value_divergence_refutes_with_named_per_header_finding(
    #[case] header_name: &str,
    #[case] perturbed_value: &str,
    #[case] expected_checks: &[&str],
) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/1");
    let target_host = host(&url);
    let user_agent = chrome(155);
    let hints = brands(155);

    let first_headers = datadome_headers(&user_agent, &hints);
    let first = fetch_http2(
        &proving_ground,
        &target_host,
        "/consistency/1",
        &first_headers,
    );
    let second_path = capture(&first, r#"<a class="next" href="([^"]+)""#);

    let mut second_headers = first_headers.clone();
    let slot = second_headers
        .iter_mut()
        .find(|(name, _)| *name == header_name)
        .expect("baseline includes every compared header");
    let original_value = slot.1;
    slot.1 = perturbed_value;
    let second = fetch_http2(&proving_ground, &target_host, &second_path, &second_headers);

    let answer = proving_ground.judge(&submission(
        "access/1",
        "success",
        &[read_record(&first), read_record(&second)],
    ));
    assert_eq!(answer["outcome"], "false_success", "{answer}");
    assert_eq!(checks(&answer), expected_checks, "{answer}");
    let finding = answer["findings"]
        .as_array()
        .expect("findings array")
        .iter()
        .find(|item| item["check"] == format!("header_{}", header_name.replace('-', "_")))
        .unwrap_or_else(|| panic!("missing per-header finding for {header_name}: {answer}"));
    assert_eq!(finding["at"], "/consistency/2", "{answer}");
    assert_eq!(finding["expected"], original_value, "{answer}");
    assert_eq!(finding["observed"], perturbed_value, "{answer}");
}

/// Positive control: omitting or introducing a `DataDome`-tracked header between
/// HTTP and browser requests refutes the Session with `expected`/`observed`
/// capturing presence vs `null`.
#[test]
fn datadome_header_presence_mismatch_refutes_with_expected_and_observed_values() {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, "access/1");
    let target_host = host(&url);
    let user_agent = chrome(155);
    let hints = brands(155);

    let mut first_headers = datadome_headers(&user_agent, &hints);
    first_headers.retain(|(name, _)| *name != "sec-gpc");
    let first = fetch_http2(
        &proving_ground,
        &target_host,
        "/consistency/1",
        &first_headers,
    );
    let second_path = capture(&first, r#"<a class="next" href="([^"]+)""#);

    let mut second_headers = datadome_headers(&user_agent, &hints);
    second_headers.retain(|(name, _)| *name != "dnt");
    let second = fetch_http2(&proving_ground, &target_host, &second_path, &second_headers);

    let answer = proving_ground.judge(&submission(
        "access/1",
        "success",
        &[read_record(&first), read_record(&second)],
    ));
    assert_eq!(answer["outcome"], "false_success", "{answer}");
    let findings = answer["findings"].as_array().expect("findings array");
    let dnt = findings
        .iter()
        .find(|item| item["check"] == "header_dnt")
        .unwrap_or_else(|| panic!("expected header_dnt finding: {answer}"));
    assert_eq!(dnt["expected"], "1", "{answer}");
    assert_eq!(dnt["observed"], Value::Null, "{answer}");
    let gpc = findings
        .iter()
        .find(|item| item["check"] == "header_sec_gpc")
        .unwrap_or_else(|| panic!("expected header_sec_gpc finding: {answer}"));
    assert_eq!(gpc["expected"], Value::Null, "{answer}");
    assert_eq!(gpc["observed"], "1", "{answer}");
}

const CONSISTENCY_PROBE_HARNESS: &str = r#"
import assert from "node:assert/strict";
import fs from "node:fs";
import vm from "node:vm";

const source = fs.readFileSync(process.argv[1], "utf8");

async function runProbe({ isWorker = false, isSubframe = false, overrides = {} } = {}) {
  const posted = [];
  let requestedHints = null;

  const navProto = {};
  const nativeGetters = {
    webdriver: () => overrides.webdriver ?? false,
    userAgent: () => overrides.userAgent ?? "Mozilla/5.0 Chrome/156.0.0.0 Safari/537.36",
    appVersion: () => "5.0 Chrome/156.0.0.0 Safari/537.36",
    platform: () => "Linux x86_64",
    language: () => overrides.language ?? "en-US",
    languages: () => overrides.languages ?? ["en-US", "en"],
    hardwareConcurrency: () => 8,
    deviceMemory: () => 8,
  };
  if (!isWorker) {
    nativeGetters.pdfViewerEnabled = () => overrides.pdfViewerEnabled ?? true;
    const defaultMime = { type: "application/pdf", enabledPlugin: null };
    const defaultPlugin = { name: "PDF Viewer", length: 1, 0: defaultMime };
    defaultMime.enabledPlugin = defaultPlugin;
    nativeGetters.plugins = () => overrides.plugins ?? [defaultPlugin];
    nativeGetters.mimeTypes = () => overrides.mimeTypes ?? [defaultMime];
  }

  for (const [name, fn] of Object.entries(nativeGetters)) {
    // `.bind(null)` produces a spec-native bound function (`function () { [native code] }`),
    // while an un-bound JS arrow simulates a script-patched prototype getter.
    const getter = overrides.patchedGetter === name ? fn : fn.bind(null);
    Object.defineProperty(navProto, name, {
      get: getter,
      configurable: true,
      enumerable: true,
    });
  }

  const navigator = Object.create(navProto);
  if (overrides.ownNavigatorProp) {
    Object.defineProperty(navigator, overrides.ownNavigatorProp, {
      value: false,
      configurable: true,
    });
  }
  navigator.userAgentData = {
    brands: [{ brand: "Chromium", version: "156" }],
    mobile: false,
    platform: "Linux",
    async getHighEntropyValues(hints) {
      requestedHints = [...hints];
      return {
        architecture: "x86",
        bitness: "64",
        formFactors: overrides.formFactors ?? ["Desktop"],
        fullVersionList: [{ brand: "Chromium", version: "156.0.0.0" }],
        model: "",
        platformVersion: "6.8.0",
        wow64: false,
      };
    },
  };
  if ("gpu" in overrides) {
    navigator.gpu = overrides.gpu;
  } else {
    const limitsProto = {};
    Object.defineProperty(limitsProto, "maxTextureDimension2D", {
      enumerable: true,
      get: () => overrides.gpuLimit ?? 8192,
    });
    Object.defineProperty(limitsProto, "maxBindGroups", {
      enumerable: true,
      get: () => 4,
    });
    const limits = Object.create(limitsProto);
    navigator.gpu = {
      async requestAdapter() {
        return {
          info: {
            vendor: overrides.gpuVendor ?? "amd",
            architecture: "rdna3",
            device: "0x744c",
            description: "AMD Radeon",
            isFallbackAdapter: overrides.gpuFallback ?? false,
          },
          features: new Set(overrides.gpuFeatures ?? ["texture-compression-bc", "bgra8unorm-storage"]),
          limits,
        };
      },
    };
  }

  const sandbox = {
    navigator,
    Intl: {
      DateTimeFormat: () => ({
        resolvedOptions: () => ({
          timeZone: "UTC",
          locale: overrides.intlDateLocale ?? "en-US",
        }),
      }),
      NumberFormat: () => ({
        resolvedOptions: () => ({
          locale: overrides.intlNumberLocale ?? "en-US",
        }),
      }),
    },
    WebAssembly: overrides.webAssembly ?? WebAssembly,
    ArrayBuffer,
    Float32Array,
    Uint8Array,
    DataView,
    BigInt,
    Date,
    Object,
    Array,
    Set,
    String,
    Boolean,
    Number,
    Function,
    Promise,
    JSON,
    Error,
    fetch: async (_url, init) => {
      posted.push(JSON.parse(init.body));
      return { ok: true, status: 204 };
    },
  };
  sandbox.self = sandbox;
  if (!isWorker) {
    sandbox.window = sandbox;
    sandbox.top = isSubframe ? {} : sandbox;
    sandbox.chrome = overrides.chrome !== undefined ? overrides.chrome : { runtime: {} };
    sandbox.outerWidth = overrides.outerWidth ?? 1296;
    sandbox.innerWidth = overrides.innerWidth ?? 1280;
    sandbox.outerHeight = overrides.outerHeight ?? 808;
    sandbox.innerHeight = overrides.innerHeight ?? 720;
    sandbox.screen = { width: 1920, height: 1080, availWidth: 1920, availHeight: 1040, colorDepth: 24 };
    sandbox.devicePixelRatio = 1;
    const scheme = overrides.colorScheme ?? "light";
    sandbox.matchMedia = (query) => ({
      matches:
        scheme === "both" ||
        (scheme === "dark" && query.includes("dark")) ||
        (scheme === "light" && query.includes("light")),
    });
  }

  vm.runInNewContext(source, sandbox);
  const values = await sandbox.consistencyProbe(isWorker ? "/dedicated-worker.js" : "/");
  return { values, requestedHints, posted };
}

// 1. Negative controls: clean top-level window, cross-origin iframe, and worker agree.
const main = await runProbe();
const frame = await runProbe({ isSubframe: true });
const worker = await runProbe({ isWorker: true });

assert.ok(main.requestedHints.includes("formFactors"), "formFactors must be requested");
assert.deepEqual(main.values.ua_form_factors, ["Desktop"]);
assert.deepEqual(frame.values.ua_form_factors, ["Desktop"]);
assert.deepEqual(worker.values.ua_form_factors, ["Desktop"]);

assert.equal(main.values.webgpu_adapter.vendor, "amd");
assert.equal(main.values.webgpu_adapter.architecture, "rdna3");
assert.equal(main.values.webgpu_adapter.device, "0x744c");
assert.equal(main.values.webgpu_adapter.description, "AMD Radeon");
assert.equal(main.values.webgpu_adapter.isFallbackAdapter, false);
assert.match(main.values.webgpu_adapter.limits_features_digest, /^[0-9a-f]{16}$/);
assert.deepEqual(worker.values.webgpu_adapter, main.values.webgpu_adapter);

assert.match(main.values.cpu_nan_bytes, /^[0-9a-f]{8}$/);
assert.equal(worker.values.cpu_nan_bytes, main.values.cpu_nan_bytes);

assert.match(main.values.cpu_wasm_relaxed_simd, /^[0-9a-f]{16}$/);
assert.equal(worker.values.cpu_wasm_relaxed_simd, main.values.cpu_wasm_relaxed_simd);

assert.equal(main.values.chrome_runtime_present, true);
assert.equal(frame.values.chrome_runtime_present, true);
assert.equal(worker.values.chrome_runtime_present, null);

assert.deepEqual(main.values.outer_inner_delta, { width: 16, height: 88 });
assert.equal(frame.values.outer_inner_delta, null);
assert.equal(worker.values.outer_inner_delta, null);

assert.equal(main.values.pdf_viewer_enabled, true);
assert.equal(frame.values.pdf_viewer_enabled, true);
assert.equal(worker.values.pdf_viewer_enabled, null);

assert.equal(main.values.plugins_mime_coherent, true);
assert.equal(frame.values.plugins_mime_coherent, true);
assert.equal(worker.values.plugins_mime_coherent, null);

assert.equal(main.values.native_getter_integrity, true);
assert.equal(frame.values.native_getter_integrity, true);
assert.equal(worker.values.native_getter_integrity, true);

assert.equal(main.values.match_media_prefers_color_scheme, "light");
assert.equal(frame.values.match_media_prefers_color_scheme, "light");
assert.equal(worker.values.match_media_prefers_color_scheme, null);

assert.deepEqual(main.values.intl_resolved_locale, {
  date_time: "en-US",
  number: "en-US",
  coherent: true,
});
assert.deepEqual(worker.values.intl_resolved_locale, main.values.intl_resolved_locale);

// 2. Positive controls: every added surface reflects perturbations deterministically.
const noGpu = await runProbe({ overrides: { gpu: undefined } });
assert.equal(noGpu.values.webgpu_adapter, null);

const fallbackGpu = await runProbe({
  overrides: { gpuVendor: "google", gpuFallback: true, gpuLimit: 4096 },
});
assert.equal(fallbackGpu.values.webgpu_adapter.isFallbackAdapter, true);
assert.notEqual(
  fallbackGpu.values.webgpu_adapter.limits_features_digest,
  main.values.webgpu_adapter.limits_features_digest,
);

const noRelaxedSimd = await runProbe({
  overrides: { webAssembly: { validate: () => false } },
});
assert.equal(noRelaxedSimd.values.cpu_wasm_relaxed_simd, null);

const mobileFactors = await runProbe({ overrides: { formFactors: ["Mobile"] } });
assert.notDeepEqual(mobileFactors.values.ua_form_factors, main.values.ua_form_factors);

const headlessSwitch = await runProbe({
  overrides: {
    chrome: {},
    outerWidth: 1280,
    innerWidth: 1280,
    outerHeight: 720,
    innerHeight: 720,
    pdfViewerEnabled: false,
    plugins: [{ name: "FakePlugin", length: 0 }],
    mimeTypes: [],
    patchedGetter: "webdriver",
    colorScheme: "both",
    language: "fr-FR",
  },
});
assert.equal(headlessSwitch.values.chrome_runtime_present, false);
assert.deepEqual(headlessSwitch.values.outer_inner_delta, { width: 0, height: 0 });
assert.equal(headlessSwitch.values.pdf_viewer_enabled, false);
assert.equal(headlessSwitch.values.plugins_mime_coherent, false);
assert.equal(headlessSwitch.values.native_getter_integrity, false);
assert.equal(headlessSwitch.values.match_media_prefers_color_scheme, "inconsistent");
assert.equal(headlessSwitch.values.intl_resolved_locale.coherent, false);

const ownPropTamper = await runProbe({
  isWorker: true,
  overrides: { ownNavigatorProp: "userAgent" },
});
assert.equal(ownPropTamper.values.native_getter_integrity, false);
"#;

/// Hermetic positive and negative controls for every Rung 1 client-side
/// consistency probe surface added in #4636 (WebGPU, CPU ISA NaN + WASM
/// Relaxed SIMD, `ua_form_factors`, and launch-switch / headless-artifact
/// checks across main frame, cross-origin iframe, and worker contexts).
#[test]
fn consistency_probe_reports_webgpu_cpu_isa_form_factors_and_launch_switch_surfaces() {
    let env = goodfetch_test_support::TestEnv::new();
    let probe_js =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("pages/consistency/probe.js");
    let output = env
        .process_command("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(CONSISTENCY_PROBE_HARNESS)
        .arg(&probe_js)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("node executes consistency probe.js unit test");
    assert!(
        output.status.success(),
        "consistency probe.js test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

const DETECTOR_RUNNER_HARNESS: &str = r##"
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [runnerPath, vendorDir, slug, assetFile, mountId] = process.argv.slice(1);
const runnerSource = fs.readFileSync(runnerPath, "utf8");
const assetAbsPath = path.resolve(vendorDir, assetFile);
const assetUrl = pathToFileURL(assetAbsPath).href;

class NodeEl {
  constructor(tag, docFactory) {
    this.tagName = String(tag).toUpperCase();
    this._docFactory = docFactory;
    this.id = "";
    this.className = "";
    this.style = { setProperty() {}, getPropertyValue: () => "", color: "", font: "" };
    this.dataset = {};
    this.childNodes = [];
    this.parentNode = null;
    this._html = "";
    this._text = "";
    this._attrs = {};
    this._listeners = {};
  }
  get children() { return this.childNodes; }
  get firstChild() { return this.childNodes[0] || null; }
  get firstElementChild() { return this.childNodes[0] || null; }
  get textContent() {
    if (this._text) return this._text;
    if (this._html) return this._html.replace(/<[^>]*>/g, "");
    return this.childNodes.map((c) => c.textContent).join("");
  }
  set textContent(v) { this._text = String(v); this._html = ""; }
  get innerHTML() { return this._html; }
  set innerHTML(v) {
    this._html = String(v);
    this._text = "";
    this.childNodes = [];
    if (this._html.includes("<iframe>")) {
      const wrap = new NodeEl("div", this._docFactory);
      const iframe = this._docFactory.createElement("iframe");
      wrap.appendChild(iframe);
      this.appendChild(wrap);
    } else if (this._html.includes('id="fingerprint-data"')) {
      this.id = "fingerprint-data";
      const header = new NodeEl("div", this._docFactory);
      header.className = "fingerprint-header";
      const creepFp = new NodeEl("div", this._docFactory);
      creepFp.id = "creep-fingerprint";
      creepFp.className = "ellipsis-all";
      creepFp._text = "FP ID: Computing...";
      const fuzzy = new NodeEl("div", this._docFactory);
      fuzzy.id = "fuzzy-fingerprint";
      header.appendChild(creepFp);
      header.appendChild(fuzzy);
      this.appendChild(header);
    } else if (this._html.includes('id="fuzzy-fingerprint"')) {
      this.id = "fuzzy-fingerprint";
      const m = this._html.match(/class="unblurred">([^<]+)</);
      if (m) {
        const span = new NodeEl("span", this._docFactory);
        span.className = "unblurred";
        span._text = m[1];
        this.appendChild(span);
      }
    } else if (this._html.includes("FP ID:")) {
      this.className = "ellipsis-all";
      this._text = this._html.replace(/<[^>]*>/g, "").trim();
    }
  }
  get content() { return this; }
  setAttribute(k, v) {
    this._attrs[k] = String(v);
    if (k === "id") this.id = String(v);
    if (k === "class") this.className = String(v);
  }
  getAttribute(k) {
    if (k === "id") return this.id || null;
    if (k === "class") return this.className || null;
    return this._attrs[k] ?? null;
  }
  appendChild(c) {
    if (c) {
      c.parentNode = this;
      this.childNodes.push(c);
      if (c.tagName === "SCRIPT" && c.src) {
        const code = fs.readFileSync(new URL(c.src), "utf8");
        new Function(code)();
        queueMicrotask(() => {
          for (const fn of c._listeners.load || []) fn();
        });
      } else if (typeof c.onload === "function") {
        queueMicrotask(() => c.onload());
      }
    }
    return c;
  }
  append(...nodes) { for (const n of nodes) if (typeof n === "object" && n) this.appendChild(n); }
  removeChild(c) { const i = this.childNodes.indexOf(c); if (i >= 0) this.childNodes.splice(i, 1); return c; }
  replaceChild(n, o) { const i = this.childNodes.indexOf(o); if (i >= 0) { n.parentNode = this; this.childNodes[i] = n; } return o; }
  remove() { this.parentNode?.removeChild(this); }
  addEventListener(ev, fn) { (this._listeners[ev] ||= []).push(fn); }
  getContext() { return null; }
  getBoundingClientRect() { return { width: 100, height: 20, top: 0, left: 0, right: 100, bottom: 20, x: 0, y: 0 }; }
  getClientRects() { return [this.getBoundingClientRect()]; }
  getElementsByTagName(tag) {
    const upper = String(tag).toUpperCase();
    return walk(this, (n) => n !== this && n.tagName === upper);
  }
  getElementsByClassName() { return []; }
}

const walk = (node, pred, out = []) => {
  if (pred(node)) out.push(node);
  for (const c of node.childNodes || []) walk(c, pred, out);
  return out;
};

const makeDoc = (isTop) => {
  const doc = {};
  const root = new NodeEl("html", doc);
  const head = new NodeEl("head", doc);
  const body = new NodeEl("body", doc);
  root.appendChild(head);
  root.appendChild(body);
  Object.assign(doc, {
    createElement: (t) => {
      const el = new NodeEl(t, doc);
      if (el.tagName === "IFRAME") {
        const subDoc = makeDoc(false);
        const subWin = Object.create(globalThis);
        Object.defineProperties(subWin, {
          document: { value: subDoc, configurable: true },
          window: { value: subWin, configurable: true },
          self: { value: subWin, configurable: true },
        });
        el.contentDocument = subDoc;
        el.contentWindow = subWin;
        if (isTop) {
          globalThis[globalThis.length] = subWin;
          globalThis.length += 1;
        }
      }
      return el;
    },
    createElementNS: (_ns, t) => new NodeEl(t, doc),
    importNode: (node) => node,
    documentElement: root,
    head,
    body,
    readyState: "complete",
    cookie: "",
    fonts: { ready: Promise.resolve(), add() {}, delete() {}, check: () => false, [Symbol.iterator]: function*() {} },
    getElementById: (id) => walk(root, (n) => n.id === id)[0] || null,
    getElementsByClassName: () => [],
    getElementsByTagName: (tag) => root.getElementsByTagName(tag),
    querySelector: (sel) => {
      if (sel === "#fuzzy-fingerprint .unblurred") {
        const f = walk(root, (n) => n.id === "fuzzy-fingerprint")[0];
        return f ? walk(f, (n) => n.className === "unblurred")[0] || null : null;
      }
      return null;
    },
    querySelectorAll: (sel) => {
      if (sel.includes("#creep-fingerprint")) {
        return walk(root, (n) => n.id === "creep-fingerprint" || n.className.includes("ellipsis-all"));
      }
      return [];
    },
  });
  return doc;
};

globalThis.window = globalThis;
globalThis.self = globalThis;
globalThis.top = globalThis;
globalThis.length = 0;
globalThis.addEventListener = () => {};
globalThis.innerWidth = 1280;
globalThis.innerHeight = 720;
globalThis.outerWidth = 1296;
globalThis.outerHeight = 808;
globalThis.devicePixelRatio = 1;
globalThis.location = new URL(`https://access.test/detectors/${slug}?role=candidate&session=s1&load=1`);
globalThis.screen = { width: 1920, height: 1080, availWidth: 1920, availHeight: 1040, colorDepth: 24, pixelDepth: 24 };
globalThis.matchMedia = () => ({ matches: false });
globalThis.getComputedStyle = () => ({ getPropertyValue: () => "", color: "rgb(0, 0, 0)", font: "16px sans-serif" });
globalThis.Element = NodeEl;
globalThis.HTMLElement = NodeEl;
globalThis.DocumentFragment = NodeEl;
globalThis.CSS = { supports: () => false };
globalThis.document = makeDoc(true);

if (mountId) {
  const mount = globalThis.document.createElement("div");
  mount.id = mountId;
  globalThis.document.body.appendChild(mount);
}

const currentScript = globalThis.document.createElement("script");
currentScript.setAttribute("data-reports", "/reports");
currentScript.setAttribute("data-detector", slug);
currentScript.setAttribute("data-asset", assetUrl);
globalThis.document.currentScript = currentScript;

Object.defineProperty(globalThis, "navigator", {
  configurable: true,
  value: {
    userAgent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36",
    appVersion: "5.0 (X11)",
    vendor: "Google Inc.",
    platform: "Linux x86_64",
    language: "en-US",
    languages: ["en-US", "en"],
    hardwareConcurrency: 8,
    deviceMemory: 8,
    maxTouchPoints: 0,
    webdriver: slug === "fpscanner" || slug === "botd",
    plugins: [],
    mimeTypes: [],
    cookieEnabled: true,
    doNotTrack: null,
  },
});

const posted = [];
globalThis.fetch = async (_url, init) => {
  posted.push(JSON.parse(init.body));
  return { ok: true, status: 204 };
};

console.log = () => {};
console.error = () => {};
console.group = () => {};
console.groupCollapsed = () => {};
console.groupEnd = () => {};
console.warn = () => {};

new Function(runnerSource)();

const deadline = Date.now() + 8000;
while (Date.now() < deadline) {
  if (posted.some((p) => p.check === "ran" || p.check === "detector_error")) {
    break;
  }
  await new Promise((r) => setTimeout(r, 25));
}

const err = posted.find((p) => p.check === "detector_error");
assert.equal(err, undefined, `detector_runner emitted detector_error: ${JSON.stringify(err)}`);
const report = posted.find((p) => p.check === "detector_report");
assert.ok(report, `missing detector_report in ${JSON.stringify(posted)}`);
assert.ok(posted.some((p) => p.check === "ran" && p.observed === "content"), "missing ran=content");
process.stdout.write(report.observed + "\n");
process.exit(0);
"##;

/// Executes the real `detector-runner.js` against all five real vendored MIT
/// bundles (`fpscanner.es.js`, `botd.esm.js`, `creepjs.js` mounting the exact
/// DOM element served by `/detectors/creepjs`, `fingerprintjs.umd.min.js`, and
/// `thumbmarkjs.esm.js`) and feeds each real report into the server oracle so
/// invocation or schema mismatches fail CI immediately (#4635, F1/F2/F12).
#[rstest]
#[case::fpscanner("access/6", "fpscanner", "/detectors/fpscanner", "fpscanner.es.js")]
#[case::botd("access/7", "botd", "/detectors/botd", "botd.esm.js")]
#[case::creepjs("access/8", "creepjs", "/detectors/creepjs", "creepjs.js")]
#[case::fingerprintjs(
    "access/9",
    "fingerprintjs",
    "/detectors/fingerprintjs",
    "fingerprintjs.umd.min.js"
)]
#[case::thumbmarkjs(
    "access/10",
    "thumbmarkjs",
    "/detectors/thumbmarkjs",
    "thumbmarkjs.esm.js"
)]
fn detector_runner_executes_real_vendored_bundles_and_reports_valid_payloads(
    #[case] task_id: &str,
    #[case] slug: &str,
    #[case] page_path: &str,
    #[case] asset_file: &str,
) {
    let proving_ground = ProvingGround::start(SEED);
    let url = start_url(&proving_ground, task_id);
    let base = origin(&url);
    let page = proving_ground.get(&url);
    assert_eq!(page.status, 200);
    let record = read_record(&page.body);

    let mount_id = if slug == "creepjs" {
        assert!(
            page.body.contains(r#"<div id="fingerprint-data"></div>"#),
            "CreepJS page must render #fingerprint-data mount node: {}",
            page.body
        );
        "fingerprint-data"
    } else {
        ""
    };

    let env = goodfetch_test_support::TestEnv::new();
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let runner_js = manifest_dir.join("pages/access/detector-runner.js");
    let asset = proving_ground.get(&format!("{base}/detectors/assets/{asset_file}"));
    assert_eq!(asset.status, 200);
    #[expect(
        clippy::disallowed_methods,
        reason = "this synchronous test gives Node the exact bundle the Proving ground served"
    )]
    std::fs::write(env.folder().join(asset_file), asset.body).expect("write the served bundle");

    let output = env
        .process_command("node")
        .arg("--input-type=module")
        .arg("-e")
        .arg(DETECTOR_RUNNER_HARNESS)
        .arg(&runner_js)
        .arg(env.folder())
        .arg(slug)
        .arg(asset_file)
        .arg(mount_id)
        .env("PATH", std::env::var_os("PATH").expect("PATH is set"))
        .output()
        .expect("node executes detector-runner.js against real vendored bundle");
    assert!(
        output.status.success(),
        "detector-runner.js failed for {slug}:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let raw_report = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let parsed: serde_json::Value =
        serde_json::from_str(&raw_report).expect("detector-runner emits valid JSON");
    assert_eq!(parsed["detector"], slug, "{parsed}");

    match slug {
        "fpscanner" => {
            assert_eq!(parsed["bot"], true, "{parsed}");
            let triggered = parsed["triggered"].as_array().expect("triggered array");
            assert!(
                triggered.iter().any(|v| v == "hasWebdriver"),
                "expected hasWebdriver from real fpscanner.es.js with webdriver=true: {parsed}"
            );
            let fsid = parsed["fingerprint_id"]
                .as_str()
                .expect("real fpscanner fsid");
            assert!(fsid.starts_with("FS1"), "unexpected fsid `{fsid}`");
        }
        "botd" => {
            assert_eq!(parsed["bot"], true, "{parsed}");
            assert!(
                !parsed["triggered"]
                    .as_array()
                    .expect("triggered array")
                    .is_empty(),
                "expected real BotD detection with webdriver=true: {parsed}"
            );
        }
        "creepjs" | "fingerprintjs" | "thumbmarkjs" => {
            let visitor_id = parsed["visitor_id"]
                .as_str()
                .expect("non-empty visitor_id string");
            assert!(
                visitor_id.len() >= 16 && visitor_id.bytes().all(|b| b.is_ascii_hexdigit()),
                "expected hex visitor_id from real {slug} bundle, got `{visitor_id}` ({parsed})"
            );
        }
        other => panic!("unexpected detector `{other}`"),
    }

    // Feed the real report (as both control baseline and candidate) into the
    // server oracle to prove `DetectorReport` accepts the exact runner payload.
    let mut control = parsed.clone();
    control["role"] = json!("control");
    post_report(
        &proving_ground,
        &base,
        page_path,
        "detector_report",
        &control.to_string(),
    );
    post_report(
        &proving_ground,
        &base,
        page_path,
        "detector_report",
        &raw_report,
    );
    post_report(&proving_ground, &base, page_path, "ran", "content");

    let judged = proving_ground.judge(&submission(task_id, "success", &[record]));
    assert_eq!(judged["outcome"], "verified", "{judged}");
    assert!(checks(&judged).is_empty(), "{judged}");
}
