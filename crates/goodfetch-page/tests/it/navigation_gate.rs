//! The page's navigation gate and lease check at each of their call sites
//! (spec #577's `page_value`; ADRs 0087, 0093, 0118 and 0121), through a
//! Recording gate on every page of an in-process engine (ADR 0125), against
//! real Chrome for Testing and the Proving ground. Story 112 and 113 are
//! made tested by Foxhound's cases (A05-66), which drive these interfaces;
//! these tests declare the error they raise.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::time::Duration;

use goodfetch_engine::lease::LeaseEnded;
use goodfetch_page::page_value::{Kept, NavigationKind};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::page::SitePreference;
use goodfetch_protocol::settings::TIMEOUT_NAVIGATION;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::path_of;
use serde_json::{Map, Value, json};

use crate::handler_page::{
    Program, RUN, settled, settled_or, with_handler_page, with_handler_page_and_blocks,
};

/// The navigation test whose page links to `/b`.
const HISTORY: &str = "2.navigation.test";

/// The access family's host, whose popup page opens a popup.
const POPUP_HOST: &str = "1.access.test";

/// The fetch edge pages: redirects and refresh stubs.
const FETCH_EDGE: &str = "fetch-edge.test";

/// The held `page.goto`'s own `timeout`, in milliseconds. A call's own
/// timeout bounds that navigation alone; the Run's `timeout.navigation`
/// also bounds each command of the browser's launch and of each page's
/// opening, which a loaded host stretches past a few seconds (fix-queue
/// 121), so the Run keeps its default.
const GOTO_TIMEOUT_MS: u64 = 3_000;

/// How long the gate holds the goto's permit: past `GOTO_TIMEOUT_MS`, so a
/// wait that counted against the timeout would fail the call.
const PAST_THE_GOTO_TIMEOUT: Duration = Duration::from_millis(GOTO_TIMEOUT_MS + 1_000);

/// How long the gate holds the permit of a call that takes no timeout of
/// its own (`page.request`, `page.reload`): past `timeout.navigation`'s
/// default, which bounds it. The Run keeps that default rather than a
/// shorter one, which would bound its Session's browser context and page
/// openings below what every other browser test gives them.
fn past_the_navigation_timeout() -> Duration {
    let default = (TIMEOUT_NAVIGATION.default)()
        .as_u64()
        .expect("invariant: `timeout.navigation`'s default is milliseconds");
    Duration::from_millis(default + 1_000)
}

/// Each request the gate admitted from the `from`th on, as its path and
/// kind.
fn admitted_since(gate: &RecordingGate, from: usize) -> Vec<(String, NavigationKind)> {
    gate.admitted()
        .into_iter()
        .skip(from)
        .map(|navigation| {
            let path = path_of(&navigation.url).map_or(navigation.url.clone(), str::to_owned);
            (path, navigation.kind)
        })
        .collect()
}

/// Runs `step` on `program` and answers what the gate admitted for it once
/// `count` requests were.
async fn admitted_by(
    gate: &RecordingGate,
    program: &mut Program,
    count: usize,
    step: impl AsyncFnOnce(&mut Program),
) -> Vec<(String, NavigationKind)> {
    let from = gate.admitted().len();
    step(program).await;
    settled_or(
        || gate.admitted().len() >= from + count,
        || format!("admitted {:?}", gate.admitted()),
    )
    .await;
    admitted_since(gate, from)
}

/// The gate is asked once for each main-frame navigation, whatever starts
/// it, and once for each redirect or refresh hop and each `page.request`,
/// on every page of its Session, one opened later included.
/// Covers: operation:page.goto, operation:page.reload, operation:page.go_back, operation:locator.click, operation:page.request, operation:run.new_page
#[test]
fn the_gate_admits_each_main_frame_navigation_and_each_hop_once() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        let document = |path: &str| (path.to_owned(), NavigationKind::Document);
        let redirect = |path: &str| (path.to_owned(), NavigationKind::Redirect);

        let goto = admitted_by(&gate, program, 1, async |program| {
            program.goto(HISTORY, "/").await;
        })
        .await;
        let click = admitted_by(&gate, program, 1, async |program| {
            let clicked = program
                .call(
                    "locator.click",
                    &json!({ "locator": { "page_id": program.page, "selector": "#next" } }),
                )
                .await;
            assert!(clicked.get("result").is_some(), "{clicked}");
        })
        .await;
        let back = admitted_by(&gate, program, 1, async |program| {
            program.on_page("page.go_back", json!({})).await;
        })
        .await;
        let reload = admitted_by(&gate, program, 1, async |program| {
            program.on_page("page.reload", json!({})).await;
        })
        .await;
        let hops = admitted_by(&gate, program, 3, async |program| {
            program.goto(FETCH_EDGE, "/redirect/hops/2").await;
        })
        .await;
        let refresh = admitted_by(&gate, program, 2, async |program| {
            program.goto(FETCH_EDGE, "/refresh/meta/0").await;
        })
        .await;
        let script = admitted_by(&gate, program, 2, async |program| {
            program.goto(FETCH_EDGE, "/refresh/script").await;
        })
        .await;
        let request = admitted_by(&gate, program, 1, async |program| {
            let url = program.proving_ground.url(HISTORY, "/b");
            let sent = program.on_page("page.request", json!({ "url": url })).await;
            assert!(sent.get("result").is_some(), "{sent}");
        })
        .await;
        let another_page = admitted_by(&gate, program, 1, async |program| {
            let opened = program
                .call("run.new_page", &json!({ "run_id": RUN }))
                .await;
            program.page = opened["result"]["page_id"]
                .as_str()
                .unwrap_or_else(|| panic!("no page opened: {opened}"))
                .to_owned();
            program.goto(HISTORY, "/b").await;
        })
        .await;
        // Nothing more was asked once each settled.
        let total = gate.admitted().len();
        // A page whose Session registered no response observer keeps none.
        assert_eq!(gate.observed(), Vec::new());

        assert_eq!(
            (
                goto,
                click,
                back,
                reload,
                hops,
                refresh,
                script,
                request,
                another_page,
                total
            ),
            (
                vec![document("/")],
                vec![document("/b")],
                vec![document("/")],
                vec![document("/")],
                vec![
                    document("/redirect/hops/2"),
                    redirect("/redirect/hops/1"),
                    redirect("/redirect/hops/0"),
                ],
                vec![document("/refresh/meta/0"), document("/target")],
                vec![document("/refresh/script"), document("/target")],
                vec![("/b".to_owned(), NavigationKind::Request)],
                vec![document("/b")],
                13,
            )
        );
    });
}

