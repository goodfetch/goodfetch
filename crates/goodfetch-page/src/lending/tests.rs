//! Unit tests for lending handshake validation and command classification
//! (ADR 0089; ticket #749).

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use goodfetch_engine::endpoint::Authorities;
use serde_json::json;
use tokio_tungstenite::tungstenite::http::StatusCode;

use super::{
    CommandDecision, classify_command, refused_history_entry, shared_host_url_allowed,
    validate_handshake,
};

fn loopback() -> Authorities {
    Authorities::loopback(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 43210))
}

#[test]
fn handshake_requires_valid_host_origin_and_token() {
    let auth = loopback();
    let token = "deadbeef0123456789abcdef";

    // Valid Host, no Origin (standard library client), valid Bearer token -> Ok
    assert!(
        validate_handshake(
            Some("127.0.0.1:43210"),
            None,
            Some(&format!("Bearer {token}")),
            &auth,
            token
        )
        .is_ok()
    );

    // Valid localhost Host + matching loopback Origin -> Ok
    assert!(
        validate_handshake(
            Some("localhost:43210"),
            Some("http://localhost:43210"),
            Some(&format!("Bearer {token}")),
            &auth,
            token
        )
        .is_ok()
    );

    // Missing Host -> 403
    assert_eq!(
        validate_handshake(None, None, Some(&format!("Bearer {token}")), &auth, token)
            .unwrap_err()
            .0,
        StatusCode::FORBIDDEN
    );

    // Foreign Host (DNS rebinding) -> 403
    assert_eq!(
        validate_handshake(
            Some("evil.example:43210"),
            None,
            Some(&format!("Bearer {token}")),
            &auth,
            token
        )
        .unwrap_err()
        .0,
        StatusCode::FORBIDDEN
    );

    // Foreign Origin -> 403
    assert_eq!(
        validate_handshake(
            Some("127.0.0.1:43210"),
            Some("https://evil.example"),
            Some(&format!("Bearer {token}")),
            &auth,
            token
        )
        .unwrap_err()
        .0,
        StatusCode::FORBIDDEN
    );

    // Missing token -> 401
    assert_eq!(
        validate_handshake(Some("127.0.0.1:43210"), None, None, &auth, token)
            .unwrap_err()
            .0,
        StatusCode::UNAUTHORIZED
    );

    // Wrong token -> 401
    assert_eq!(
        validate_handshake(
            Some("127.0.0.1:43210"),
            None,
            Some("Bearer wrong-token"),
            &auth,
            token
        )
        .unwrap_err()
        .0,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests the complete ADR 0089 command classification table in one case"
)]
fn command_classification_enforces_adr_0089_table() {
    let ctx = "ctx-1";

    // Browser.close ends attach, never closes browser.
    assert_eq!(
        classify_command("Browser.close", None, &json!({}), ctx, false),
        CommandDecision::EndAttach
    );

    // Download behaviour is a no-op.
    assert_eq!(
        classify_command("Browser.setDownloadBehavior", None, &json!({}), ctx, false),
        CommandDecision::NoOp
    );
    assert_eq!(
        classify_command(
            "Page.setDownloadBehavior",
            Some("s1"),
            &json!({}),
            ctx,
            false
        ),
        CommandDecision::NoOp
    );

    // Target.sendMessageToTarget, browser-wide Network.*, and Browser.setDockTile are refused.
    for method in [
        "Target.createBrowserContext",
        "Target.disposeBrowserContext",
        "Target.attachToBrowserTarget",
        "Target.exposeDevToolsProtocol",
        "Target.sendMessageToTarget",
        "Extensions.loadUnpacked",
        "Browser.crash",
        "Browser.crashGpuProcess",
        "Browser.setDockTile",
        "Network.clearBrowserCache",
        "Network.clearBrowserCookies",
        "Network.getAllCookies",
        "Security.setIgnoreCertificateErrors",
    ] {
        assert!(
            matches!(
                classify_command(method, Some("s1"), &json!({}), ctx, false),
                CommandDecision::Refuse(_)
            ),
            "expected {method} to be refused"
        );
    }

    // Window commands are target-scoped via HandleTargets, not unscoped PassBrowser.
    for method in [
        "Browser.getWindowForTarget",
        "Browser.getWindowBounds",
        "Browser.setWindowBounds",
    ] {
        assert_eq!(
            classify_command(method, None, &json!({}), ctx, false),
            CommandDecision::HandleTargets,
            "expected {method} to be HandleTargets"
        );
    }

    // Context rescoping: null or non-string browserContextId is refused (D1).
    assert!(matches!(
        classify_command(
            "Storage.getCookies",
            None,
            &json!({ "browserContextId": null }),
            ctx,
            false
        ),
        CommandDecision::Refuse(_)
    ));
    assert!(matches!(
        classify_command(
            "Target.createTarget",
            None,
            &json!({ "url": "about:blank", "browserContextId": null }),
            ctx,
            false
        ),
        CommandDecision::Refuse(_)
    ));

    // Target.createTarget with file: URL is refused under shared_host (D1).
    assert!(matches!(
        classify_command(
            "Target.createTarget",
            None,
            &json!({ "url": "file:///etc/passwd" }),
            ctx,
            true
        ),
        CommandDecision::Refuse(_)
    ));

    // DOM.getFileInfo and PWA.launchFilesInApp are refused under shared_host (D37).
    assert!(matches!(
        classify_command("DOM.getFileInfo", Some("s1"), &json!({}), ctx, true),
        CommandDecision::Refuse(_)
    ));
    assert!(matches!(
        classify_command("PWA.launchFilesInApp", Some("s1"), &json!({}), ctx, true),
        CommandDecision::Refuse(_)
    ));

    // Context rescoping: omitted or matching ctx -> RescopeContext; another ctx -> Refuse.
    assert_eq!(
        classify_command("Storage.getCookies", None, &json!({}), ctx, false),
        CommandDecision::RescopeContext
    );
    assert_eq!(
        classify_command(
            "Storage.getCookies",
            None,
            &json!({ "browserContextId": "ctx-1" }),
            ctx,
            false
        ),
        CommandDecision::RescopeContext
    );
    assert!(matches!(
        classify_command(
            "Storage.getCookies",
            None,
            &json!({ "browserContextId": "ctx-other" }),
            ctx,
            false
        ),
        CommandDecision::Refuse(_)
    ));
    assert!(matches!(
        classify_command(
            "Target.createTarget",
            None,
            &json!({ "url": "about:blank", "browserContextId": "ctx-other" }),
            ctx,
            false
        ),
        CommandDecision::Refuse(_)
    ));

    // Browser-level fail-closed for unclassed commands.
    assert!(matches!(
        classify_command("Browser.setPermissionUnknown", None, &json!({}), ctx, false),
        CommandDecision::Refuse(_)
    ));
    assert_eq!(
        classify_command("Browser.getVersion", None, &json!({}), ctx, false),
        CommandDecision::Pass
    );

    // Target-level commands pass on verified sessions.
    assert_eq!(
        classify_command("Runtime.enable", Some("s1"), &json!({}), ctx, false),
        CommandDecision::Pass
    );

    // Shared-host restrictions (#1377).
    assert!(matches!(
        classify_command("DOM.setFileInputFiles", Some("s1"), &json!({}), ctx, true),
        CommandDecision::Refuse(_)
    ));
    assert!(matches!(
        classify_command(
            "Page.navigate",
            Some("s1"),
            &json!({ "url": "file:///etc/passwd" }),
            ctx,
            true
        ),
        CommandDecision::Refuse(_)
    ));
    assert_eq!(
        classify_command(
            "Page.navigate",
            Some("s1"),
            &json!({ "url": "https://example.test/" }),
            ctx,
            true
        ),
        CommandDecision::Pass
    );
    // Clearing a file input (empty files list) is allowed even under shared_host.
    assert_eq!(
        classify_command(
            "DOM.setFileInputFiles",
            Some("s1"),
            &json!({ "files": [] }),
            ctx,
            true
        ),
        CommandDecision::Pass
    );
}

