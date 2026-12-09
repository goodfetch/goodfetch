//! The Human pause and how it ends through the client crate (ADRs 0080, 0092
//! and 0113; issue 1313): the `human-pause-and-ending` client conformance case
//! played against the Scripted engine as a Daemon, in both async and blocking
//! forms. TypeScript's `human-pause.test.ts` and Python's `test_human_pause.py`
//! are its twins.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::time::Duration;

use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    AriaRole, CallCancelledDetails, CancelledBy, ClientConnection, ClosedValue, ConnectionRuntime,
    Error, ErrorCode, HumanPauseDeclinedDetails, HumanPauseResult, PauseResolvedBy, RoleOptions,
    UrlMatcher, blocking,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_test_support::{TestEnv, case_logs, real_time_runtime};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::failure;

struct Outcomes {
    by_person: HumanPauseResult,
    by_condition: HumanPauseResult,
    declined: Error,
    timed_out: Error,
    browser_closed: Error,
}

async fn play_async(endpoint: DaemonEndpoint) -> Outcomes {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();

    let run = connection.start().await.unwrap();
    let page = run.new_page().await.unwrap();

    let by_person = page
        .pause()
        .reason("Complete sign-in")
        .until("**/account")
        .await
        .unwrap()
        .into_inner();

    let heading = page
        .get_by_role(AriaRole::Heading, RoleOptions::default().name("Welcome"))
        .first();
    let by_condition = page.pause().until(&heading).await.unwrap().into_inner();

    let declined = failure(
        page.pause()
            .reason("Approve transfer")
            .until(UrlMatcher::Regex {
                pattern: r"/confirm$".to_owned(),
            })
            .await,
    );

    let timed_out = failure(
        page.pause()
            .reason("Solve challenge")
            .timeout(Duration::from_secs(5))
            .await,
    );

    let browser_closed = failure(
        page.pause()
            .reason("Sign in in browser window")
            .no_timeout()
            .await,
    );

    run.finish().await.unwrap();
    connection.close().await.unwrap();

    Outcomes {
        by_person,
        by_condition,
        declined,
        timed_out,
        browser_closed,
    }
}

fn play_blocking(endpoint: DaemonEndpoint) -> Outcomes {
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let connection = real_time_runtime().block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        )
        .await
        .unwrap();
        blocking::ClientConnection::from(connection)
    });

    let run = connection.start().send().unwrap();
    let page = run.new_page().send().unwrap();

    let by_person = page
        .pause()
        .reason("Complete sign-in")
        .until("**/account")
        .send()
        .unwrap()
        .into_inner();

    let heading = page
        .get_by_role(AriaRole::Heading, RoleOptions::default().name("Welcome"))
        .first();
    let by_condition = page.pause().until(&heading).send().unwrap().into_inner();

    let declined = failure(
        page.pause()
            .reason("Approve transfer")
            .until(UrlMatcher::Regex {
                pattern: r"/confirm$".to_owned(),
            })
            .send(),
    );

    let timed_out = failure(
        page.pause()
            .reason("Solve challenge")
            .timeout(Duration::from_secs(5))
            .send(),
    );

    let browser_closed = failure(
        page.pause()
            .reason("Sign in in browser window")
            .no_timeout()
            .send(),
    );

    run.finish().send().unwrap();
    connection.close().unwrap();

    Outcomes {
        by_person,
        by_condition,
        declined,
        timed_out,
        browser_closed,
    }
}

fn assert_outcomes(outcomes: &Outcomes) {
    assert_eq!(outcomes.by_person.resolved_by, PauseResolvedBy::Person);
    assert_eq!(outcomes.by_person.person.as_deref(), Some("alice"));
    assert_eq!(outcomes.by_person.waited, Duration::from_millis(5_250));

    assert_eq!(
        outcomes.by_condition.resolved_by,
        PauseResolvedBy::Condition
    );
    assert_eq!(outcomes.by_condition.person, None);
    assert_eq!(outcomes.by_condition.waited, Duration::from_millis(1_500));

    assert_eq!(
        (
            outcomes.declined.code(),
            outcomes.declined.group(),
            outcomes.declined.retryable(),
        ),
        (ErrorCode::HUMAN_PAUSE_DECLINED, ErrorGroup::Refused, false)
    );
    assert_eq!(
        outcomes.declined.details::<HumanPauseDeclinedDetails>(),
        Some(HumanPauseDeclinedDetails {
            person: Some("alice".to_owned()),
            note: Some("wrong account".to_owned()),
        })
    );

    assert_eq!(
        (
            outcomes.timed_out.code(),
            outcomes.timed_out.group(),
            outcomes.timed_out.retryable(),
        ),
        (
            ErrorCode::DEADLINE_EXCEEDED,
            ErrorGroup::DeadlineExceeded,
            true,
        )
    );
    assert_eq!(
        outcomes.timed_out.limit().map(|limit| limit.key),
        Some("timeout.human_pause".to_owned())
    );

    assert_eq!(
        (
            outcomes.browser_closed.code(),
            outcomes.browser_closed.group(),
            outcomes.browser_closed.retryable(),
        ),
        (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false)
    );
    assert_ne!(
        outcomes.browser_closed.code(),
        ErrorCode::HUMAN_PAUSE_DECLINED
    );
    assert_eq!(
        outcomes.browser_closed.details::<CallCancelledDetails>(),
        Some(CallCancelledDetails {
            by: CancelledBy::Browser,
            closed: Some(ClosedValue::Page),
            person: None,
        })
    );
}

/// The `human-pause-and-ending` client conformance case, played by the
/// Scripted engine's Daemon in both async and blocking forms.
///
/// Covers: story:11-49, story:11-94, story:11-96, operation:page.pause, error:human_pause_declined, error:call_cancelled, error:deadline_exceeded, setting:timeout.human_pause
#[test]
fn human_pause_and_ending() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "human-pause-and-ending",
        RustMode::Daemon,
    )
    .unwrap();

    // Async API
    {
        let env = TestEnv::new();
        let (process, endpoint) = scripted_daemon(&env, "run/human-pause-and-ending.json");
        let outcomes = real_time_runtime().block_on(play_async(endpoint));
        assert_outcomes(&outcomes);
        assert!(
            process.child().wait().unwrap().success(),
            "the Scripted engine played its script whole (async)"
        );
    }

    // Blocking API
    {
        let env = TestEnv::new();
        let (process, endpoint) = scripted_daemon(&env, "run/human-pause-and-ending.json");
        let outcomes = play_blocking(endpoint);
        assert_outcomes(&outcomes);
        assert!(
            process.child().wait().unwrap().success(),
            "the Scripted engine played its script whole (blocking)"
        );
    }
}