/// The path of each send the gate heard from the `from`th on.
fn sent_since(gate: &RecordingGate, from: usize) -> Vec<String> {
    gate.sent()
        .iter()
        .skip(from)
        .filter_map(|url| path_of(url).map(str::to_owned))
        .collect()
}

/// The gate hears each request it admitted as it leaves the browser, so
/// a delay counts from the send rather than the admission (ADR 0086): a
/// navigation and a `page.request` once the browser took the command that
/// sends them on, and the Session's first request, which its egress relay
/// answers `407`, again once the browser took the relay's credentials,
/// since it leaves only then.
/// Covers: operation:page.goto, operation:page.request
#[test]
fn the_gate_hears_each_request_it_admitted_as_it_leaves_the_browser() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        let first = sent_since(&gate, 0);
        let from = gate.sent().len();
        program.goto(HISTORY, "/b").await;
        let second = sent_since(&gate, from);
        let from = gate.sent().len();
        let url = program.proving_ground.url(HISTORY, "/c");
        let sent = program.on_page("page.request", json!({ "url": url })).await;
        assert!(sent.get("result").is_some(), "{sent}");
        let request = sent_since(&gate, from);

        assert_eq!(
            (first, second, request),
            (
                vec!["/".to_owned(), "/".to_owned()],
                vec!["/b".to_owned()],
                vec!["/c".to_owned()],
            ),
            "{:?}",
            gate.sent()
        );
    });
}

/// The Error code, the reason and the URL's path of a call's refusal.
fn refusal(answer: &Value) -> (Value, Value, Option<String>) {
    let data = &answer["error"]["data"];
    (
        data["code"].clone(),
        data["reason"].clone(),
        data["url"].as_str().and_then(path_of).map(str::to_owned),
    )
}

/// The first of `lines` whose `url` at `pointer` ends with `suffix`.
fn ending_with(lines: Vec<Value>, pointer: &str, suffix: &str) -> Value {
    lines
        .into_iter()
        .find(|line| {
            line.pointer(pointer)
                .and_then(Value::as_str)
                .is_some_and(|url| url.ends_with(suffix))
        })
        .unwrap_or_default()
}

/// A refusal raises `site_preferences_refused` with its reason from the
/// call that asked: a navigation never leaves the browser, a refused
/// `page.request` answers no response, and a document refused once its
/// response arrived leaves the page on a blank document.
/// Covers: error:site_preferences_refused, operation:page.goto, operation:page.request, operation:page.formats
#[test]
fn a_refusal_raises_site_preferences_refused_from_the_call_that_asked() {
    let gate = RecordingGate::new();
    gate.refuse("/private-goto", SitePreference::RobotsTxt);
    gate.refuse("/private-request", SitePreference::CrawlDelay);
    gate.refuse_documents("/target", SitePreference::UseSignals);
    with_handler_page(&gate, Map::new(), async |program| {
        let goto = program.proving_ground.url(HISTORY, "/private-goto");
        let refused_goto = program.on_page("page.goto", json!({ "url": goto })).await;
        let request = program.proving_ground.url(HISTORY, "/private-request");
        let refused_request = program
            .on_page("page.request", json!({ "url": request }))
            .await;
        let document = program.proving_ground.url(FETCH_EDGE, "/target");
        let refused_document = program
            .on_page("page.goto", json!({ "url": document }))
            .await;
        let left = program
            .on_page("page.formats", json!({ "formats": { "markdown": true } }))
            .await;

        assert_eq!(
            (
                refusal(&refused_goto),
                program.requested(HISTORY, "/private-goto"),
                refusal(&refused_request),
                refused_request.get("result").is_none(),
                program.requested(HISTORY, "/private-request"),
                refusal(&refused_document),
                left["result"]["markdown"].as_str().map(str::trim),
            ),
            (
                (
                    json!("site_preferences_refused"),
                    json!("robots_txt"),
                    Some("/private-goto".to_owned())
                ),
                false,
                (
                    json!("site_preferences_refused"),
                    json!("crawl_delay"),
                    Some("/private-request".to_owned())
                ),
                true,
                false,
                (
                    json!("site_preferences_refused"),
                    json!("use_signals"),
                    Some("/target".to_owned())
                ),
                Some(""),
            )
        );
    });
}