#[test]
fn shared_host_command_classification_blocks_non_http_and_smuggled_urls() {
    let ctx = "ctx-1";
    for bad_url in [
        "file:///etc/passwd",
        "fi\tle:///etc/passwd",
        "chrome://version",
        "view-source:file:///etc/passwd",
        "data:text/html,hi",
        "ftp://example.test/file",
    ] {
        assert!(
            matches!(
                classify_command(
                    "Page.navigate",
                    Some("s1"),
                    &json!({ "url": bad_url }),
                    ctx,
                    true
                ),
                CommandDecision::Refuse(_)
            ),
            "Page.navigate must refuse {bad_url:?} under shared_host"
        );
        assert!(
            matches!(
                classify_command(
                    "Fetch.continueRequest",
                    Some("s1"),
                    &json!({ "requestId": "r1", "url": bad_url }),
                    ctx,
                    true
                ),
                CommandDecision::Refuse(_)
            ),
            "Fetch.continueRequest must refuse {bad_url:?} under shared_host"
        );
        assert!(
            matches!(
                classify_command(
                    "Network.loadNetworkResource",
                    Some("s1"),
                    &json!({ "url": bad_url }),
                    ctx,
                    true
                ),
                CommandDecision::Refuse(_)
            ),
            "Network.loadNetworkResource must refuse {bad_url:?} under shared_host"
        );
    }

    // Missing or non-string URLs fail closed for Page.navigate and Network.loadNetworkResource.
    for params in [json!({}), json!({ "url": null }), json!({ "url": 42 })] {
        assert!(matches!(
            classify_command("Page.navigate", Some("s1"), &params, ctx, true),
            CommandDecision::Refuse(_)
        ));
        assert!(matches!(
            classify_command(
                "Network.loadNetworkResource",
                Some("s1"),
                &params,
                ctx,
                true
            ),
            CommandDecision::Refuse(_)
        ));
    }

    // Fetch.continueRequest allows omitted url or HTTP(S) url, refuses non-string url.
    assert_eq!(
        classify_command(
            "Fetch.continueRequest",
            Some("s1"),
            &json!({ "requestId": "r1" }),
            ctx,
            true
        ),
        CommandDecision::Pass
    );
    assert_eq!(
        classify_command(
            "Fetch.continueRequest",
            Some("s1"),
            &json!({ "requestId": "r1", "url": "https://example.test/ok" }),
            ctx,
            true
        ),
        CommandDecision::Pass
    );
    assert!(matches!(
        classify_command(
            "Fetch.continueRequest",
            Some("s1"),
            &json!({ "requestId": "r1", "url": null }),
            ctx,
            true
        ),
        CommandDecision::Refuse(_)
    ));

    // Target.createTarget allows omitted, "", about:blank, http/https; refuses chrome://, file:, non-string.
    for allowed in [
        json!({}),
        json!({ "url": "" }),
        json!({ "url": "about:blank" }),
        json!({ "url": "https://example.test/" }),
    ] {
        assert_eq!(
            classify_command("Target.createTarget", None, &allowed, ctx, true),
            CommandDecision::HandleTargets,
            "Target.createTarget should allow {allowed}"
        );
    }
    for refused in [
        json!({ "url": "chrome://settings" }),
        json!({ "url": "fi\tle:///etc/passwd" }),
        json!({ "url": "view-source:file:///etc/passwd" }),
        json!({ "url": null }),
        json!({ "url": 123 }),
    ] {
        assert!(
            matches!(
                classify_command("Target.createTarget", None, &refused, ctx, true),
                CommandDecision::Refuse(_)
            ),
            "Target.createTarget must refuse {refused} under shared_host"
        );
    }

    // Allowed schemes under shared_host for Page.navigate and Network.loadNetworkResource.
    for ok_url in [
        "http://example.test/",
        "https://example.test/page",
        "about:blank",
        "javascript:void(0)",
    ] {
        assert!(
            shared_host_url_allowed(ok_url),
            "shared_host_url_allowed should allow {ok_url}"
        );
        assert_eq!(
            classify_command(
                "Page.navigate",
                Some("s1"),
                &json!({ "url": ok_url }),
                ctx,
                true
            ),
            CommandDecision::Pass,
            "Page.navigate should allow {ok_url}"
        );
        assert_eq!(
            classify_command(
                "Network.loadNetworkResource",
                Some("s1"),
                &json!({ "url": ok_url }),
                ctx,
                true
            ),
            CommandDecision::Pass,
            "Network.loadNetworkResource should allow {ok_url}"
        );
    }

    for bad_url in [
        "file:///etc/passwd",
        "fi\tle:///etc/passwd",
        "chrome://version",
        "view-source:file:///etc/passwd",
        "data:text/html,hi",
        "ftp://example.test/file",
        "",
    ] {
        assert!(
            !shared_host_url_allowed(bad_url),
            "shared_host_url_allowed must reject {bad_url:?}"
        );
    }

    // History commands return CheckHistory under shared_host on a session, Pass locally, Refuse at browser level.
    for method in ["Page.reload", "Page.navigateToHistoryEntry"] {
        assert_eq!(
            classify_command(method, Some("s1"), &json!({}), ctx, true),
            CommandDecision::CheckHistory,
            "{method} must require CheckHistory under shared_host"
        );
        assert_eq!(
            classify_command(method, Some("s1"), &json!({}), ctx, false),
            CommandDecision::Pass,
            "{method} should Pass when not shared_host"
        );
        assert!(matches!(
            classify_command(method, None, &json!({}), ctx, true),
            CommandDecision::Refuse(_)
        ));
    }
}

