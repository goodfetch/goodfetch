//! A storage page's commit against a browser played in process: the order
//! in which the browser's pipe delivers the main frame's commit and
//! `Page.navigate`'s answer is replayed to the connection's driver.

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_engine::CallError;
use goodfetch_test_support::runtime;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::{Origins, commit};
use crate::cdp::driver::page_reader::PageReader;
use crate::cdp::driver::replay::{self, FRAME, SESSION};
use crate::cdp::driver::{Browser, Connect, SessionDriver, SessionEgress};

/// The origin whose storage the page carries.
const ORIGIN: &str = "https://site.test";

/// How many times the browser's order is replayed, so that the wait takes
/// the commit first in some and the answer first in others.
const REPLAYS: usize = 64;

/// The main frame's commit of the origin's empty document.
fn committed_message() -> Value {
    replay::event(
        "Page.frameNavigated",
        json!({
            "frame": {
                "id": FRAME,
                "loaderId": "loader-o",
                "url": format!("{ORIGIN}/"),
                "domainAndRegistry": "site.test",
                "securityOrigin": ORIGIN,
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        }),
    )
}

/// The played browser a Session's driver connects to.
struct Played(Browser);

impl Connect for Played {
    fn connect(&self) -> impl Future<Output = Result<Browser, CallError>> + Send {
        std::future::ready(Ok(self.0.clone()))
    }
}

/// How many turns of the runtime a watcher's task lags: far more than a
/// capture's commands take to answer in process.
const LAG: usize = 10_000;

/// An origin the browser reported before it answered the capture's first
/// command is captured, however far behind its watcher's task runs: the
/// capture waits for the watcher, so it goes on to open a page of the origin
/// to read its storage.
#[test]
fn a_capture_waits_for_a_watcher_behind_the_browsers_answer() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let browser = Browser::played(connection);
        let session = TargetSession(SESSION.to_owned());
        let origins = Origins::default();
        let watcher =
            PageReader::new(&browser.connection, &session).reading(Some(origins.clone().watcher()));
        let session_driver = SessionDriver::new(
            Played(browser.clone()),
            SessionEgress::default(),
            crate::emulation::SessionEmulation::default(),
            None,
        );
        session_driver
            .context
            .set("context".to_owned())
            .expect("invariant: the driver was just made");
        let captured = Notify::new();
        let (_, (), (), asked) = tokio::join!(
            driver.run(),
            async {
                for _ in 0..LAG {
                    tokio::task::yield_now().await;
                }
                watcher.await;
            },
            async {
                // Refused below, the page of the origin ends the capture.
                let _ = session_driver.capture(&origins).await;
                captured.notify_one();
                drop((session_driver, browser));
            },
            async {
                let command = played.command().await;
                let answer = replay::answer(&command, json!({ "cookies": [] }));
                assert!(
                    played.send(&[committed_message(), answer]).await,
                    "the client left"
                );
                let asked = tokio::select! {
                    command = played.command() => Some(command),
                    () = captured.notified() => None,
                };
                if let Some(command) = &asked {
                    let refused = json!({
                        "id": command["id"],
                        "error": { "code": -32000, "message": "refused" },
                    });
                    assert!(played.send(&[refused]).await, "the client left");
                    captured.notified().await;
                }
                drop(played);
                asked.map(|command| command["method"].clone())
            },
        );

        assert_eq!(asked, Some(json!("Target.createTarget")));
    });
}

/// One replay of a storage page's commit whose `Page.navigate` the browser
/// answers with `navigated`, in one write after the events `before`:
/// whether the page committed the origin's document.
async fn committed_once(before: &[Value], navigated: &Value) -> bool {
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection);
    let session = TargetSession(SESSION.to_owned());
    let mut events = browser.connection.subscribe(Some(&session));
    let call = browser.opening();
    let (_, committed, ()) = tokio::join!(
        driver.run(),
        async {
            let committed = commit(&browser, &session, &mut events, ORIGIN, &call)
                .await
                .expect("invariant: the played browser answers");
            drop((events, browser));
            committed
        },
        async {
            let command = played.command().await;
            let mut messages = before.to_vec();
            messages.push(replay::answer(&command, navigated.clone()));
            assert!(played.send(&messages).await, "the client left");
            played.hold().await;
        }
    );
    committed
}