/// A navigation no call waits on, such as a click's, is aborted as a
/// `page.request_failed` naming the refusal, which the Run trace records,
/// and the page keeps its document.
/// Covers: error:site_preferences_refused, operation:locator.click, event:page.request_failed
#[test]
fn a_refused_navigation_no_call_waits_on_is_aborted_and_the_page_keeps_its_document() {
    let gate = RecordingGate::new();
    gate.refuse("/b", SitePreference::RobotsTxt);
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        program.listen("request_failed").await;
        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": program.page, "selector": "#next" } }),
            )
            .await;
        program
            .until_event("page.request_failed", |request| {
                request["url"].as_str().and_then(path_of) == Some("/b")
            })
            .await;
        let aborted = ending_with(program.events("page.request_failed"), "/url", "/b");
        let kept = program
            .on_page("page.formats", json!({ "formats": {} }))
            .await;
        settled(|| ending_with(program.request_log(), "/data/url", "/b") != Value::Null).await;
        let recorded = ending_with(program.request_log(), "/data/url", "/b");

        assert_eq!(
            (
                clicked.get("result").is_some(),
                aborted["failure"]["error"]["code"].clone(),
                aborted["failure"]["error"]["reason"].clone(),
                kept["result"]["url"]
                    .as_str()
                    .and_then(path_of)
                    .map(str::to_owned),
                program.requested(HISTORY, "/b"),
                recorded["data"]["failure"]["error"]["code"].clone(),
            ),
            (
                true,
                json!("site_preferences_refused"),
                json!("robots_txt"),
                Some("/".to_owned()),
                false,
                json!("site_preferences_refused"),
            )
        );
    });
}

/// A refusal no navigation call waits on raises from the waiters armed for
/// it: a `page.wait_for_url` and a `page.wait_for_response` armed for the
/// URL a click navigates to raise `site_preferences_refused` at once,
/// never `deadline_exceeded` at `timeout.wait`.
/// Covers: error:site_preferences_refused, operation:page.wait_for_url, operation:page.wait_for_response
#[test]
fn a_refused_navigation_raises_from_the_waiters_armed_for_it() {
    let gate = RecordingGate::new();
    gate.refuse("/b", SitePreference::RobotsTxt);
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(HISTORY, "/").await;
        let page = program.page.clone();
        let matcher = json!({ "kind": "glob", "pattern": "**/b" });
        let url = program
            .request(
                "page.wait_for_url",
                &json!({ "page_id": page, "url": matcher }),
            )
            .await;
        let response = program
            .request(
                "page.wait_for_response",
                &json!({ "page_id": page, "url": matcher }),
            )
            .await;
        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": page, "selector": "#next" } }),
            )
            .await;
        let waited_url = program.answer(url).await;
        let waited_response = program.answer(response).await;

        assert_eq!(
            (
                clicked.get("result").is_some(),
                refusal(&waited_url),
                refusal(&waited_response),
            ),
            (
                true,
                (
                    json!("site_preferences_refused"),
                    json!("robots_txt"),
                    Some("/b".to_owned())
                ),
                (
                    json!("site_preferences_refused"),
                    json!("robots_txt"),
                    Some("/b".to_owned())
                ),
            )
        );
    });
}

