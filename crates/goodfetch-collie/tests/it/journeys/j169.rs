//! J-169, "An unattended program meets a Challenge and gets challenge_unsolved
//! at once, then a person completes one in the Live view", on the `sdk-rust`
//! surface (ADRs 0006, 0035, 0063, 0092 and 0102; spec #599, ticket #1067).
//! TypeScript's `tests/journeys/J-169.test.ts` and Python's
//! `tests/journeys/test_j169.py` are its twins.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::time::Duration;

use goodfetch_collie::settings::{Settings, session, timeout};
use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, EngineKind, ErrorCode};
use goodfetch_protocol::page::challenge::{ChallengeStep, ChallengeUnsolvedDetails};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_test_support::{JourneyRun, Tool, browser_cache_in_home, real_time_runtime, tools};

struct StopsTheDaemon<F: FnMut()>(F);

impl<F: FnMut()> Drop for StopsTheDaemon<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Covers: story:8-72, story:8-73, story:8-74
#[test]
fn sdk_rust() {
    let manifest = tools().expect("test tools manifest is set");
    let engine = manifest
        .path(Tool::Collie)
        .expect("collie executable is in test tools manifest");
    let mut run = JourneyRun::start("J-169", "sdk-rust", engine, ResultDocument::journey)
        .expect("J-169's sdk-rust variant starts");
    run.surface_package("goodfetch-collie", env!("CARGO_PKG_VERSION"));

    let proving_ground = run.proving_ground().expect("J-169 has a Proving ground");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.env()
        .user_configuration(&proving_ground.description().reaching());
    let challenge_url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let version_url = proving_ground.url("5.access.test", "/version");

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

    let mut error_code: Option<ErrorCode> = None;
    let mut has_human_pause_step = true;
    let mut session_stayed_open = false;

    run.step(
        "Start an unattended Run with `session.recovery.human_pause: false`, navigate to a Proving ground Challenge that no earlier step clears, and verify `challenge_unsolved` is raised at once with no Human pause step while the Session stays open",
        |_| {
            runtime.block_on(async {
                let settings = Settings::new()
                    .set(session::recovery::HUMAN_PAUSE, false)
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(150))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)));
                let active_run = collie
                    .start()
                    .settings(settings)
                    .await
                    .expect("unattended Run starts");
                let page = active_run.new_page().await.expect("page opens");
                let error = page
                    .goto(&challenge_url)
                    .await
                    .expect_err("unattended Challenge must fail with challenge_unsolved");
                error_code = Some(error.code());
                let details = error
                    .details::<ChallengeUnsolvedDetails>()
                    .expect("challenge_unsolved carries ChallengeUnsolvedDetails");
                has_human_pause_step = details
                    .steps
                    .iter()
                    .any(|step| step.step == ChallengeStep::HumanPause);

                let after = page
                    .goto(&version_url)
                    .await
                    .expect("Session stays open after challenge_unsolved");
                session_stayed_open = after.as_ref().is_some_and(|r| r.status() == 200);
                active_run.finish().await.expect("Run finishes");
            });
        },
    );

    run.check(
        "The unattended Challenge raises typed `challenge_unsolved` at once with `steps` showing no `human_pause`, and the Session remains open for the next navigation",
        |_| {
            assert_eq!(error_code, Some(ErrorCode::CHALLENGE_UNSOLVED));
            assert!(
                !has_human_pause_step,
                "unattended challenge_unsolved must list no human_pause step"
            );
            assert!(
                session_stayed_open,
                "Session must remain open after challenge_unsolved"
            );
        },
    );

    run.finish()
        .expect("J-169's document is written")
        .assert_proved();
}
