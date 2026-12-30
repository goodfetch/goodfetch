//! `blocked` and `challenge_unsolved`: typed facts and Session stays open
//! (ADRs 0035, 0079, 0092 and 0118; issue 1320):
//! - `blocked_and_challenge_unsolved_linked`: the
//!   `blocked-and-challenge-unsolved` client conformance case in `linked` mode
//!   (Rust's linked engine with a test contribution matching the Daemon play,
//!   TypeScript's `blocked-and-challenge-unsolved.test.ts` and Python's
//!   `test_blocked_and_challenge_unsolved.py`).
//! - `proving_ground_blocks_and_unsolved_challenge_keep_session_open_and_cookies`:
//!   real Proving ground block pages (rate limit with `Retry-After`, IP block
//!   via `goto`, click -> next-call, and `wait_for_url`) and an unsolved
//!   challenge raise `blocked` and `challenge_unsolved` on the linked engine
//!   while keeping the Session open and its cookies intact.

use std::future::ready;
use std::time::{Duration, SystemTime};

use goodfetch_collie::linked::{Composed, ProductConnection};
use goodfetch_collie::settings::{Settings, session as session_settings, timeout};
use goodfetch_collie::{
    BlockCause, BlockedDetails, ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord,
    ChallengeUnsolvedDetails, Collie, EngineChoice, Error, ErrorCode, UrlMatcher,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_engine::{CallContext, CallError, Composition, Contribution, Handler};
use goodfetch_protocol::catalog::{ErrorGroup, Product};
use goodfetch_protocol::page::functions::PAGE_EVALUATE;
use goodfetch_protocol::page::session::{RUN_NEW_SESSION, SESSION_NEW_PAGE};
use goodfetch_protocol::page::storage::{
    Cookie, CookieSameSite, NewCookie, SESSION_ADD_COOKIES, SESSION_COOKIES,
};
use goodfetch_protocol::page::waits::PAGE_WAIT_FOR_URL;
use goodfetch_protocol::page::{BLOCKED, CHALLENGE_UNSOLVED, LOCATOR_CLICK, PAGE_GOTO};
use goodfetch_test_support::{
    ProvingGround, TestEnv, browser_cache_in_home, case_logs, real_time_runtime,
};
use serde_json::{Value, json};

use super::options;

const SEED: u64 = 1320;
const SITE_ASKS_FOR: Duration = Duration::from_hours(498_680);
const RETRY_AFTER_LONG: Duration = Duration::from_hours(1);

fn failure<T: std::fmt::Debug>(result: Result<T, Error>) -> Error {
    match result {
        Err(error) => error,
        Ok(value) => panic!("expected Err, got Ok({value:?})"),
    }
}

fn goto_outcome(url: &str) -> Result<Value, CallError> {
    match url {
        "https://shop.test/deals" => Err(CallError::new(
            &BLOCKED,
            "the site refused https://shop.test/deals with the Block cause rate_limit (HTTP 429)",
            &json!({
                "operation": "page.goto",
                "call_id": "call-1",
                "url": "https://shop.test/deals",
                "cause": "rate_limit",
                "status": 429,
                "retry_after": "2026-11-21T10:00:00+02:00",
            }),
        )),
        "https://shop.test/interstitial" => Err(CallError::new(
            &CHALLENGE_UNSOLVED,
            "the Challenge ladder did not pass the challenge on https://shop.test/interstitial",
            &json!({
                "operation": "page.goto",
                "call_id": "call-4",
                "url": "https://shop.test/interstitial",
                "block_cause": "challenge",
                "status": 403,
                "steps": [
                    {
                        "step": "filter_retry",
                        "outcome": "skipped",
                        "reason": "no_filter_hit",
                    },
                    {
                        "step": "timed_wait",
                        "outcome": "timed_out",
                        "reason": "timeout.challenge_wait",
                    },
                    {
                        "step": "human_pause",
                        "outcome": "skipped",
                        "reason": "human_pause_disabled",
                    },
                ],
            }),
        )),
        "https://shop.test/captcha" => Err(CallError::new(
            &CHALLENGE_UNSOLVED,
            "the Challenge ladder did not pass the captcha on https://shop.test/captcha",
            &json!({
                "operation": "page.goto",
                "call_id": "call-5",
                "url": "https://shop.test/captcha",
                "block_cause": "captcha",
                "status": 200,
                "steps": [
                    {
                        "step": "timed_wait",
                        "outcome": "not_cleared",
                        "reason": "captcha_requires_solve",
                    },
                ],
            }),
        )),
        "https://shop.test/ok" => Ok(json!({
            "response": {
                "url": "https://shop.test/ok",
                "status": 200,
                "status_text": "OK",
                "headers": { "content-type": "text/html" },
                "request_id": "req-ok-1",
                "from_service_worker": false,
            }
        })),
        other => panic!("unexpected goto URL {other}"),
    }
}

#[expect(
    clippy::disallowed_types,
    reason = "test handler counts scripted calls outside loom (ADR 0060)"
)]
fn answering_as_the_script() -> Composition {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let evaluate_calls = std::sync::Arc::new(AtomicUsize::new(0));
    Composition::default()
        .with(goodfetch_engine::contribution())
        .with(
            Contribution::new("test_blocked_and_challenge_unsolved")
                .with_handler(Handler::new(&RUN_NEW_SESSION, |_: Value, _: CallContext| {
                    ready(Ok::<_, CallError>(json!({ "session_id": "s-blocked" })))
                }))
                .with_handler(Handler::new(
                    &SESSION_ADD_COOKIES,
                    |_: Value, _: CallContext| ready(Ok::<_, CallError>(json!({}))),
                ))
                .with_handler(Handler::new(
                    &SESSION_NEW_PAGE,
                    |_: Value, _: CallContext| {
                        ready(Ok::<_, CallError>(
                            json!({ "page_id": "p-blocked", "session_id": "s-blocked" }),
                        ))
                    },
                ))
                .with_handler(Handler::new(&PAGE_GOTO, |params: Value, _: CallContext| {
                    let url = params["url"].as_str().unwrap_or("");
                    ready(goto_outcome(url))
                }))
                .with_handler(Handler::new(&LOCATOR_CLICK, |_: Value, _: CallContext| {
                    ready(Ok::<_, CallError>(json!({})))
                }))
                .with_handler(Handler::new(
                    &PAGE_EVALUATE,
                    move |_: Value, _: CallContext| {
                        let call = evaluate_calls.fetch_add(1, Ordering::Relaxed);
                        let reply = if call == 0 {
                            Err(CallError::new(
                                &BLOCKED,
                                "the site refused https://shop.test/blocked with the Block cause ip_block (HTTP 403)",
                                &json!({
                                    "operation": "page.evaluate",
                                    "call_id": "call-2",
                                    "url": "https://shop.test/blocked",
                                    "cause": "ip_block",
                                    "status": 403,
                                    "retry_after": null,
                                }),
                            ))
                        } else {
                            Ok(json!({ "value": "After block" }))
                        };
                        ready(reply)
                    },
                ))
                .with_handler(Handler::new(
                    &PAGE_WAIT_FOR_URL,
                    |_: Value, _: CallContext| {
                        ready(Err::<Value, _>(CallError::new(
                            &BLOCKED,
                            "the site refused https://shop.test/abroad with the Block cause geo_block (HTTP 451)",
                            &json!({
                                "operation": "page.wait_for_url",
                                "call_id": "call-3",
                                "url": "https://shop.test/abroad",
                                "cause": "geo_block",
                                "status": 451,
                                "retry_after": null,
                            }),
                        )))
                    },
                ))
                .with_handler(Handler::new(&SESSION_COOKIES, |_: Value, _: CallContext| {
                    ready(Ok::<_, CallError>(json!({
                        "cookies": [
                            {
                                "name": "session_tok",
                                "value": "kept-1320",
                                "domain": "shop.test",
                                "path": "/",
                                "expires": null,
                                "http_only": false,
                                "secure": false,
                                "same_site": "lax",
                            }
                        ]
                    })))
                })),
        )
}