/// The lease check is asked before each command the page sends, a
/// `page.request`'s included: once the lease ended, a navigation, a
/// `page.request` or a click raises the error the lease check gives (the
/// Recording gate's `call_cancelled`, Foxhound's `attempt_ended`) and
/// nothing reaches the site; that moves the page to `Closing` (spec #594's
/// P31), so its next call raises `closed`.
#[rstest::rstest]
/// Covers: operation:page.goto
#[case::a_navigation("page.goto", "/after-goto")]
/// Covers: operation:page.request
#[case::a_page_request("page.request", "/after-request")]
/// Covers: operation:locator.click
#[case::a_click("locator.click", "/b")]
fn a_page_whose_lease_ended_sends_nothing_more(#[case] method: &str, #[case] path: &str) {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        let before = gate.lease_checks();
        program.goto(HISTORY, "/").await;
        let navigation_checks = gate.lease_checks() - before;
        let before = gate.lease_checks();
        let url = program.proving_ground.url(HISTORY, "/c");
        let sent = program.on_page("page.request", json!({ "url": url })).await;
        assert!(sent.get("result").is_some(), "{sent}");
        let request_checks = gate.lease_checks() - before;

        gate.end_lease(LeaseEnded::Lost);
        let refused = if method == "locator.click" {
            program
                .call(
                    method,
                    &json!({ "locator": { "page_id": program.page, "selector": "#next" } }),
                )
                .await
        } else {
            let url = program.proving_ground.url(HISTORY, path);
            program.on_page(method, json!({ "url": url })).await
        };
        let later = program
            .on_page(
                "page.goto",
                json!({ "url": program.proving_ground.url(HISTORY, "/after-close") }),
            )
            .await;
        let code = |answer: &Value| answer["error"]["data"]["code"].clone();

        assert_eq!(
            (
                navigation_checks > 0,
                request_checks > 0,
                code(&refused),
                code(&later),
                program.requested(HISTORY, path),
                program.requested(HISTORY, "/after-close"),
                program.requested(HISTORY, "/c"),
            ),
            (
                true,
                true,
                json!("call_cancelled"),
                json!("closed"),
                false,
                false,
                true,
            )
        );
    });
}

/// Time spent waiting for a permit counts against no timeout: a navigation
/// held at the gate past its own `timeout` and a `page.request` held past
/// `timeout.navigation` arrive, the lease is held through each wait, and
/// each permit is released once its navigation loaded or its response
/// arrived.
/// Covers: operation:page.goto, operation:page.request
#[test]
fn a_permit_wait_counts_against_no_timeout_and_holds_the_lease() {
    let gate = RecordingGate::new();
    gate.hold("/held-goto", PAST_THE_GOTO_TIMEOUT);
    gate.hold("/held-request", past_the_navigation_timeout());
    with_handler_page(&gate, Map::new(), async |program| {
        let goto = program
            .on_page(
                "page.goto",
                json!({
                    "url": program.proving_ground.url(HISTORY, "/held-goto"),
                    "timeout": GOTO_TIMEOUT_MS,
                }),
            )
            .await;
        let request = program
            .on_page(
                "page.request",
                json!({ "url": program.proving_ground.url(HISTORY, "/held-request") }),
            )
            .await;
        settled_or(
            || gate.released().len() >= 2,
            || format!("goto {goto}, request {request}"),
        )
        .await;
        let waits: Vec<(Option<String>, bool)> = gate
            .waits()
            .into_iter()
            .map(|wait| (path_of(&wait.url).map(str::to_owned), wait.ended))
            .collect();
        let released: Vec<Option<String>> = gate
            .released()
            .iter()
            .map(|url| path_of(url).map(str::to_owned))
            .collect();

        assert_eq!(
            (
                goto["result"]["response"]["status"].clone(),
                request["result"]["status"].clone(),
                waits,
                released,
            ),
            (
                json!(404),
                json!(404),
                vec![
                    (Some("/held-goto".to_owned()), true),
                    (Some("/held-request".to_owned()), true),
                ],
                vec![
                    Some("/held-goto".to_owned()),
                    Some("/held-request".to_owned())
                ],
            )
        );
    });
}

/// Running the Challenge ladder on a crawl handler page acquires and releases
/// `Lease::permit_wait` via `begin_excluded_wait`, preventing `timeout.handler`
/// from expiring while the ladder runs (ADR 0035, spec #599, #1058 AC 3).
/// Covers: story:8-77
#[test]
fn challenge_ladder_holds_permit_wait_to_exclude_handler_timeout() {
    use std::sync::Arc;

    use goodfetch_page::Party;
    use goodfetch_page::blocks::{Block, BlockClassifier};
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::page::PageResponse;

    struct ChallengeOn403;

    impl BlockClassifier for ChallengeOn403 {
        fn classify(&self, response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
            (response.status == 403).then_some(Block {
                cause: BlockCause::Challenge,
                rule: "test_challenge",
            })
        }
    }

    let gate = RecordingGate::new();
    let settings = Map::from_iter([
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 250, "challenge": 2_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);
    with_handler_page_and_blocks(&gate, Arc::new(ChallengeOn403), settings, async |program| {
        let url = program
            .proving_ground
            .url("5.access.test", "/corpus/interstitial");
        let reply = program.on_page("page.goto", json!({ "url": url })).await;
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("challenge_unsolved"),
            "expected challenge_unsolved on 403 challenge: {reply}"
        );
        let waits: Vec<(Option<String>, bool)> = gate
            .waits()
            .into_iter()
            .map(|wait| (path_of(&wait.url).map(str::to_owned), wait.ended))
            .collect();
        assert!(
            waits
                .iter()
                .any(|(path, ended)| path.as_deref() == Some("/corpus/interstitial") && *ended),
            "expected Challenge ladder to acquire and release Lease::permit_wait: {waits:?}"
        );
    });
}

