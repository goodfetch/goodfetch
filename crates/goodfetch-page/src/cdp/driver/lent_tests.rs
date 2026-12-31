use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_cdp::generated::{fetch, target};
use goodfetch_test_support::runtime;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::popups::SessionKey;
use super::{AttachedTarget, Browser, OnPopup, PageDriver, PopupHandler, replay};
use crate::cdp::TargetId;
use crate::errors::Call;
use crate::sync::{AtomicBool, Ordering};

fn browser_answer(cmd: &Value, result: &Value) -> Value {
    json!({ "id": cmd["id"], "result": result })
}

fn session_answer(cmd: &Value, result: &Value) -> Value {
    json!({ "id": cmd["id"], "sessionId": cmd["sessionId"], "result": result })
}

fn session_error(cmd: &Value, message: &str) -> Value {
    json!({
        "id": cmd["id"],
        "sessionId": cmd["sessionId"],
        "error": { "code": -32000, "message": message },
    })
}

fn noopener_attached_event(target_id: &str, session_id: &str) -> target::AttachedToTargetEvent {
    target::AttachedToTargetEvent {
        session_id: session_id.to_owned(),
        target_info: target::TargetInfo {
            target_id: target_id.to_owned(),
            r#type: "page".to_owned(),
            title: String::new(),
            url: "about:blank".to_owned(),
            attached: true,
            opener_id: Some(replay::FRAME.to_owned()),
            can_access_opener: false,
            opener_frame_id: None,
            parent_frame_id: None,
            parent_id: None,
            browser_context_id: Some("context".to_owned()),
            subtype: None,
            embedder_data: None,
        },
        waiting_for_debugger: true,
    }
}

struct TestPopupHandler {
    opener_page: PageDriver,
    enable_real_fetch: bool,
    take_in_result: bool,
    hold_before_fetch: Option<Arc<Notify>>,
    entered_take_in: Arc<Notify>,
    fetch_enabled: Arc<AtomicBool>,
}

impl PopupHandler for TestPopupHandler {
    fn holds(&self, opener: TargetId) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let matches = opener.0 == replay::FRAME;
        Box::pin(async move { matches })
    }

    fn take_in(
        &self,
        target: AttachedTarget,
        _opener: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let page = self.opener_page.attach_popup(target);
        let enable_real_fetch = self.enable_real_fetch;
        let take_in_result = self.take_in_result;
        let hold_before_fetch = self.hold_before_fetch.clone();
        let entered_take_in = Arc::clone(&self.entered_take_in);
        let fetch_enabled = Arc::clone(&self.fetch_enabled);
        Box::pin(async move {
            entered_take_in.notify_one();
            if let Some(gate) = hold_before_fetch {
                gate.notified().await;
            }
            if enable_real_fetch {
                let params = fetch::EnableParams {
                    patterns: Some(vec![fetch::RequestPattern {
                        url_pattern: Some("*".to_owned()),
                        resource_type: None,
                        request_stage: Some(fetch::RequestStage::Request),
                    }]),
                    handle_auth_requests: None,
                };
                if page.opening_command(&params).await.is_ok() {
                    fetch_enabled.store(true, Ordering::Release);
                }
            }
            take_in_result
        })
    }

    fn take_in_lent(
        &self,
        _target: AttachedTarget,
        _lent_page: TargetId,
    ) -> Pin<Box<dyn Future<Output = bool> + Send>> {
        let ok = self.take_in_result;
        Box::pin(async move { ok })
    }
}