struct LinkedOutcomes {
    rate_limited: Error,
    next_call_blocked: Error,
    after_block_title: Option<Value>,
    unknown_cause: Error,
    unsolved_challenge: Error,
    unsolved_captcha: Error,
    kept_cookies: Vec<Cookie>,
    ok_status: u16,
}

async fn play_linked(env: &TestEnv) -> LinkedOutcomes {
    let composed = Composed {
        product: Product::Collie,
        composition: answering_as_the_script,
    };
    let collie = ProductConnection::connect(composed, options(env).engine(EngineChoice::Linked))
        .await
        .unwrap();

    let run = collie.connection().start().await.unwrap();
    let session = run.new_session().source(None).await.unwrap();
    session
        .add_cookies(vec![NewCookie {
            name: "session_tok".to_owned(),
            value: "kept-1320".to_owned(),
            url: None,
            domain: Some("shop.test".to_owned()),
            path: Some("/".to_owned()),
            expires: None,
            http_only: Some(false),
            secure: Some(false),
            same_site: Some(CookieSameSite::Lax),
        }])
        .await
        .unwrap();

    let page = session.new_page().await.unwrap();

    let rate_limited = failure(page.goto("https://shop.test/deals").await);

    page.locator(r#"a[href="/blocked"]"#).click().await.unwrap();
    let next_call_blocked = failure(page.evaluate("() => document.title").await);
    let after_block_title = page.evaluate("() => document.title").await.unwrap();

    let unknown_cause = failure(
        page.wait_for_url(UrlMatcher::Glob {
            pattern: "**/abroad".to_owned(),
        })
        .await,
    );

    let unsolved_challenge = failure(page.goto("https://shop.test/interstitial").await);
    let unsolved_captcha = failure(page.goto("https://shop.test/captcha").await);

    let kept_cookies = session
        .cookies()
        .urls(vec!["https://shop.test/".to_owned()])
        .await
        .unwrap();
    let ok_status = page
        .goto("https://shop.test/ok")
        .await
        .unwrap()
        .expect("200 OK navigation answers a response")
        .status();

    run.finish().await.unwrap();
    collie.close().await.unwrap();

    LinkedOutcomes {
        rate_limited,
        next_call_blocked,
        after_block_title,
        unknown_cause,
        unsolved_challenge,
        unsolved_captcha,
        kept_cookies,
        ok_status,
    }
}

/// The `blocked-and-challenge-unsolved` client conformance case, linked: every
/// blocked and unsolved-challenge outcome surfaces with its typed details
/// (unknown cause kept as received, `retry_after` as `SystemTime`, ladder
/// `steps`) while the Session stays open with its cookies.
///
/// Covers: `story:11-102`, `error:blocked`, `error:challenge_unsolved`, `block-cause:rate_limit`, `block-cause:ip_block`, `block-cause:challenge`, `block-cause:captcha`
#[test]
fn blocked_and_challenge_unsolved_linked() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "blocked-and-challenge-unsolved",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let outcomes = real_time_runtime().block_on(play_linked(&env));

    case.check(
        "waiting navigation raises blocked with rate_limit, URL, status and retry_after as SystemTime",
        || {
            assert_eq!(
                (
                    outcomes.rate_limited.code(),
                    outcomes.rate_limited.group(),
                    outcomes.rate_limited.retryable(),
                    outcomes.rate_limited.url(),
                ),
                (
                    ErrorCode::BLOCKED,
                    ErrorGroup::Page,
                    false,
                    Some("https://shop.test/deals"),
                )
            );
            assert_eq!(
                outcomes.rate_limited.details::<BlockedDetails>(),
                Some(BlockedDetails {
                    cause: BlockCause::RateLimit,
                    url: "https://shop.test/deals".to_owned(),
                    status: Some(429),
                    retry_after: Some(SystemTime::UNIX_EPOCH + SITE_ASKS_FOR),
                })
            );
        },
    );

    case.check(
        "non-waiting click surfaces blocked on the page's next call once and the following call succeeds",
        || {
            assert_eq!(
                (
                    outcomes.next_call_blocked.code(),
                    outcomes.next_call_blocked.group(),
                    outcomes.next_call_blocked.retryable(),
                ),
                (ErrorCode::BLOCKED, ErrorGroup::Page, false)
            );
            assert_eq!(
                outcomes.next_call_blocked.details::<BlockedDetails>(),
                Some(BlockedDetails {
                    cause: BlockCause::IpBlock,
                    url: "https://shop.test/blocked".to_owned(),
                    status: Some(403),
                    retry_after: None,
                })
            );
            assert_eq!(outcomes.after_block_title, Some(json!("After block")));
        },
    );

    case.check(
        "wait_for_url raises blocked keeping an unknown Block cause as received",
        || {
            let unknown = outcomes
                .unknown_cause
                .details::<BlockedDetails>()
                .expect("unknown Block cause reads as BlockedDetails");
            let BlockCause::Unknown(wire_cause) = &unknown.cause else {
                panic!("expected unknown BlockCause, got {:?}", unknown.cause);
            };
            assert_eq!(
                (
                    wire_cause.as_str(),
                    unknown.url.as_str(),
                    unknown.status,
                    unknown.retry_after,
                ),
                ("geo_block", "https://shop.test/abroad", Some(451), None)
            );
        },
    );

    case.check(
        "unsolved challenge and captcha raise challenge_unsolved with Block cause and ladder steps",
        || {
            assert_eq!(
                (
                    outcomes.unsolved_challenge.code(),
                    outcomes.unsolved_challenge.group(),
                    outcomes.unsolved_challenge.retryable(),
                ),
                (ErrorCode::CHALLENGE_UNSOLVED, ErrorGroup::Page, false)
            );
            assert_eq!(
                outcomes
                    .unsolved_challenge
                    .details::<ChallengeUnsolvedDetails>(),
                Some(ChallengeUnsolvedDetails {
                    block_cause: BlockCause::Challenge,
                    url: "https://shop.test/interstitial".to_owned(),
                    status: 403,
                    steps: vec![
                        ChallengeStepRecord {
                            step: ChallengeStep::FilterRetry,
                            outcome: ChallengeStepOutcome::Skipped,
                            reason: "no_filter_hit".to_owned(),
                        },
                        ChallengeStepRecord {
                            step: ChallengeStep::TimedWait,
                            outcome: ChallengeStepOutcome::TimedOut,
                            reason: "timeout.challenge_wait".to_owned(),
                        },
                        ChallengeStepRecord {
                            step: ChallengeStep::HumanPause,
                            outcome: ChallengeStepOutcome::Skipped,
                            reason: "human_pause_disabled".to_owned(),
                        },
                    ],
                })
            );

            assert_eq!(
                outcomes
                    .unsolved_captcha
                    .details::<ChallengeUnsolvedDetails>(),
                Some(ChallengeUnsolvedDetails {
                    block_cause: BlockCause::Captcha,
                    url: "https://shop.test/captcha".to_owned(),
                    status: 200,
                    steps: vec![ChallengeStepRecord {
                        step: ChallengeStep::TimedWait,
                        outcome: ChallengeStepOutcome::NotCleared,
                        reason: "captcha_requires_solve".to_owned(),
                    }],
                })
            );
        },
    );

    case.check(
        "the Session stays open with its cookies and continues navigating",
        || {
            assert_eq!(outcomes.kept_cookies.len(), 1);
            assert_eq!(outcomes.kept_cookies[0].name, "session_tok");
            assert_eq!(outcomes.kept_cookies[0].value, "kept-1320");
            assert_eq!(outcomes.ok_status, 200);
        },
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test compares engine retry_after timestamp against wall time"
)]
fn wall_now() -> SystemTime {
    SystemTime::now()
}