/// The response observer Foxhound registers receives each response the
/// engine observes on the page whose URL its patterns match, with its body
/// cut at its byte cap, its whole length and its page named, those a
/// service worker answered included and marked so: one from its Cache
/// Storage, and one it fetched itself. One that matches nothing is never
/// passed to it.
/// Covers: operation:page.goto
#[test]
fn the_response_observer_receives_each_kept_response_with_its_body_a_service_workers_included() {
    let gate = RecordingGate::new();
    gate.observe(Kept {
        urls: vec![
            UrlPattern::glob("**/effects.js").unwrap(),
            UrlPattern::glob("**/cached.json*").unwrap(),
            UrlPattern::glob("**/network.json*").unwrap(),
        ],
        byte_cap: 8,
    });
    with_handler_page(&gate, Map::new(), async |program| {
        let went = program.goto(HISTORY, "/").await;
        program
            .goto("access.localhost", "/service-worker/?case=observed")
            .await;
        let observed_both = |gate: &RecordingGate| {
            let observed = gate.observed();
            ["/cached.json", "/network.json"]
                .iter()
                .all(|path| observed.iter().any(|response| response.url.contains(path)))
        };
        settled(|| observed_both(&gate)).await;
        let mut observed: Vec<(Option<String>, u16, bool, usize)> = gate
            .observed()
            .into_iter()
            .map(|observed| {
                (
                    path_of(&observed.url).map(str::to_owned),
                    observed.status,
                    observed.from_service_worker,
                    observed.body.as_ref().map_or(0, Vec::len),
                )
            })
            .collect();
        observed.sort();
        let on_its_page = gate
            .observed()
            .iter()
            .all(|observed| observed.page_id.0 == program.page);
        let cached_length = gate
            .observed()
            .iter()
            .find(|observed| observed.url.contains("/cached.json"))
            .map(|observed| observed.body_length);

        assert_eq!(
            (
                went["response"]["status"].clone(),
                observed,
                on_its_page,
                cached_length
            ),
            (
                json!(200),
                vec![
                    (Some("/effects.js".to_owned()), 200, false, 8),
                    (Some("/service-worker/cached.json".to_owned()), 200, true, 8),
                    (
                        Some("/service-worker/network.json".to_owned()),
                        200,
                        true,
                        8
                    ),
                ],
                true,
                // `{"cached":true}`, whole, though its body arrives cut.
                Some(15),
            )
        );
    });
}

/// A response the engine observes is a body it reads itself (ticket #644):
/// past the Run's `network.max_body_size` its body is never read and the
/// observer receives it as unavailable, while one under the limit arrives
/// cut at the byte cap as ever.
/// Covers: setting:network.max_body_size
#[test]
fn an_observed_response_past_network_max_body_size_is_passed_as_unavailable() {
    let gate = RecordingGate::new();
    gate.observe(Kept {
        urls: vec![
            UrlPattern::glob("**/page-events/large.json").unwrap(),
            UrlPattern::glob("**/page-events/data.json").unwrap(),
        ],
        byte_cap: 8,
    });
    let mut settings = Map::new();
    settings.insert("network".to_owned(), json!({ "max_body_size": 16_384 }));
    with_handler_page(&gate, settings, async |program| {
        program.goto("access.test", "/page-events/large.json").await;
        program.goto("access.test", "/page-events").await;
        let observed_both = |gate: &RecordingGate| {
            let observed = gate.observed();
            ["/large.json", "/data.json"]
                .iter()
                .all(|path| observed.iter().any(|response| response.url.contains(path)))
        };
        settled(|| observed_both(&gate)).await;

        let mut observed: Vec<(Option<String>, bool, Option<usize>)> = gate
            .observed()
            .into_iter()
            .map(|observed| {
                (
                    path_of(&observed.url).map(str::to_owned),
                    observed.body_length > 8,
                    observed.body.as_ref().map(Vec::len),
                )
            })
            .collect();
        observed.sort();
        assert_eq!(
            observed,
            vec![
                (Some("/page-events/data.json".to_owned()), true, Some(8)),
                (Some("/page-events/large.json".to_owned()), false, None),
            ]
        );
    });
}

/// A service worker's request carrying a navigation of a page it controls
/// takes that navigation's permit, the gate asked once, as a service
/// worker's: its `navigate`-mode request (`pass`) and its `cors` refetch of
/// the pending navigation's URL (`refetch`) alike; the page's own
/// interception never sees the navigation the worker answers.
/// Covers: operation:page.reload
#[rstest::rstest]
#[case::its_navigate_mode_request("pass")]
#[case::its_refetch_of_a_pending_navigation("refetch")]
fn a_service_workers_request_carrying_a_navigation_is_admitted_once(#[case] navigations: &str) {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        let page = format!("/service-worker/?navigations={navigations}");
        program.goto("access.localhost", &page).await;
        settled_or(
            || program.reported(&page, "controlled").as_deref() == Some("true"),
            || format!("{:?}", program.reported(&page, "register")),
        )
        .await;
        let reloaded = admitted_by(&gate, program, 1, async |program| {
            let answer = program.on_page("page.reload", json!({})).await;
            assert!(answer.get("result").is_some(), "{answer}");
        })
        .await;
        settled(|| gate.released().iter().any(|url| url.contains(&page))).await;

        assert_eq!(
            reloaded,
            vec![("/service-worker/".to_owned(), NavigationKind::ServiceWorker)]
        );
    });
}

