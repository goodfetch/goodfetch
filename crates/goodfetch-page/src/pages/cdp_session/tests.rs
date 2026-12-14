//! Unit tests for raw CDP session refusal rules (`page.newCDPSession()`,
//! ticket #751, ADR 0085).

use rstest::rstest;
use serde_json::json;

use crate::lending::CommandDecision;

use super::{classify_session_command, refused_command};

// Covers: story:5-106
// Covers: error:cdp_command_refused
#[rstest]
#[case::attach_to_target("Target.attachToTarget", false, false, true)]
#[case::attach_to_browser_target("Target.attachToBrowserTarget", false, false, true)]
#[case::auto_attach_related("Target.autoAttachRelated", false, false, true)]
#[case::send_message_to_target("Target.sendMessageToTarget", false, false, true)]
#[case::get_targets("Target.getTargets", false, false, true)]
#[case::get_browser_contexts("Target.getBrowserContexts", false, false, true)]
#[case::set_discover_targets("Target.setDiscoverTargets", false, false, true)]
#[case::set_auto_attach("Target.setAutoAttach", false, false, true)]
#[case::expose_devtools("Target.exposeDevToolsProtocol", false, false, true)]
#[case::close_target("Target.closeTarget", false, false, true)]
#[case::create_target("Target.createTarget", false, false, true)]
#[case::create_browser_context("Target.createBrowserContext", false, false, true)]
#[case::dispose_browser_context("Target.disposeBrowserContext", false, false, true)]
#[case::page_close("Page.close", false, false, true)]
#[case::browser_close_managed("Browser.close", false, false, true)]
#[case::browser_close_borrowed("Browser.close", true, false, true)]
#[case::browser_crash_borrowed("Browser.crash", true, false, true)]
#[case::browser_crash_gpu_borrowed("Browser.crashGpuProcess", true, false, true)]
#[case::security_ignore_cert("Security.setIgnoreCertificateErrors", false, false, true)]
#[case::security_handle_cert("Security.handleCertificateError", false, false, true)]
#[case::security_override_cert("Security.setOverrideCertificateErrors", false, false, true)]
#[case::page_download_behavior("Page.setDownloadBehavior", false, false, true)]
#[case::browser_download_behavior("Browser.setDownloadBehavior", false, false, true)]
#[case::extensions_load("Extensions.loadUnpacked", false, false, true)]
#[case::network_clear_cookies("Network.clearBrowserCookies", false, false, true)]
#[case::shared_host_file_input("DOM.setFileInputFiles", false, true, true)]
#[case::cpu_throttling("Emulation.setCPUThrottlingRate", false, false, false)]
#[case::runtime_evaluate("Runtime.evaluate", false, false, false)]
#[case::runtime_evaluate_borrowed("Runtime.evaluate", true, false, false)]
#[case::network_enable("Network.enable", false, false, false)]
#[case::dom_get_document("DOM.getDocument", false, false, false)]
fn raw_cdp_command_refusal_rules(
    #[case] method: &str,
    #[case] borrowed: bool,
    #[case] shared_host: bool,
    #[case] refused: bool,
) {
    assert_eq!(
        refused_command(method, &json!({}), "ctx-1", borrowed, shared_host).is_some(),
        refused
    );
}

#[test]
fn raw_cdp_session_refuses_file_navigation_under_shared_host() {
    for bad_url in [
        "file:///etc/passwd",
        "fi\tle:///etc/passwd",
        "chrome://version",
        "view-source:file:///etc/passwd",
        "data:text/html,hi",
    ] {
        assert!(
            refused_command(
                "Page.navigate",
                &json!({ "url": bad_url }),
                "ctx-1",
                false,
                true
            )
            .is_some(),
            "Page.navigate must refuse {bad_url:?} under shared_host"
        );
        assert!(
            refused_command(
                "Fetch.continueRequest",
                &json!({ "requestId": "r1", "url": bad_url }),
                "ctx-1",
                false,
                true
            )
            .is_some(),
            "Fetch.continueRequest must refuse {bad_url:?} under shared_host"
        );
        assert!(
            refused_command(
                "Network.loadNetworkResource",
                &json!({ "url": bad_url }),
                "ctx-1",
                false,
                true
            )
            .is_some(),
            "Network.loadNetworkResource must refuse {bad_url:?} under shared_host"
        );
    }
    assert!(
        refused_command(
            "Page.navigate",
            &json!({ "url": "https://example.test/" }),
            "ctx-1",
            false,
            true
        )
        .is_none()
    );
}

#[test]
fn raw_cdp_session_classifies_history_commands_for_shared_host_check() {
    for method in ["Page.reload", "Page.navigateToHistoryEntry"] {
        assert_eq!(
            classify_session_command(method, &json!({}), "ctx-1", false, true),
            CommandDecision::CheckHistory,
            "{method} must require CheckHistory under shared_host"
        );
        assert_eq!(
            classify_session_command(method, &json!({}), "ctx-1", false, false),
            CommandDecision::Pass,
            "{method} should Pass when not shared_host"
        );
    }
}