/// `create_lent_target` with `about:blank` (`navigate_url: None`) must
/// wait for `adopted_rx` before returning `Ok(answer)`, and on adoption
/// rejection (`None`) must close `created_target` and return `Err`.
#[test]
fn create_lent_target_about_blank_awaits_adoption_and_closes_on_rejection() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection);
        let scope = page.begin_lent_targets();
        let browser = page.browser.clone();
        let call = Call::Action {
            operation: "page.lend",
        };

        let (_, res, commands) = tokio::join!(
            driver.run(),
            async {
                let res = page
                    .create_lent_target(&scope, json!({ "url": "about:blank" }), None, &call)
                    .await;
                drop(scope);
                drop(page);
                res
            },
            async {
                let create_cmd = played.command().await;
                assert_eq!(create_cmd["method"], json!("Target.createTarget"));
                played
                    .send(&[browser_answer(
                        &create_cmd,
                        &json!({ "targetId": "T-BLANK" }),
                    )])
                    .await;

                // Simulate handle_popup_attach rejecting adoption after Target.createTarget returned.
                let info = target::TargetInfo {
                    target_id: "T-BLANK".to_owned(),
                    r#type: "page".to_owned(),
                    title: String::new(),
                    url: "about:blank".to_owned(),
                    attached: true,
                    opener_id: None,
                    can_access_opener: false,
                    opener_frame_id: None,
                    parent_frame_id: None,
                    parent_id: None,
                    browser_context_id: Some("context".to_owned()),
                    subtype: None,
                    embedder_data: None,
                };
                // Resolve attach and send None (adoption rejected).
                let disp = tokio::time::timeout(
                    Duration::from_secs(2),
                    browser.state.popups.resolve_attach(
                        &info,
                        &TargetSession("S-BLANK".to_owned()),
                        true,
                    ),
                )
                .await
                .expect("resolve_attach completes");
                if let super::popups::AttachDisposition::LentTab { adopted, .. } = disp {
                    let _ = adopted.send(None);
                }

                // Because adoption failed, create_lent_target must close T-BLANK before returning Err.
                let close_cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("create_lent_target must close rejected blank target");
                played
                    .send(&[browser_answer(&close_cmd, &json!({ "success": true }))])
                    .await;
                drop(played);
                vec![create_cmd, close_cmd]
            }
        );

        assert!(
            res.is_err(),
            "about:blank create_lent_target must fail closed when adoption is rejected, got {res:?}"
        );
        assert_eq!(commands[1]["method"], json!("Target.closeTarget"));
        assert_eq!(commands[1]["params"]["targetId"], json!("T-BLANK"));
    });
}

/// `create_lent_target` with a non-blank `navigate_url` must propagate
/// `Page.navigate` CDP errors (not discard them with `let _ =`) and close
/// `created_target` before returning `Err`.
#[test]
fn create_lent_target_propagates_navigate_error_and_closes_target() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection);
        let scope = page.begin_lent_targets();
        let browser = page.browser.clone();
        let call = Call::Action {
            operation: "page.lend",
        };
        // Register a dummy popup handler so `resolve_attach` yields `LentTab`.
        let handler: OnPopup = Arc::new(TestPopupHandler {
            opener_page: page.clone(),
            enable_real_fetch: false,
            take_in_result: true,
            hold_before_fetch: None,
            entered_take_in: Arc::new(Notify::new()),
            fetch_enabled: Arc::new(AtomicBool::new(false)),
        });
        browser
            .state
            .popups
            .follow(&"context".to_owned(), SessionKey(1), handler);

        let (_, res, commands) = tokio::join!(
            driver.run(),
            async {
                let res = page
                    .create_lent_target(
                        &scope,
                        json!({ "url": "about:blank" }),
                        Some("http://access.test/corpus/article"),
                        &call,
                    )
                    .await;
                drop(scope);
                drop(page);
                res
            },
            async {
                let create_cmd = played.command().await;
                assert_eq!(create_cmd["method"], json!("Target.createTarget"));
                played
                    .send(&[browser_answer(&create_cmd, &json!({ "targetId": "T-NAV" }))])
                    .await;

                let info = target::TargetInfo {
                    target_id: "T-NAV".to_owned(),
                    r#type: "page".to_owned(),
                    title: String::new(),
                    url: "about:blank".to_owned(),
                    attached: true,
                    opener_id: None,
                    can_access_opener: false,
                    opener_frame_id: None,
                    parent_frame_id: None,
                    parent_id: None,
                    browser_context_id: Some("context".to_owned()),
                    subtype: None,
                    embedder_data: None,
                };
                let disp = browser
                    .state
                    .popups
                    .resolve_attach(&info, &TargetSession("S-NAV".to_owned()), true)
                    .await;
                match disp {
                    super::popups::AttachDisposition::LentTab { adopted, .. } => {
                        let _ = adopted.send(Some(TargetSession("S-NAV".to_owned())));
                    }
                    _ => panic!("expected LentTab disposition"),
                }

                let nav_cmd = played.command().await;
                assert_eq!(nav_cmd["method"], json!("Page.navigate"));
                assert_eq!(nav_cmd["sessionId"], json!("S-NAV"));
                played
                    .send(&[session_error(&nav_cmd, "Cannot navigate to invalid URL")])
                    .await;

                // Must close T-NAV after Page.navigate returns Err!
                let close_cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                    .await
                    .expect("create_lent_target must close target when Page.navigate errors");
                played
                    .send(&[browser_answer(&close_cmd, &json!({ "success": true }))])
                    .await;
                drop(played);
                vec![create_cmd, nav_cmd, close_cmd]
            }
        );

        assert!(
            res.is_err(),
            "create_lent_target must propagate Page.navigate Err, got {res:?}"
        );
        assert_eq!(commands[2]["method"], json!("Target.closeTarget"));
        assert_eq!(commands[2]["params"]["targetId"], json!("T-NAV"));
    });
}