#[test]
fn refused_history_entry_enforces_shared_host_scheme_and_fails_closed() {
    let history = json!({
        "currentIndex": 1,
        "entries": [
            { "id": 10, "url": "https://example.test/start" },
            { "id": 11, "url": "file:///etc/passwd" },
            { "id": 12, "url": "chrome://version" }
        ]
    });

    // Page.reload checks entries[currentIndex].url.
    assert!(refused_history_entry("Page.reload", &json!({}), &history).is_some());
    let https_current = json!({
        "currentIndex": 0,
        "entries": history["entries"]
    });
    assert_eq!(
        refused_history_entry("Page.reload", &json!({}), &https_current),
        None
    );

    // Page.navigateToHistoryEntry checks matching entryId.
    assert_eq!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": 10 }),
            &history
        ),
        None
    );
    assert!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": 11 }),
            &history
        )
        .is_some()
    );
    assert!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": 12 }),
            &history
        )
        .is_some()
    );

    // Fail-closed cases: missing entries, out-of-range index, missing/non-int/unmatched entryId.
    assert!(refused_history_entry("Page.reload", &json!({}), &json!({})).is_some());
    assert!(
        refused_history_entry(
            "Page.reload",
            &json!({}),
            &json!({ "currentIndex": 99, "entries": [] })
        )
        .is_some()
    );
    assert!(
        refused_history_entry(
            "Page.reload",
            &json!({}),
            &json!({ "currentIndex": -1, "entries": history["entries"] })
        )
        .is_some()
    );
    assert!(refused_history_entry("Page.navigateToHistoryEntry", &json!({}), &history).is_some());
    assert!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": "10" }),
            &history
        )
        .is_some()
    );
    assert!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": 999 }),
            &history
        )
        .is_some()
    );
    assert!(
        refused_history_entry(
            "Page.navigateToHistoryEntry",
            &json!({ "entryId": 10 }),
            &json!({})
        )
        .is_some()
    );
}

goodfetch_test_support::fuzz_replay!(crate::fuzz_lent_cdp_frame, "fuzz/lent_cdp_frame");
