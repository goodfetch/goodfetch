//! A call whose promise includes "no" returns its outcome as `Ok(...)`, never
//! an `Err` (story 11-29, ADR 0079; issue 3160): `count()` of nothing is
//! `Ok(0)`, `is_visible()` on an absent or hidden target is `Ok(false)`, and a
//! `goto()` meeting HTTP 404 returns `Ok(Some(response))` with status 404.
//! Played in both async and blocking Rust forms against the Scripted engine.

use std::num::NonZeroUsize;

use goodfetch_collie_client::blocking;
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_test_support::TestEnv;

use crate::scripted_daemon::{daemon_hello, scripted_daemon};

/// Which "no"-outcome call a table row exercises.
#[derive(Debug, Clone, Copy)]
enum NoOutcomeCall {
    CountZero,
    IsVisibleFalse,
    Goto404,
}

/// Which Rust client form plays the script.
#[derive(Debug, Clone, Copy)]
enum Mode {
    Async,
    Blocking,
}

/// The `Ok(...)` outcome returned by a call whose promise includes "no".
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Count(u64),
    Visible(bool),
    Response { status: u16, url: String },
}

/// Plays `call` against `endpoint` using the async Rust client.
fn play_async(endpoint: DaemonEndpoint, call: NoOutcomeCall) -> Outcome {
    let runtime = goodfetch_test_support::real_time_runtime();
    runtime.block_on(async {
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

        let outcome = match call {
            NoOutcomeCall::CountZero => {
                let result = page.locator("#missing").count().await;
                let Ok(count) = result else {
                    panic!("count() of nothing must return Ok(0), got {result:?}");
                };
                Outcome::Count(count)
            }
            NoOutcomeCall::IsVisibleFalse => {
                let result = page.locator("#hidden").is_visible().await;
                let Ok(visible) = result else {
                    panic!("is_visible() of hidden target must return Ok(false), got {result:?}");
                };
                Outcome::Visible(visible)
            }
            NoOutcomeCall::Goto404 => {
                let result = page.goto("https://shop.test/missing").await;
                let Ok(Some(response)) = result else {
                    panic!("goto() meeting 404 must return Ok(Some(Response)), got {result:?}");
                };
                Outcome::Response {
                    status: response.status(),
                    url: response.url().to_owned(),
                }
            }
        };

        run.finish().await.unwrap();
        connection.close().await.unwrap();
        outcome
    })
}

/// Plays `call` against `endpoint` using the blocking Rust client.
fn play_blocking(endpoint: DaemonEndpoint, call: NoOutcomeCall) -> Outcome {
    let one = NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (opened, _said) = goodfetch_test_support::real_time_runtime()
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            daemon_hello(),
        ))
        .unwrap();
    let connection = blocking::ClientConnection::from(opened);
    let run = connection.start().send().unwrap();
    let page = run.new_page().send().unwrap();

    let outcome = match call {
        NoOutcomeCall::CountZero => {
            let result = page.locator("#missing").count().send();
            let Ok(count) = result else {
                panic!("blocking count() of nothing must return Ok(0), got {result:?}");
            };
            Outcome::Count(count)
        }
        NoOutcomeCall::IsVisibleFalse => {
            let result = page.locator("#hidden").is_visible().send();
            let Ok(visible) = result else {
                panic!(
                    "blocking is_visible() of hidden target must return Ok(false), got {result:?}"
                );
            };
            Outcome::Visible(visible)
        }
        NoOutcomeCall::Goto404 => {
            let result = page.goto("https://shop.test/missing").send();
            let Ok(Some(response)) = result else {
                panic!(
                    "blocking goto() meeting 404 must return Ok(Some(Response)), got {result:?}"
                );
            };
            Outcome::Response {
                status: response.status(),
                url: response.url().to_owned(),
            }
        }
    };

    run.finish().send().unwrap();
    connection.close().unwrap();
    outcome
}

/// Each "no"-outcome call returns `Ok(...)` with its outcome and never `Err`,
/// in both async and blocking Rust forms.
///
/// Covers: story:11-29
#[rstest::rstest]
#[case::count_zero(
    "page/no-outcome-count-zero.json",
    NoOutcomeCall::CountZero,
    Outcome::Count(0)
)]
#[case::is_visible_false(
    "page/no-outcome-is-visible-false.json",
    NoOutcomeCall::IsVisibleFalse,
    Outcome::Visible(false)
)]
#[case::goto_404(
    "page/no-outcome-goto-404.json",
    NoOutcomeCall::Goto404,
    Outcome::Response { status: 404, url: "https://shop.test/missing".to_owned() }
)]
fn call_whose_promise_includes_no_returns_ok_outcome(
    #[case] script: &str,
    #[case] call: NoOutcomeCall,
    #[case] expected: Outcome,
    #[values(Mode::Async, Mode::Blocking)] mode: Mode,
) {
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, script);
    let actual = match mode {
        Mode::Async => play_async(endpoint, call),
        Mode::Blocking => play_blocking(endpoint, call),
    };
    let status = process.child().wait().unwrap();

    assert_eq!(actual, expected);
    assert!(
        status.success(),
        "the Scripted engine played {script} whole"
    );
}