/// Real Proving ground block pages (rate limit with `Retry-After`, IP block via
/// `goto`, click -> next-call, and `wait_for_url`) and an unsolved challenge
/// raise `blocked` and `challenge_unsolved` with typed details while keeping
/// the Session open and its cookies intact.
///
/// Covers: `story:11-102`, `error:blocked`, `error:challenge_unsolved`, `block-cause:rate_limit`, `block-cause:ip_block`, `block-cause:challenge`
#[test]
fn proving_ground_blocks_and_unsolved_challenge_keep_session_open_and_cookies() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground.description().reaching());

    let storage_url = proving_ground.url("scope.test", "/storage?mark=rs1320");
    let rate_limit_url = proving_ground.url("fetch-edge.test", "/retry-after/429/seconds/long");
    let ip_block_url = proving_ground.url("5.access.test", "/corpus/ip-block");
    let corpus_index_url = proving_ground.url("5.access.test", "/corpus");
    let interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial");

    real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(150))
                    .set(session_settings::recovery::HUMAN_PAUSE, false),
            )
            .await
            .unwrap();
        let session = run.new_session().source(None).await.unwrap();
        let page = session.new_page().await.unwrap();

        let stored = page
            .goto(&storage_url)
            .await
            .unwrap()
            .expect("storage response");
        assert_eq!(stored.status(), 200);

        let before = wall_now();
        let rate_limited = failure(page.goto(&rate_limit_url).await);
        let after = wall_now();
        assert_eq!(
            (
                rate_limited.code(),
                rate_limited.group(),
                rate_limited.retryable(),
            ),
            (ErrorCode::BLOCKED, ErrorGroup::Page, false)
        );
        let rate_details = rate_limited
            .details::<BlockedDetails>()
            .expect("rate limit carries BlockedDetails");
        assert_eq!(rate_details.cause, BlockCause::RateLimit);
        assert_eq!(rate_details.url, rate_limit_url);
        assert_eq!(rate_details.status, Some(429));
        let asked = rate_details
            .retry_after
            .expect("429 carries retry_after point in time");
        assert!(
            before + RETRY_AFTER_LONG - Duration::from_secs(2) <= asked
                && asked <= after + RETRY_AFTER_LONG + Duration::from_secs(2),
            "expected retry_after ~1h ahead, got {asked:?}"
        );

        let ip_blocked = failure(page.goto(&ip_block_url).await);
        assert_eq!(
            ip_blocked.details::<BlockedDetails>(),
            Some(BlockedDetails {
                cause: BlockCause::IpBlock,
                url: ip_block_url.clone(),
                status: Some(403),
                retry_after: None,
            })
        );

        let listed = page
            .goto(&corpus_index_url)
            .await
            .unwrap()
            .expect("corpus index response");
        assert_eq!(listed.status(), 200);
        page.locator(r#"a[href="/corpus/cloudflare-block"]"#)
            .click()
            .await
            .unwrap();
        let next_err = match page
            .wait_for_function(
                "() => location.pathname === '/corpus/cloudflare-block' && document.readyState === 'complete'",
            )
            .await
        {
            Err(error) => error,
            Ok(_) => failure(page.evaluate("() => document.title").await),
        };
        assert_eq!(
            (next_err.code(), next_err.group(), next_err.retryable()),
            (ErrorCode::BLOCKED, ErrorGroup::Page, false)
        );
        let next_details = next_err
            .details::<BlockedDetails>()
            .expect("next call carries BlockedDetails");
        assert_eq!(next_details.cause, BlockCause::IpBlock);
        assert!(next_details.url.ends_with("/corpus/cloudflare-block"));
        assert_eq!(next_details.status, Some(403));
        let after_title = page.evaluate("() => document.title").await.unwrap();
        assert!(matches!(after_title, Some(Value::String(_))), "{after_title:?}");

        page.goto(&corpus_index_url).await.unwrap();
        page.locator(r#"a[href="/corpus/incapsula-block"]"#)
            .click()
            .await
            .unwrap();
        let waited_err = failure(
            page.wait_for_url(UrlMatcher::Glob {
                pattern: "**/corpus/incapsula-block".to_owned(),
            })
            .await,
        );
        let waited_details = waited_err
            .details::<BlockedDetails>()
            .expect("wait_for_url carries BlockedDetails");
        assert_eq!(waited_details.cause, BlockCause::IpBlock);
        assert!(waited_details.url.ends_with("/corpus/incapsula-block"));
        assert_eq!(waited_details.status, Some(403));

        let unsolved = failure(page.goto(&interstitial_url).await);
        assert_eq!(
            (unsolved.code(), unsolved.group(), unsolved.retryable()),
            (ErrorCode::CHALLENGE_UNSOLVED, ErrorGroup::Page, false)
        );
        let chal_details = unsolved
            .details::<ChallengeUnsolvedDetails>()
            .expect("challenge_unsolved carries ChallengeUnsolvedDetails");
        assert_eq!(chal_details.block_cause, BlockCause::Challenge);
        assert_eq!(chal_details.url, interstitial_url);
        assert_eq!(chal_details.status, 403);
        assert!(
            chal_details.steps.iter().any(|step| {
                step.step == ChallengeStep::TimedWait
                    && step.outcome == ChallengeStepOutcome::TimedOut
                    && step.reason == "timeout.challenge_wait"
            }),
            "expected timed_wait timed_out step in {:?}",
            chal_details.steps
        );

        let cookies = session
            .cookies()
            .urls(vec![storage_url.clone()])
            .await
            .unwrap();
        assert!(
            cookies
                .iter()
                .any(|cookie| cookie.name == "mark" && cookie.value == "rs1320"),
            "expected Session cookie kept after blocks and challenge_unsolved: {cookies:?}"
        );
        let back = page
            .goto(&storage_url)
            .await
            .unwrap()
            .expect("navigation after challenge_unsolved succeeds");
        assert_eq!(back.status(), 200);

        run.finish().await.unwrap();
        collie.close().await.unwrap();
    });

    let sent_cookies: Vec<Vec<(String, String)>> = proving_ground
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|request| request.host == "scope.test" && request.target == "/storage?mark=rs1320")
        .map(|request| request.cookies.clone())
        .collect();
    assert_eq!(
        sent_cookies,
        vec![vec![], vec![("mark".to_owned(), "rs1320".to_owned())]]
    );
}