/// On a `noopener` popup whose Session installs real `Fetch.enable`,
/// pre-adopt `Fetch` must stay active across `prepare_page` and into
/// `handler.take_in` (never calling `Fetch.disable` before handoff),
/// aborting any `Fetch.requestPaused` arriving during that window.
#[test]
fn prepare_noopener_popup_keeps_fetch_until_interception_handoff_with_zero_gap() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let opener_page = PageDriver::played(connection);
        let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
        let hold_before_fetch = Arc::new(Notify::new());
        let entered_take_in = Arc::new(Notify::new());
        let fetch_enabled = Arc::new(AtomicBool::new(false));
        let handler: OnPopup = Arc::new(TestPopupHandler {
            opener_page: opener_page.clone(),
            enable_real_fetch: true,
            take_in_result: true,
            hold_before_fetch: Some(Arc::clone(&hold_before_fetch)),
            entered_take_in: Arc::clone(&entered_take_in),
            fetch_enabled: Arc::clone(&fetch_enabled),
        });
        browser
            .state
            .popups
            .follow(&"context".to_owned(), SessionKey(1), handler);

        let (_, (), methods) = tokio::join!(
            driver.run(),
            async {
                browser
                    .clone()
                    .handle_popup_attach(noopener_attached_event("P-NOOP", "S-NOOP"))
                    .await;
                drop(browser);
                drop(opener_page);
            },
            async {
                let mut methods = Vec::new();
                let mut released_take_in = false;
                let mut sent_late_pause = false;
                let mut late_pause_aborted = false;
                loop {
                    let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                        .await
                        .expect("expected next CDP command");
                    let method = cmd["method"].as_str().unwrap_or("").to_owned();
                    methods.push(method.clone());

                    if method == "Fetch.failRequest"
                        && cmd["params"]["requestId"] == json!("req-late-gap")
                    {
                        late_pause_aborted = true;
                        played.send(&[session_answer(&cmd, &json!({}))]).await;
                        // Now let take_in proceed to install real Fetch.enable.
                        if !released_take_in {
                            released_take_in = true;
                            hold_before_fetch.notify_one();
                        }
                        continue;
                    }

                    played.send(&[session_answer(&cmd, &json!({}))]).await;

                    if method == "Runtime.runIfWaitingForDebugger" {
                        // Emit initial document navigation pause right after unpause.
                        played
                            .send(&[json!({
                                "method": "Fetch.requestPaused",
                                "sessionId": "S-NOOP",
                                "params": {
                                    "requestId": "req-init",
                                    "request": {
                                        "url": "http://access.test/popup",
                                        "method": "GET",
                                        "headers": {},
                                        "initialPriority": "VeryHigh",
                                        "referrerPolicy": "strict-origin-when-cross-origin"
                                    },
                                    "frameId": "P-NOOP",
                                    "resourceType": "Document"
                                }
                            })])
                            .await;
                    }

                    // Once take_in has started (after prepare_page), inject a late Fetch.requestPaused
                    // BEFORE real Fetch.enable runs: pre-adopt Fetch must still abort it!
                    if !sent_late_pause && method == "Emulation.setDeviceMetricsOverride" {
                        // Wait until handler.take_in has actually been entered (post-prepare_page).
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            entered_take_in.notified(),
                        )
                        .await
                        .expect("handler.take_in must be entered after prepare_page");
                        sent_late_pause = true;
                        played
                            .send(&[json!({
                                "method": "Fetch.requestPaused",
                                "sessionId": "S-NOOP",
                                "params": {
                                    "requestId": "req-late-gap",
                                    "request": {
                                        "url": "http://1.access-policy.test/late-race",
                                        "method": "GET",
                                        "headers": {},
                                        "initialPriority": "High",
                                        "referrerPolicy": "strict-origin-when-cross-origin"
                                    },
                                    "frameId": "P-NOOP",
                                    "resourceType": "Fetch"
                                }
                            })])
                            .await;
                    }

                    if method == "Page.navigate" {
                        assert_eq!(cmd["params"]["url"], json!("http://access.test/popup"));
                        break;
                    }
                }
                assert!(
                    late_pause_aborted,
                    "late Fetch.requestPaused during take_in before real Fetch.enable must be aborted"
                );
                drop(played);
                methods
            }
        );

        assert!(
            fetch_enabled.load(Ordering::Acquire),
            "handler.take_in must have installed real Fetch.enable"
        );
        assert!(
            !methods.iter().any(|m| m == "Fetch.disable"),
            "Fetch.disable must NEVER be called when Session interception takes over Fetch.enable (zero gap): {methods:?}"
        );
    });
}