/// A navigation a service worker carries is its page's: its wait for the
/// gate's permit counts against no `timeout.navigation` of the page, and
/// the gate's refusal raises `site_preferences_refused` from the page's
/// `page.reload`, never a retryable `navigation_failed`.
/// Covers: operation:page.reload, error:site_preferences_refused
#[test]
fn a_service_workers_navigation_waits_and_is_refused_as_its_pages() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        let page = "/service-worker/?navigations=pass";
        program.goto("access.localhost", page).await;
        settled_or(
            || program.reported(page, "controlled").as_deref() == Some("true"),
            || format!("{:?}", program.reported(page, "register")),
        )
        .await;
        gate.hold("navigations=pass", past_the_navigation_timeout());
        let held = program.on_page("page.reload", json!({})).await;
        gate.stop_holding("navigations=pass");
        gate.refuse("navigations=pass", SitePreference::RobotsTxt);
        let refused = program.on_page("page.reload", json!({})).await;

        assert_eq!(
            (
                held["result"]["response"]["status"].clone(),
                refusal(&refused),
            ),
            (
                json!(200),
                (
                    json!("site_preferences_refused"),
                    json!("robots_txt"),
                    Some("/service-worker/".to_owned())
                ),
            )
        );
    });
}

/// The gate judges the document a service worker's request carrying a
/// page's navigation brought back, as it judges a page's own: its refusal
/// raises from the page's `page.reload`.
/// Covers: operation:page.reload, error:site_preferences_refused
#[test]
fn a_document_a_service_worker_brought_is_judged_when_it_arrives() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        let page = "/service-worker/?navigations=pass";
        program.goto("access.localhost", page).await;
        settled_or(
            || program.reported(page, "controlled").as_deref() == Some("true"),
            || format!("{:?}", program.reported(page, "register")),
        )
        .await;
        gate.refuse_documents("navigations=pass", SitePreference::UseSignals);
        let refused = program.on_page("page.reload", json!({})).await;

        assert_eq!(
            refusal(&refused),
            (
                json!("site_preferences_refused"),
                json!("use_signals"),
                Some("/service-worker/".to_owned())
            )
        );
    });
}

/// The gate judges a main-frame document a route fetched before the route
/// gets it: `route.fetch` and the navigation raise its refusal, and the
/// page is left on a blank document.
/// Covers: operation:page.goto, operation:route.fetch, error:site_preferences_refused
#[test]
fn a_document_a_route_fetched_is_judged_before_the_route_gets_it() {
    let gate = RecordingGate::new();
    gate.refuse_documents("/target", SitePreference::UseSignals);
    with_handler_page(&gate, Map::new(), async |program| {
        let page = program.page.clone();
        program
            .request(
                "page.route",
                &json!({ "page_id": page, "url": { "kind": "glob", "pattern": "**/target" } }),
            )
            .await;
        let url = program.proving_ground.url(FETCH_EDGE, "/target");
        let navigating = program
            .request("page.goto", &json!({ "page_id": page, "url": url }))
            .await;
        let handle = program.until_request("route.handle").await;
        let fetched = program
            .call(
                "route.fetch",
                &json!({ "route_id": handle["params"]["route_id"] }),
            )
            .await;
        program.reply(&handle, json!({})).await;
        let navigated = program.answer(navigating).await;
        let left = program
            .on_page("page.formats", json!({ "formats": { "markdown": true } }))
            .await;
        let refused = (
            json!("site_preferences_refused"),
            json!("use_signals"),
            Some("/target".to_owned()),
        );

        assert_eq!(
            (
                refusal(&fetched),
                refusal(&navigated),
                left["result"]["markdown"].as_str().map(str::trim),
            ),
            (refused.clone(), refused, Some("")),
        );
    });
}

/// A popup a handler's page opens takes the page's value (A05-26): its
/// first navigation is admitted by the opener's gate before it leaves, and
/// once the lease ended a call on the popup raises its lease check's error and
/// nothing more reaches the site.
/// Covers: event:page.popup, operation:locator.click, operation:page.goto
#[test]
fn a_popup_takes_its_openers_gate_and_lease_check() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(POPUP_HOST, "/popup").await;
        program.listen("popup").await;
        let opened = admitted_by(&gate, program, 1, async |program| {
            let clicked = program
                .call(
                    "locator.click",
                    &json!({ "locator": { "page_id": program.page, "selector": "#open" } }),
                )
                .await;
            assert!(clicked.get("result").is_some(), "{clicked}");
        })
        .await;
        let opener_page = program.page.clone();
        program
            .until_event("page.popup", |popup| popup["page_id"] == json!(opener_page))
            .await;
        let popup = program.events("page.popup")[0]["popup"]["page_id"].clone();

        gate.end_lease(LeaseEnded::Lost);
        let after = program
            .call(
                "page.goto",
                &json!({
                    "page_id": popup,
                    "url": program.proving_ground.url(POPUP_HOST, "/popup/after-lease"),
                }),
            )
            .await;

        assert_eq!(
            (
                opened,
                after["error"]["data"]["code"].clone(),
                program.requested(POPUP_HOST, "/popup/after-lease"),
            ),
            (
                vec![("/popup/opened".to_owned(), NavigationKind::Document)],
                json!("call_cancelled"),
                false,
            )
        );
    });
}

