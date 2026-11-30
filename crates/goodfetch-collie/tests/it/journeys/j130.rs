//! J-130, "Open a Session from a Saved identity, keep Sessions isolated, and
//! close each with its pages", on the `sdk-rust` surface (ADRs 0056, 0063,
//! 0069, 0078 and 0092; issue 1310): a Rust program drives Collie's shipped
//! executable as a Daemon, logs in on a Proving ground page and saves the
//! identity, then opens one Session from that Saved identity and a second
//! fresh Session in a new Run, confirming the Saved identity sends the login
//! cookie while the fresh Session stays isolated, and that closing the Saved
//! identity Session closes its pages while the fresh Session and the Run's
//! default Session (reached via `page.session()`) keep working. TypeScript's
//! `tests/journeys/J-130.test.ts` and Python's `tests/journeys/test_j130.py`
//! are its twins.

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, EngineKind, ErrorCode};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::settings::session_source::SessionSource;
use goodfetch_test_support::{
    JourneyRun, ReceivedRequests, Tool, browser_cache_in_home, real_time_runtime, tools,
};
use serde_json::json;

const IDENTITY_NAME: &str = "j130-portal";
const LOGIN_TOKEN: &str = "j130-login-session-token";

/// Stops the Daemon `daemon start` launched when the test ends, whether it
/// passed or not.
struct StopsTheDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopsTheDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Returns the `cookie` request header observed by the Proving ground for
/// `target`, if any.
fn observed_cookie<C>(run: &JourneyRun<C>, target: &str) -> Option<String> {
    let observations = run
        .proving_ground()
        .expect("J-130 has a Proving ground")
        .observations()
        .expect("Proving ground observations are readable");
    ReceivedRequests::of(&observations)
        .every()
        .find(|request| request.host == "scope.test" && request.target == target)
        .and_then(|request| {
            request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                .map(|(_, value)| value.clone())
        })
}