/// On a clean relayed `noopener` popup (`needs_fetch == false`, no real
/// `Fetch.enable` during `take_in`), `Fetch.disable` must run under
/// `run_aborting_pre_adopt_fetch` and fail closed on error (closing the
/// popup target and never replaying `Page.navigate`).
#[test]
fn prepare_noopener_popup_fails_closed_when_clean_relayed_fetch_disable_errors() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let opener_page = PageDriver::played(connection);
        let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
        let handler: OnPopup = Arc::new(TestPopupHandler {
            opener_page: opener_page.clone(),
            enable_real_fetch: false,
            take_in_result: true,
            hold_before_fetch: None,
            entered_take_in: Arc::new(Notify::new()),
            fetch_enabled: Arc::new(AtomicBool::new(false)),
        });
        browser
            .state
            .popups
            .follow(&"context".to_owned(), SessionKey(1), handler);

        let (_, (), methods) = tokio::join!(
            driver.run(),
            async {
                browser
                    .clone()
                    .handle_popup_attach(noopener_attached_event("P-FAIL-DIS", "S-FAIL-DIS"))
                    .await;
                drop(browser);
                drop(opener_page);
            },
            async {
                let mut methods = Vec::new();
                let mut saw_close = false;
                let mut paused_during_disable_aborted = false;
                loop {
                    let Ok(cmd) =
                        tokio::time::timeout(Duration::from_secs(2), played.command()).await
                    else {
                        break;
                    };
                    let method = cmd["method"].as_str().unwrap_or("").to_owned();
                    methods.push(method.clone());

                    if method == "Fetch.disable" {
                        // Emit a Fetch.requestPaused while Fetch.disable is in flight, then fail Fetch.disable.
                        played
                            .send(&[
                                json!({
                                    "method": "Fetch.requestPaused",
                                    "sessionId": "S-FAIL-DIS",
                                    "params": {
                                        "requestId": "req-during-disable",
                                        "request": {
                                            "url": "http://1.access-policy.test/during-disable",
                                            "method": "GET",
                                            "headers": {},
                                            "initialPriority": "High",
                                            "referrerPolicy": "strict-origin-when-cross-origin"
                                        },
                                        "frameId": "P-FAIL-DIS",
                                        "resourceType": "Fetch"
                                    }
                                }),
                                session_error(&cmd, "Fetch.disable failed"),
                            ])
                            .await;
                        continue;
                    }

                    if method == "Fetch.failRequest"
                        && cmd["params"]["requestId"] == json!("req-during-disable")
                    {
                        paused_during_disable_aborted = true;
                        played.send(&[session_answer(&cmd, &json!({}))]).await;
                        continue;
                    }

                    if method == "Target.closeTarget" {
                        assert_eq!(cmd["params"]["targetId"], json!("P-FAIL-DIS"));
                        saw_close = true;
                        played
                            .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                            .await;
                        break;
                    }

                    played.send(&[session_answer(&cmd, &json!({}))]).await;

                    if method == "Runtime.runIfWaitingForDebugger" {
                        played
                            .send(&[json!({
                                "method": "Fetch.requestPaused",
                                "sessionId": "S-FAIL-DIS",
                                "params": {
                                    "requestId": "req-init-2",
                                    "request": {
                                        "url": "http://access.test/popup-2",
                                        "method": "GET",
                                        "headers": {},
                                        "initialPriority": "VeryHigh",
                                        "referrerPolicy": "strict-origin-when-cross-origin"
                                    },
                                    "frameId": "P-FAIL-DIS",
                                    "resourceType": "Document"
                                }
                            })])
                            .await;
                    }
                }
                assert!(
                    paused_during_disable_aborted,
                    "Fetch.requestPaused during Fetch.disable must be aborted: {methods:?}"
                );
                assert!(
                    saw_close,
                    "Fetch.disable failure must fail closed and close popup target: {methods:?}"
                );
                drop(played);
                methods
            }
        );

        assert!(
            !methods.iter().any(|m| m == "Page.navigate"),
            "must NOT replay Page.navigate after Fetch.disable error: {methods:?}"
        );
    });
}