/// The gate is handed the body of the document it judges only when it
/// reads one: for a gate that reads none, the page takes no body from the
/// browser (the audit #1884's C5-4).
/// Covers: operation:page.goto
#[rstest::rstest]
fn a_document_is_judged_with_its_body_only_by_a_gate_that_reads_it(
    #[values(false, true)] reads: bool,
) {
    let gate = RecordingGate::new();
    if reads {
        gate.read_bodies();
    }
    with_handler_page(&gate, Map::new(), async |program| {
        let document = program.proving_ground.url(FETCH_EDGE, "/target");
        let went = program
            .on_page("page.goto", json!({ "url": document }))
            .await;
        assert!(went.get("result").is_some(), "{went}");
    });

    let judged_with_a_body: Vec<bool> = gate
        .judged()
        .iter()
        .zip(gate.judged_bodies())
        .filter(|(url, _)| url.ends_with("/target"))
        .map(|(_, length)| length > 0)
        .collect();
    assert_eq!(judged_with_a_body, vec![reads]);
}

/// The navigation task whose `/` declares a Speculation Rules prerender of
/// `/next`.
const PRERENDER_HOST: &str = "8.navigation.test";

/// Following a link whose target `/` declared for Speculation Rules
/// prerendering passes a pending `page.wait_for_url`, consults the
/// navigation gate for `/next` as a normal navigation (`activationStart`
/// is 0), and is judged by `session.page_check` (ADR 0121, ticket #730).
/// Covers: story:5-25, operation:page.wait_for_url, operation:locator.click, setting:session.page_check
#[test]
fn a_prerendered_page_passes_wait_for_url_page_check_and_the_gate() {
    let gate = RecordingGate::new();
    with_handler_page(&gate, Map::new(), async |program| {
        program.goto(PRERENDER_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => new Promise((resolve) => setTimeout(resolve, 600))" }),
            )
            .await;
        let requested_before_click = program.requested(PRERENDER_HOST, "/next");
        let from = gate.admitted().len();
        let waited_id = program
            .request(
                "page.wait_for_url",
                &json!({
                    "page_id": program.page,
                    "url": { "kind": "glob", "pattern": "**/next" },
                    "timeout": 5_000,
                }),
            )
            .await;
        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": program.page, "selector": "#next" } }),
            )
            .await;
        let waited = program.answer(waited_id).await;

        assert!(clicked.get("result").is_some(), "click failed: {clicked}");
        assert!(
            waited.get("result").is_some(),
            "wait_for_url failed: {waited}"
        );
        let activation = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.querySelector('#activation')?.textContent ?? ''" }),
            )
            .await;
        let admitted = admitted_since(&gate, from);
        assert!(
            !requested_before_click,
            "speculative request went out before click: activation={activation}, admitted={admitted:?}"
        );
        assert_eq!(activation["result"]["value"], json!("0"));
        assert!(
            admitted
                .iter()
                .any(|(path, kind)| path == "/next" && *kind == NavigationKind::Document),
            "gate did not admit /next on click: admitted={admitted:?}, all={:?}",
            gate.admitted()
        );
    });

    let gate = RecordingGate::new();
    let settings = Map::from_iter([(
        "session".to_owned(),
        json!({
            "page_check": {
                "login_page": { "kind": "css", "selector": "#arrived" }
            },
            "recovery": {
                "human_pause": false
            }
        }),
    )]);
    with_handler_page(&gate, settings, async |program| {
        program.goto(PRERENDER_HOST, "/").await;
        let _ = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => new Promise((resolve) => setTimeout(resolve, 600))" }),
            )
            .await;
        let clicked = program
            .call(
                "locator.click",
                &json!({ "locator": { "page_id": program.page, "selector": "#next" } }),
            )
            .await;
        let after = program
            .on_page(
                "page.evaluate",
                json!({ "function": "() => document.title" }),
            )
            .await;
        let raised = clicked["error"]["data"]["code"] == json!("logged_out")
            || after["error"]["data"]["code"] == json!("logged_out");
        assert!(
            raised,
            "Page check did not judge /next: clicked={clicked} after={after}"
        );
    });
}