/// A storage page's commit ends as the browser's answer and the main
/// frame's commit say, whichever of the two the wait reads first (#1770):
/// it waits for both, and a refused navigation ends it whatever came
/// before, so the order the wait polls them in cannot change its end.
#[rstest::rstest]
#[case::committed_then_answered(json!({ "frameId": FRAME, "loaderId": "loader-o" }), true)]
#[case::committed_then_refused(
    json!({ "frameId": FRAME, "loaderId": "loader-o", "errorText": "net::ERR_ABORTED" }),
    false
)]
fn a_storage_pages_commit_ends_alike_whichever_it_reads_first(
    #[case] navigated: Value,
    #[case] committed: bool,
) {
    runtime().block_on(async {
        let mut ends = Vec::new();
        for _ in 0..REPLAYS {
            ends.push(committed_once(&[committed_message()], &navigated).await);
        }

        assert_eq!(ends, [committed; REPLAYS]);
    });
}

/// Carried cookies and `localStorage` round-trip through JSON bytes, report
/// emptiness accurately, and seed an `Origins` set with web origins alone.
#[test]
fn carried_state_round_trips_and_seeds_web_origins() {
    use crate::cdp::carried::Carried;
    use goodfetch_cdp::generated::network;

    assert!(Carried::default().is_empty());

    let carried = Carried::from_captured(
        vec![network::CookieParam {
            name: "mark".to_owned(),
            value: "token-1".to_owned(),
            url: None,
            domain: Some("scope.test".to_owned()),
            path: Some("/".to_owned()),
            secure: Some(false),
            http_only: Some(false),
            same_site: Some(network::CookieSameSite::Lax),
            expires: None,
            priority: None,
            source_scheme: None,
            source_port: None,
            partition_key: None,
        }],
        vec![(
            ORIGIN.to_owned(),
            vec![("mark".to_owned(), "token-1".to_owned())],
        )],
        vec![(
            ORIGIN.to_owned(),
            json!([{ "name": "storage", "version": 1, "stores": [] }]),
        )],
    );
    assert!(!carried.is_empty());

    let bytes = carried.to_bytes().expect("carried state encodes");
    let decoded = Carried::from_bytes(&bytes).expect("carried state decodes");
    assert_eq!(decoded, carried);
    assert_eq!(
        decoded.storage_map().get(ORIGIN),
        Some(&vec![("mark".to_owned(), "token-1".to_owned())])
    );

    let origins = Origins::default();
    origins.seed(
        decoded
            .origins()
            .chain(std::iter::once("about:blank".to_owned())),
    );
    assert_eq!(origins.list(), vec![ORIGIN.to_owned()]);
}