/// When `handler.take_in` rejects a `noopener` popup (`false`), pre-adopt
/// `Fetch` must never be disabled before `Target.closeTarget` closes it.
#[test]
fn prepare_noopener_popup_never_disables_fetch_before_closing_rejected_popup() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let opener_page = PageDriver::played(connection);
        let browser = Browser::from_shared(Arc::clone(&opener_page.browser.shared));
        let handler: OnPopup = Arc::new(TestPopupHandler {
            opener_page: opener_page.clone(),
            enable_real_fetch: false,
            take_in_result: false,
            hold_before_fetch: None,
            entered_take_in: Arc::new(Notify::new()),
            fetch_enabled: Arc::new(AtomicBool::new(false)),
        });
        browser
            .state
            .popups
            .follow(&"context".to_owned(), SessionKey(1), handler);

        let (_, (), methods) = tokio::join!(
            driver.run(),
            async {
                browser
                    .clone()
                    .handle_popup_attach(noopener_attached_event("P-REJ", "S-REJ"))
                    .await;
                drop(browser);
                drop(opener_page);
            },
            async {
                let mut methods = Vec::new();
                loop {
                    let cmd = tokio::time::timeout(Duration::from_secs(2), played.command())
                        .await
                        .expect("expected next CDP command");
                    let method = cmd["method"].as_str().unwrap_or("").to_owned();
                    methods.push(method.clone());
                    if method == "Target.closeTarget" {
                        assert_eq!(cmd["params"]["targetId"], json!("P-REJ"));
                        played
                            .send(&[browser_answer(&cmd, &json!({ "success": true }))])
                            .await;
                        break;
                    }
                    played.send(&[session_answer(&cmd, &json!({}))]).await;
                }
                drop(played);
                methods
            }
        );

        assert!(
            !methods.iter().any(|m| m == "Fetch.disable"),
            "Fetch.disable must never run before closing a rejected noopener popup: {methods:?}"
        );
        assert!(
            methods.iter().any(|m| m == "Target.closeTarget"),
            "rejected noopener popup must be closed via Target.closeTarget: {methods:?}"
        );
    });
}