/// Navigates `program.page` to `url`, waits for its `route.handle`, runs
/// optional `(method, params)` against that `route_id` (falling through when
/// `None`), replies `{}` to the handler, and returns the path the route saw
/// alongside the `page.goto` answer.
async fn routed_goto(
    program: &mut Program,
    url: &str,
    action: Option<(&str, Value)>,
) -> (Option<String>, Value) {
    let page = program.page.clone();
    let navigating = program
        .request("page.goto", &json!({ "page_id": page, "url": url }))
        .await;
    let handle = program.until_request("route.handle").await;
    let seen = handle["params"]["request"]["url"]
        .as_str()
        .and_then(path_of)
        .map(str::to_owned);
    if let Some((method, mut params)) = action {
        params["route_id"] = handle["params"]["route_id"].clone();
        let answered = program.call(method, &params).await;
        assert!(answered.get("result").is_some(), "{method}: {answered}");
    }
    program.reply(&handle, json!({})).await;
    (seen, program.answer(navigating).await)
}

/// Step 6 (the page's navigation gate) runs after step 2 (routes) in the
/// interception's written order (ADR 0085, #2373):
///
/// - A main-frame navigation a route rewrites is admitted by the gate for
///   the rewritten URL, not the original.
/// - A navigation the gate refuses—whether requested directly or rewritten
///   by a route—is refused after the route ran and never reaches the site.
/// - A route's `fulfill` ends at step 2 before step 6's gate is consulted.
///
/// Covers: story:5-42, operation:page.goto, operation:page.route, operation:route.continue, operation:route.fulfill, error:site_preferences_refused
#[test]
fn routes_run_before_the_navigation_gate() {
    let gate = RecordingGate::new();
    gate.refuse("/route-gate-refused", SitePreference::RobotsTxt);
    gate.refuse("/route-gate-fulfilled", SitePreference::RobotsTxt);
    with_handler_page(&gate, Map::new(), async |program| {
        let page = program.page.clone();
        for pattern in [
            "**/route-rewrite-from",
            "**/route-gate-refused",
            "**/route-rewrite-to-refused",
            "**/route-gate-fulfilled",
        ] {
            program
                .request(
                    "page.route",
                    &json!({ "page_id": page, "url": { "kind": "glob", "pattern": pattern } }),
                )
                .await;
        }

        let rewrite_from = program.proving_ground.url(HISTORY, "/route-rewrite-from");
        let rewrite_to = program.proving_ground.url(HISTORY, "/b");
        let (seen_rewrite, answered_rewrite) = routed_goto(
            program,
            &rewrite_from,
            Some(("route.continue", json!({ "url": rewrite_to }))),
        )
        .await;
        let admitted_rewrite = admitted_since(&gate, 0);
        let sent_rewrite = sent_since(&gate, 0);

        let refused_url = program.proving_ground.url(HISTORY, "/route-gate-refused");
        let (seen_direct_refused, answered_direct_refused) =
            routed_goto(program, &refused_url, None).await;

        let rewrite_to_refused = program
            .proving_ground
            .url(HISTORY, "/route-rewrite-to-refused");
        let (seen_rewrite_refused, answered_rewrite_refused) = routed_goto(
            program,
            &rewrite_to_refused,
            Some(("route.continue", json!({ "url": refused_url }))),
        )
        .await;

        let fulfilled_url = program.proving_ground.url(HISTORY, "/route-gate-fulfilled");
        let (seen_fulfilled, answered_fulfilled) = routed_goto(
            program,
            &fulfilled_url,
            Some((
                "route.fulfill",
                json!({
                    "status": 200,
                    "content_type": "text/html",
                    "body": "PHA+ZnVsZmlsbGVkPC9wPg==",
                }),
            )),
        )
        .await;

        let expected_refusal = (
            json!("site_preferences_refused"),
            json!("robots_txt"),
            Some("/route-gate-refused".to_owned()),
        );
        let gate_saw_fulfilled = gate
            .admitted()
            .iter()
            .any(|nav| path_of(&nav.url) == Some("/route-gate-fulfilled"));

        assert_eq!(seen_rewrite.as_deref(), Some("/route-rewrite-from"));
        assert_eq!(answered_rewrite["result"]["response"]["status"], json!(200));
        assert_eq!(
            admitted_rewrite,
            vec![("/b".to_owned(), NavigationKind::Document)]
        );
        assert!(sent_rewrite.iter().any(|p| p == "/b"));
        assert!(!sent_rewrite.iter().any(|p| p == "/route-rewrite-from"));
        assert!(program.requested(HISTORY, "/b"));
        assert!(!program.requested(HISTORY, "/route-rewrite-from"));

        assert_eq!(seen_direct_refused.as_deref(), Some("/route-gate-refused"));
        assert_eq!(refusal(&answered_direct_refused), expected_refusal);
        assert_eq!(
            seen_rewrite_refused.as_deref(),
            Some("/route-rewrite-to-refused")
        );
        assert_eq!(refusal(&answered_rewrite_refused), expected_refusal);
        assert!(!program.requested(HISTORY, "/route-gate-refused"));
        assert!(!program.requested(HISTORY, "/route-rewrite-to-refused"));

        assert_eq!(seen_fulfilled.as_deref(), Some("/route-gate-fulfilled"));
        assert_eq!(
            answered_fulfilled["result"]["response"]["status"],
            json!(200)
        );
        assert!(!gate_saw_fulfilled);
        assert!(!program.requested(HISTORY, "/route-gate-fulfilled"));
    });
}
