//! `blocked` and `challenge_unsolved`: typed facts and Session stays open
//! (ADRs 0035, 0079, 0092 and 0118; issue 1320): the
//! `blocked-and-challenge-unsolved` client conformance case played against
//! the Scripted engine as a Daemon. TypeScript's
//! `blocked-and-challenge-unsolved.test.ts` and Python's
//! `test_blocked_and_challenge_unsolved.py` are its twins.

use std::time::{Duration, SystemTime};

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    BlockCause, BlockedDetails, ChallengeStep, ChallengeStepOutcome, ChallengeStepRecord,
    ChallengeUnsolvedDetails, ClientConnection, ConnectionRuntime, Error, ErrorCode, UrlMatcher,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::page::storage::{Cookie, CookieSameSite, NewCookie};
use goodfetch_test_support::{TestEnv, case_logs};
use serde_json::{Value, json};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

/// 2026-11-21T08:00:00Z: 498,680 hours after the Unix epoch.
const SITE_ASKS_FOR: Duration = Duration::from_hours(498_680);

struct Outcomes {
    rate_limited: Error,
    next_call_blocked: Error,
    after_block_title: Option<Value>,
    unknown_cause: Error,
    unsolved_challenge: Error,
    unsolved_captcha: Error,
    kept_cookies: Vec<Cookie>,
    ok_status: u16,
}

async fn play(endpoint: DaemonEndpoint) -> Outcomes {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();

    let run = connection.start().await.unwrap();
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
    connection.close().await.unwrap();

    Outcomes {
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

/// The `blocked-and-challenge-unsolved` client conformance case, played by the
/// Scripted engine's Daemon: waiting navigations (`goto`, `wait_for_url`) and
/// the page's next call after a non-waiting click surface `blocked` with typed
/// `BlockedDetails` (keeping unknown Block causes as received and parsing
/// `retry_after` as `SystemTime`), unsolved challenges surface
/// `challenge_unsolved` with typed `ChallengeUnsolvedDetails` and ladder
/// `steps`, and the Session stays open with its cookies.
///
/// Covers: `story:11-102`, `error:blocked`, `error:challenge_unsolved`, `block-cause:rate_limit`, `block-cause:ip_block`, `block-cause:challenge`, `block-cause:captcha`
#[test]
fn blocked_and_challenge_unsolved() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "blocked-and-challenge-unsolved",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/blocked-and-challenge-unsolved.json");
    let outcomes = goodfetch_test_support::real_time_runtime().block_on(play(endpoint));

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
            assert_eq!(
                (
                    outcomes.unknown_cause.code(),
                    outcomes.unknown_cause.group(),
                    outcomes.unknown_cause.retryable(),
                ),
                (ErrorCode::BLOCKED, ErrorGroup::Page, false)
            );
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
                    outcomes.unsolved_challenge.url(),
                ),
                (
                    ErrorCode::CHALLENGE_UNSOLVED,
                    ErrorGroup::Page,
                    false,
                    Some("https://shop.test/interstitial"),
                )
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
                (
                    outcomes.unsolved_captcha.code(),
                    outcomes.unsolved_captcha.group(),
                    outcomes.unsolved_captcha.retryable(),
                ),
                (ErrorCode::CHALLENGE_UNSOLVED, ErrorGroup::Page, false)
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
            assert_eq!(outcomes.kept_cookies[0].domain, "shop.test");
            assert_eq!(outcomes.kept_cookies[0].expires, None);
            assert_eq!(outcomes.ok_status, 200);
        },
    );

    assert!(
        process.child().wait().unwrap().success(),
        "the Scripted engine played its script whole"
    );
}
