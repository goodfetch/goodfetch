//! Raw CDP sessions (`page.new_cdp_session()`, ADRs 0085 and 0099; issue 1304)
//! against real Chromium on the local Proving ground, in Rust's `linked` mode
//! (async `CdpSession` + `EventStream` and `blocking::CdpSession` +
//! `blocking::EventIter`).

use goodfetch_collie::{CdpCommandRefusedDetails, CdpSession, Collie, ErrorCode, blocking};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_test_support::{
    ProvingGround, TestEnv, browser_cache_in_home, case_logs, real_time_runtime,
};
use serde_json::json;

use super::options;

const SEED: u64 = 1304;

fn proving_ground(env: &TestEnv) -> ProvingGround {
    browser_cache_in_home(env).unwrap();
    let pg = ProvingGround::start(env, SEED).unwrap();
    env.user_configuration(&pg.description().reaching());
    pg
}

/// The `cdp-session-on-a-page` client conformance case on real Chromium
/// (linked async API): commands and events round-trip as JSON,
/// `Target.closeTarget` raises `cdp_command_refused`, and `close()` ends the
/// `EventStream` cleanly and closes later calls.
/// Covers: `story:11-88`, `operation:page.new_cdp_session`, `operation:cdp_session.send`, `operation:cdp_session.on`, `operation:cdp_session.close`, `event:cdp_session.event`, `error:cdp_command_refused`
#[test]
fn cdp_session_on_a_chromium_page_async() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "cdp-session-on-a-page",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let pg = proving_ground(&env);
    let first_url = pg.start_url("catalog/1").unwrap();
    let second_url = pg.start_url("catalog/2").unwrap();

    let (eval_result, metrics, navigated_url, refused, ended_after_close, send_after_close) =
        real_time_runtime().block_on(async {
            let collie = Collie::connect(options(&env)).await.unwrap();
            let run = collie.start().await.unwrap();
            let page = run.new_page().await.unwrap();
            let cdp: CdpSession = page.new_cdp_session().await.unwrap();

            cdp.send("Emulation.setCPUThrottlingRate")
                .params(json!({ "rate": 4 }))
                .await
                .unwrap();
            let eval_result = cdp
                .send("Runtime.evaluate")
                .params(json!({ "expression": "20 + 22" }))
                .await
                .unwrap();
            let metrics = cdp.send("Page.getLayoutMetrics").await.unwrap();

            let mut frames = cdp.on("Page.frameNavigated");
            cdp.send("Page.navigate")
                .params(json!({ "url": first_url }))
                .await
                .unwrap();
            let navigated_url = loop {
                let params = frames
                    .next()
                    .await
                    .expect("stream ended before Page.frameNavigated")
                    .unwrap();
                if let Some(url) = params["frame"]["url"].as_str()
                    && url == first_url
                {
                    break url.to_owned();
                }
            };

            let refused = cdp
                .send("Target.closeTarget")
                .params(json!({ "targetId": "TARGET-OTHER" }))
                .await
                .unwrap_err();

            cdp.close().await.unwrap();
            // Closing the session ends its `EventStream` cleanly (`None`).
            let ended_after_close = loop {
                match frames.next().await {
                    None => break true,
                    Some(Ok(params)) => {
                        assert_ne!(params["frame"]["url"].as_str(), Some(second_url.as_str()));
                    }
                    Some(Err(error)) => panic!("unexpected stream error after close: {error:?}"),
                }
            };

            let send_after_close = cdp
                .send("Emulation.setCPUThrottlingRate")
                .params(json!({ "rate": 1 }))
                .await
                .unwrap_err();

            page.goto(&second_url).await.unwrap();
            run.finish().await.unwrap();
            collie.close().await.unwrap();
            (
                eval_result,
                metrics,
                navigated_url,
                refused,
                ended_after_close,
                send_after_close,
            )
        });

    case.check("raw CDP commands round-trip as JSON values", || {
        assert_eq!(eval_result["result"]["value"], json!(42));
        assert!(metrics.get("cssLayoutViewport").is_some(), "{metrics}");
    });
    case.check("raw CDP event round-trips as JSON", || {
        assert_eq!(navigated_url, first_url);
    });
    case.check("Target.closeTarget raises cdp_command_refused", || {
        assert_eq!(refused.code(), ErrorCode::CDP_COMMAND_REFUSED);
        let details: CdpCommandRefusedDetails = refused.details().unwrap();
        assert_eq!(details.method, "Target.closeTarget");
    });
    case.check(
        "closing the CDP session ends its EventStream and closes later calls",
        || {
            assert!(ended_after_close);
            assert_eq!(send_after_close.code(), ErrorCode::CLOSED);
        },
    );
}

/// The same `cdp-session-on-a-page` case through `blocking::CdpSession` and
/// `blocking::EventIter`.
/// Covers: `story:11-88`, `operation:page.new_cdp_session`, `operation:cdp_session.send`, `operation:cdp_session.on`, `operation:cdp_session.close`, `event:cdp_session.event`, `error:cdp_command_refused`
#[test]
fn cdp_session_on_a_chromium_page_blocking() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "cdp-session-on-a-page",
        RustMode::Linked,
    )
    .unwrap();
    let env = TestEnv::new();
    let pg = proving_ground(&env);
    let first_url = pg.start_url("catalog/1").unwrap();

    let collie = blocking::Collie::connect(options(&env)).unwrap();
    let run = collie.start().send().unwrap();
    let page = run.new_page().send().unwrap();
    let cdp: blocking::CdpSession = page.new_cdp_session().send().unwrap();

    let eval_result = cdp
        .send("Runtime.evaluate")
        .params(json!({ "expression": "20 + 22" }))
        .send()
        .unwrap();

    let mut frames = cdp.on("Page.frameNavigated");
    cdp.send("Page.navigate")
        .params(json!({ "url": first_url }))
        .send()
        .unwrap();
    let navigated_url = loop {
        let params = frames
            .next()
            .expect("iterator ended before Page.frameNavigated")
            .unwrap();
        if let Some(url) = params["frame"]["url"].as_str()
            && url == first_url
        {
            break url.to_owned();
        }
    };

    let refused = cdp
        .send("Target.closeTarget")
        .params(json!({ "targetId": "TARGET-OTHER" }))
        .send()
        .unwrap_err();

    cdp.close().send().unwrap();
    let ended_after_close = frames.by_ref().all(|item| item.is_ok());
    let send_after_close = cdp
        .send("Emulation.setCPUThrottlingRate")
        .params(json!({ "rate": 1 }))
        .send()
        .unwrap_err();

    run.finish().send().unwrap();
    collie.close().unwrap();

    case.check("blocking send and on round-trip on real Chromium", || {
        assert_eq!(eval_result["result"]["value"], json!(42));
        assert_eq!(navigated_url, first_url);
    });
    case.check(
        "blocking Target.closeTarget raises cdp_command_refused",
        || {
            assert_eq!(refused.code(), ErrorCode::CDP_COMMAND_REFUSED);
        },
    );
    case.check(
        "closing the blocking CDP session ends its EventIter and closes later calls",
        || {
            assert!(ended_after_close);
            assert_eq!(send_after_close.code(), ErrorCode::CLOSED);
        },
    );
}