/// Covers: story:11-92
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a Journey variant is one test of its every step and check, in its file's order (TESTING.md, Journeys)"
)]
fn sdk_rust() {
    let manifest = tools().expect("test tools manifest is set");
    let engine = manifest
        .path(Tool::Collie)
        .expect("collie executable is in test tools manifest");
    let mut run = JourneyRun::start("J-130", "sdk-rust", engine, ResultDocument::journey)
        .expect("J-130's sdk-rust variant starts");
    run.surface_package("goodfetch-collie", env!("CARGO_PKG_VERSION"));

    let proving_ground = run.proving_ground().expect("J-130 has a Proving ground");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.env()
        .user_configuration(&proving_ground.description().reaching());
    let login_url = proving_ground.url("scope.test", "/storage?mark=j130-login");
    let saved_check_url = proving_ground.url("scope.test", "/?pass=saved");
    let fresh_check_url = proving_ground.url("scope.test", "/?pass=fresh");

    let started_daemon = run
        .command()
        .args(["daemon", "start", "--json"])
        .output()
        .expect("daemon start runs");
    assert!(
        started_daemon.status.success(),
        "daemon start failed: {started_daemon:?}"
    );
    let mut stop_daemon = run.command();
    stop_daemon.args(["daemon", "stop", "--json"]);
    let _stop = StopsTheDaemon(move || {
        let _ = stop_daemon.output();
    });

    let env_os = run.env().env_os();
    let runtime = real_time_runtime();
    let collie = runtime.block_on(async {
        let collie = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env_os),
        )
        .await
        .expect("Rust SDK connects to the started Daemon");
        assert_eq!(collie.engine().kind, EngineKind::Daemon);
        collie
    });

    let mut saved_cookie_header: Option<String> = None;
    let mut fresh_cookie_header: Option<String> = None;
    let mut closed_error_code: Option<ErrorCode> = None;
    let mut fresh_and_default_ok = false;

    run.step(
        "Log in on the Proving ground in a fresh Session and save the Saved identity",
        |_| {
            runtime.block_on(async {
                let first_run = collie.start().await.expect("first Run starts");
                let session = first_run
                    .new_session()
                    .source(None)
                    .await
                    .expect("fresh Session opens");
                let page = session.new_page().await.expect("login page opens");
                page.goto(&login_url).await.expect("login page loads");
                page.evaluate(
                    "(tok) => { document.cookie = 'j130_sid=' + tok + '; Path=/; Max-Age=86400; SameSite=Lax'; return true; }",
                )
                .arg(json!(LOGIN_TOKEN))
                .await
                .expect("login cookie is set");
                let saved_name = session
                    .save_identity(IDENTITY_NAME)
                    .await
                    .expect("Saved identity is saved");
                assert_eq!(saved_name, IDENTITY_NAME);
                first_run.finish().await.expect("first Run finishes");
            });
        },
    );

    let mut second_run_state = None;

    run.step(
        "Start a second Run, open one Session from the Saved identity and a second fresh Session, and load the Proving ground in each",
        |run| {
            let state = runtime.block_on(async {
                let second_run = collie.start().await.expect("second Run starts");
                let saved_session = second_run
                    .new_session()
                    .source(Some(SessionSource::SavedIdentity {
                        name: IDENTITY_NAME.to_owned(),
                    }))
                    .await
                    .expect("Saved identity Session opens");
                let saved_page = saved_session
                    .new_page()
                    .await
                    .expect("Saved identity page opens");
                saved_page
                    .goto(&saved_check_url)
                    .await
                    .expect("Saved identity page loads");

                let fresh_session = second_run
                    .new_session()
                    .source(None)
                    .await
                    .expect("isolated fresh Session opens");
                let fresh_page = fresh_session
                    .new_page()
                    .await
                    .expect("fresh Session page opens");
                fresh_page
                    .goto(&fresh_check_url)
                    .await
                    .expect("fresh Session page loads");

                (second_run, saved_session, saved_page, fresh_session, fresh_page)
            });
            saved_cookie_header = observed_cookie(run, "/?pass=saved");
            fresh_cookie_header = observed_cookie(run, "/?pass=fresh");
            second_run_state = Some(state);
        },
    );

    run.step(
        "Close the Saved identity Session and verify its page refuses calls with `closed` while the fresh Session and the Run's default Session keep working",
        |_| {
            let (second_run, saved_session, saved_page, fresh_session, _fresh_page) =
                second_run_state
                    .take()
                    .expect("second Run opened in prior step");
            runtime.block_on(async {
                saved_session
                    .close()
                    .await
                    .expect("Saved identity Session closes");
                let err = saved_page
                    .goto(&saved_check_url)
                    .await
                    .expect_err("closed Session's page refuses calls");
                closed_error_code = Some(err.code());

                let fresh_second = fresh_session
                    .new_page()
                    .await
                    .expect("fresh Session still opens pages");
                let default_first = second_run
                    .new_page()
                    .await
                    .expect("Run opens page in default Session");
                let default_second = second_run
                    .new_page()
                    .await
                    .expect("Run opens second page in default Session");
                let same_default = default_first.session().id() == default_second.session().id();
                let own_matches = fresh_second.session().id() == fresh_session.id();
                fresh_and_default_ok = same_default
                    && own_matches
                    && default_first.session().id() != fresh_session.id();
                second_run.finish().await.expect("second Run finishes");
                collie.close().await.expect("Connection closes cleanly");
            });
        },
    );

    run.check(
        "The Session opened from the Saved identity sends the saved login cookie to the Proving ground while the fresh Session in the same Run is isolated from it",
        |_| {
            assert!(
                saved_cookie_header
                    .as_deref()
                    .is_some_and(|c| c.contains(LOGIN_TOKEN)),
                "expected Saved identity Session to send login cookie, got {saved_cookie_header:?}"
            );
            assert!(
                !fresh_cookie_header
                    .as_deref()
                    .is_some_and(|c| c.contains(LOGIN_TOKEN)),
                "expected fresh Session to be isolated from login cookie, got {fresh_cookie_header:?}"
            );
        },
    );

    run.check(
        "Closing the Saved identity Session closes its pages, while the fresh Session and the Run's default Session (reached through `page.session()`) still open pages",
        |_| {
            assert_eq!(closed_error_code, Some(ErrorCode::CLOSED));
            assert!(
                fresh_and_default_ok,
                "fresh Session and Run's default Session must stay open and reachable via page.session()"
            );
        },
    );

    run.finish()
        .expect("J-130's document is written")
        .assert_proved();
}