/// Drives `SessionDriver::capture` for [`ORIGIN`] against a played browser
/// whose `Runtime.callFunctionOn` answers `call_result`, returning the capture
/// result and the CDP methods sent for the origin page.
async fn capture_origin_once(
    call_result: Value,
) -> (Result<crate::cdp::carried::Carried, CallError>, Vec<String>) {
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection);
    let origins = Origins::default();
    origins.seed([ORIGIN.to_owned()]);
    let session_driver = SessionDriver::new(
        Played(browser.clone()),
        SessionEgress::default(),
        crate::emulation::SessionEmulation::default(),
        None,
    );
    session_driver
        .context
        .set("context".to_owned())
        .expect("invariant: the driver was just made");
    let (_, result, methods) = tokio::join!(
        driver.run(),
        async {
            let result = session_driver.capture(&origins).await;
            drop((session_driver, browser));
            result
        },
        async {
            let mut methods = Vec::new();
            loop {
                let command = played.command().await;
                let method = command["method"]
                    .as_str()
                    .expect("a command names its method")
                    .to_owned();
                methods.push(method.clone());
                match method.as_str() {
                    "Storage.getCookies" => {
                        let answer = replay::answer(&command, json!({ "cookies": [] }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.createTarget" => {
                        let answer = replay::answer(&command, json!({ "targetId": FRAME }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.attachToTarget" => {
                        let answer = replay::answer(&command, json!({ "sessionId": SESSION }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Fetch.enable" | "Page.enable" => {
                        let answer = replay::answer(&command, json!({}));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Page.navigate" => {
                        let answer = replay::answer(
                            &command,
                            json!({ "frameId": FRAME, "loaderId": "loader-o" }),
                        );
                        assert!(
                            played.send(&[committed_message(), answer]).await,
                            "the client left"
                        );
                    }
                    "Page.createIsolatedWorld" => {
                        let answer = replay::answer(&command, json!({ "executionContextId": 7 }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Runtime.callFunctionOn" => {
                        let answer = replay::answer(&command, call_result.clone());
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.closeTarget" => {
                        let answer = replay::answer(&command, json!({ "success": true }));
                        assert!(played.send(&[answer]).await, "the client left");
                        break;
                    }
                    other => panic!("unexpected CDP command during capture: {other}"),
                }
            }
            drop(played);
            methods
        }
    );
    (result, methods)
}

/// Capturing an origin reads both `localStorage` and `IndexedDB` in a single
/// target and `Runtime.callFunctionOn` call, closing the target afterwards.
#[test]
fn capture_reads_local_storage_and_indexed_db_in_one_origin_visit() {
    runtime().block_on(async {
        let dbs = json!([{
            "name": "app",
            "version": 2,
            "stores": [{
                "name": "records",
                "autoIncrement": false,
                "keyPath": "id",
                "indexes": [],
                "records": [{ "value": { "id": "k1", "v": 42 } }],
            }],
        }]);
        let (result, methods) = capture_origin_once(json!({
            "result": {
                "type": "object",
                "value": {
                    "localStorage": [["mark", "first"]],
                    "indexedDB": dbs,
                },
            },
        }))
        .await;
        let carried = result.expect("capture succeeds");
        assert_eq!(
            carried.storage(),
            &[(
                ORIGIN.to_owned(),
                vec![("mark".to_owned(), "first".to_owned())]
            )]
        );
        assert_eq!(
            carried.indexed_db(),
            &[(
                ORIGIN.to_owned(),
                crate::cdp::carried::IndexedDbOrigin::Captured(dbs)
            )]
        );
        assert_eq!(
            methods,
            vec![
                "Storage.getCookies",
                "Target.createTarget",
                "Target.attachToTarget",
                "Fetch.enable",
                "Page.enable",
                "Page.navigate",
                "Page.createIsolatedWorld",
                "Runtime.callFunctionOn",
                "Target.closeTarget",
            ]
        );
    });
}

/// A capture that cannot read an origin's `IndexedDB` fails with an error
/// naming the origin and still closes its temporary storage target.
#[test]
fn capture_failure_reading_indexed_db_returns_error_naming_the_origin() {
    runtime().block_on(async {
        let (result, methods) = capture_origin_once(json!({
            "result": { "type": "object", "subtype": "error" },
            "exceptionDetails": {
                "exceptionId": 1,
                "text": "Uncaught (in promise)",
                "lineNumber": 0,
                "columnNumber": 0,
                "exception": {
                    "type": "object",
                    "subtype": "error",
                    "description": "SecurityError: The user denied permission to access the database.",
                },
            },
        }))
        .await;
        let error = result.expect_err("IndexedDB read exception must fail capture");
        assert_eq!(
            error.code(),
            goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError.name(),
            "expected InternalError code, got: {error:?}"
        );
        assert!(
            error.message().contains(ORIGIN),
            "expected error to name origin {ORIGIN}, got: {}",
            error.message()
        );
        assert!(
            error.message().contains("SecurityError"),
            "expected error to preserve cause, got: {}",
            error.message()
        );
        assert_eq!(
            methods.last().map(String::as_str),
            Some("Target.closeTarget"),
            "temporary storage target must still close on read failure: {methods:?}"
        );
    });
}

/// Drives `SessionDriver::restore` for `carried` against a played browser and
/// returns the `(functionDeclaration, argument)` pairs sent to
/// `Runtime.callFunctionOn`.
async fn restore_calls(carried: &crate::cdp::carried::Carried) -> Vec<(String, Value)> {
    let ((connection, driver), mut played) = replay::connected();
    let browser = Browser::played(connection);
    let session_driver = SessionDriver::new(
        Played(browser.clone()),
        SessionEgress::default(),
        crate::emulation::SessionEmulation::default(),
        None,
    );
    session_driver
        .context
        .set("context".to_owned())
        .expect("invariant: the driver was just made");
    let (_, result, calls) = tokio::join!(
        driver.run(),
        async {
            let result = session_driver.restore(carried).await;
            drop((session_driver, browser));
            result
        },
        async {
            let mut calls = Vec::new();
            loop {
                let command = played.command().await;
                let method = command["method"]
                    .as_str()
                    .expect("a command names its method")
                    .to_owned();
                match method.as_str() {
                    "Storage.setCookies" | "Fetch.enable" | "Page.enable" => {
                        let answer = replay::answer(&command, json!({}));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.createTarget" => {
                        let answer = replay::answer(&command, json!({ "targetId": FRAME }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.attachToTarget" => {
                        let answer = replay::answer(&command, json!({ "sessionId": SESSION }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Page.navigate" => {
                        let answer = replay::answer(
                            &command,
                            json!({ "frameId": FRAME, "loaderId": "loader-o" }),
                        );
                        assert!(
                            played.send(&[committed_message(), answer]).await,
                            "the client left"
                        );
                    }
                    "Page.createIsolatedWorld" => {
                        let answer = replay::answer(&command, json!({ "executionContextId": 7 }));
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Runtime.callFunctionOn" => {
                        let decl = command["params"]["functionDeclaration"]
                            .as_str()
                            .unwrap_or("")
                            .to_owned();
                        let arg = command["params"]["arguments"][0]["value"].clone();
                        calls.push((decl, arg));
                        let answer = replay::answer(
                            &command,
                            json!({ "result": { "type": "boolean", "value": true } }),
                        );
                        assert!(played.send(&[answer]).await, "the client left");
                    }
                    "Target.closeTarget" => {
                        let answer = replay::answer(&command, json!({ "success": true }));
                        assert!(played.send(&[answer]).await, "the client left");
                        break;
                    }
                    other => panic!("unexpected CDP command during restore: {other}"),
                }
            }
            drop(played);
            calls
        }
    );
    result.expect("restore succeeds");
    calls
}

/// Restoring captured `IndexedDB` passes `encoded: true` to `WRITE_INDEXED_DB`,
/// while restoring imported Playwright 1.64 `storageState` passes `encoded: false`
/// so records containing literal `$gfIdbType` keys are never mis-decoded.
#[test]
fn restore_distinguishes_captured_and_playwright_indexed_db_encodings() {
    runtime().block_on(async {
        let captured_dbs = json!([{
            "name": "app",
            "version": 1,
            "stores": [{
                "name": "kv",
                "autoIncrement": false,
                "keyPath": null,
                "indexes": [],
                "records": [{ "key": "k1", "value": { "$gfIdbType": "undefined" } }],
            }],
        }]);
        let captured = crate::cdp::carried::Carried::from_captured(
            Vec::new(),
            Vec::new(),
            vec![(ORIGIN.to_owned(), captured_dbs.clone())],
        );
        let captured_calls = restore_calls(&captured).await;
        assert_eq!(captured_calls.len(), 1);
        assert_eq!(
            captured_calls[0].1,
            json!({ "encoded": true, "dbs": captured_dbs })
        );

        let playwright_dbs = json!([{
            "name": "app",
            "version": 1,
            "stores": [{
                "name": "kv",
                "autoIncrement": false,
                "keyPath": null,
                "indexes": [],
                "records": [
                    { "key": "k1", "value": { "$gfIdbType": "undefined" } },
                    { "key": "k2", "value": { "$gfIdbType": "map", "v": "not-an-array" } },
                ],
            }],
        }]);
        let storage_state = serde_json::to_vec(&json!({
            "cookies": [],
            "origins": [{
                "origin": ORIGIN,
                "localStorage": [],
                "indexedDB": playwright_dbs,
            }],
        }))
        .expect("storageState JSON encodes");
        let imported =
            crate::state_import::parse_storage_state(&storage_state).expect("storageState parses");
        let carried_import = crate::cdp::carried::Carried::from_imported(imported);
        let import_calls = restore_calls(&carried_import).await;
        assert_eq!(import_calls.len(), 1);
        assert_eq!(
            import_calls[0].1,
            json!({ "encoded": false, "dbs": playwright_dbs })
        );
    });
}
