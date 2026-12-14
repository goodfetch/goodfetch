//! In-process CDP command verification for Session device emulation and
//! re-apply after a Lent page's attach ends (ADR 0089; ticket #3289).

use goodfetch_cdp::SessionId as TargetSession;
use goodfetch_protocol::page::emulation::{
    BrowserPermission, DeviceScaleFactor, Geolocation, NetworkThrottle, Viewport,
};
use goodfetch_test_support::runtime;
use serde_json::{Value, json};

use super::{grant_permissions_command, page_commands};
use crate::cdp::driver::replay::{self, SESSION};
use crate::cdp::driver::{Browser, PageDriver};
use crate::emulation::{ColorScheme, SessionEmulation, SessionMode};

/// Covers: story:5-59
#[test]
fn default_headless_emulation_sends_device_metrics_override_on_open() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let browser = Browser::played(connection);
        let session = TargetSession(SESSION.to_owned());
        let call = browser.opening();
        let emulation = SessionEmulation::default();
        assert_eq!(page_commands(&emulation, false).len(), 1);

        let (_, result, sent) = tokio::join!(
            driver.run(),
            async {
                let res = browser
                    .apply_emulation(&session, &emulation, &call, false)
                    .await;
                drop(browser);
                res
            },
            async {
                let command = played.command().await;
                let method = command["method"].as_str().unwrap_or_default().to_owned();
                let params = command["params"].clone();
                played.send(&[replay::answer(&command, json!({}))]).await;
                drop(played);
                (method, params)
            },
        );

        result.unwrap();
        assert_eq!(sent.0, "Emulation.setDeviceMetricsOverride");
        assert_eq!(sent.1["width"], json!(1280));
        assert_eq!(sent.1["height"], json!(720));
        assert_eq!(sent.1["screenWidth"], json!(1280));
        assert_eq!(sent.1["screenHeight"], json!(720));
        assert_eq!(sent.1["deviceScaleFactor"], json!(1.0));
        assert_eq!(sent.1["mobile"], json!(false));
    });
}

/// Covers: story:5-59
#[test]
fn borrowed_and_headful_null_viewport_send_zero_commands_on_open() {
    let cases = [
        SessionEmulation::borrowed(),
        SessionEmulation {
            viewport: None,
            mode: SessionMode::Headful,
            ..SessionEmulation::default()
        },
    ];
    for emulation in cases {
        runtime().block_on(async {
            let ((connection, driver), played) = replay::connected();
            let browser = Browser::played(connection);
            let session = TargetSession(SESSION.to_owned());
            let call = browser.opening();
            assert!(page_commands(&emulation, false).is_empty());

            // `played.hold()` never answers any command, so if `apply_emulation`
            // sent even one command this test would hang until the deadline
            // instead of succeeding immediately.
            let (_, result, ()) = tokio::join!(
                driver.run(),
                async {
                    let res = browser
                        .apply_emulation(&session, &emulation, &call, false)
                        .await;
                    drop(browser);
                    res
                },
                played.hold(),
            );

            result.unwrap();
        });
    }
}

/// Covers: story:5-59
#[test]
fn reapply_after_attach_restores_every_emulation_command() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection);
        let browser = page.browser.clone();
        let emulation = SessionEmulation {
            viewport: Some(Viewport {
                width: 375,
                height: 812,
            }),
            device_scale_factor: DeviceScaleFactor::new(2.0).unwrap(),
            locale: Some("fr-FR".to_owned()),
            timezone_id: Some("Europe/Paris".to_owned()),
            color_scheme: ColorScheme::Dark,
            java_script_enabled: false,
            geolocation: Some(Geolocation {
                latitude: 48.8566,
                longitude: 2.3522,
                accuracy: Some(5.0),
            }),
            has_touch: true,
            is_mobile: true,
            permissions: vec![
                BrowserPermission::Geolocation,
                BrowserPermission::ClipboardRead,
                BrowserPermission::Accelerometer,
                BrowserPermission::Gyroscope,
            ],
            throttle: Some(NetworkThrottle {
                offline: false,
                latency: 200,
                download_bytes_per_second: Some(50_000),
                upload_bytes_per_second: None,
            }),
            mode: SessionMode::Headless,
        };
        let (_, result, sent) = tokio::join!(
            driver.run(),
            async {
                let res = async {
                    page.reapply_shared_after_attach(&emulation).await?;
                    page.reapply_page_local_after_attach(&emulation).await
                }
                .await;
                drop((page, browser));
                res
            },
            async {
                let mut commands: Vec<(String, Value)> = Vec::new();
                for _ in 0..11 {
                    let command = played.command().await;
                    let method = command["method"].as_str().unwrap_or_default().to_owned();
                    let params = command["params"].clone();
                    played.send(&[replay::answer(&command, json!({}))]).await;
                    commands.push((method, params));
                }
                drop(played);
                commands
            }
        );

        result.unwrap();
        let methods: Vec<&str> = sent.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            vec![
                "Browser.resetPermissions",
                "Browser.grantPermissions",
                "Emulation.setUserAgentOverride",
                "Emulation.setDeviceMetricsOverride",
                "Emulation.setTouchEmulationEnabled",
                "Emulation.setEmulatedMedia",
                "Emulation.setScriptExecutionDisabled",
                "Emulation.setLocaleOverride",
                "Emulation.setTimezoneOverride",
                "Emulation.setGeolocationOverride",
                "Network.emulateNetworkConditions",
            ]
        );
        assert_eq!(
            sent[1].1["permissions"],
            json!(["geolocation", "clipboardReadWrite", "sensors"])
        );
        assert_eq!(sent[2].1["userAgent"], json!(""));
        assert_eq!(sent[2].1["acceptLanguage"], json!("fr-FR"));
        assert_eq!(sent[3].1["width"], json!(375));
        assert_eq!(sent[3].1["height"], json!(812));
        assert_eq!(sent[3].1["mobile"], json!(true));
        assert_eq!(sent[4].1["enabled"], json!(true));
        assert_eq!(sent[5].1["media"], json!(""));
        assert_eq!(sent[5].1["features"][0]["value"], json!("dark"));
        assert_eq!(sent[6].1["value"], json!(true));
        assert_eq!(sent[7].1["locale"], json!("fr-FR"));
        assert_eq!(sent[8].1["timezoneId"], json!("Europe/Paris"));
        assert_eq!(sent[9].1["latitude"], json!(48.8566));
        assert_eq!(sent[10].1["latency"], json!(200.0));
        assert_eq!(sent[10].1["downloadThroughput"], json!(50000.0));
        assert_eq!(sent[10].1["uploadThroughput"], json!(-1.0));
    });
}

/// Covers: story:5-87
#[test]
fn empty_permissions_send_zero_commands_on_context_open() {
    runtime().block_on(async {
        let ((connection, driver), played) = replay::connected();
        let browser = Browser::played(connection);
        let call = browser.opening();
        let emulation = SessionEmulation::default();
        let context = "ctx-1".to_owned();
        assert!(grant_permissions_command(&context, &emulation).is_none());

        let (_, result, ()) = tokio::join!(
            driver.run(),
            async {
                let res = browser.grant_permissions(&context, &emulation, &call).await;
                drop(browser);
                res
            },
            played.hold(),
        );

        result.unwrap();
    });
}

/// Covers: story:5-104
#[test]
fn reapply_shared_and_page_local_are_cleanly_separated() {
    runtime().block_on(async {
        let ((connection, driver), mut played) = replay::connected();
        let page = PageDriver::played(connection);
        let browser = page.browser.clone();
        let emulation = SessionEmulation {
            viewport: Some(Viewport {
                width: 800,
                height: 600,
            }),
            locale: Some("de-DE".to_owned()),
            permissions: vec![BrowserPermission::Geolocation],
            mode: SessionMode::Headless,
            ..SessionEmulation::default()
        };

        let (_, (shared_res, local_res), (shared_cmds, local_cmds)) = tokio::join!(
            driver.run(),
            async {
                let shared = page.reapply_shared_after_attach(&emulation).await;
                let local = page.reapply_page_local_after_attach(&emulation).await;
                drop((page, browser));
                (shared, local)
            },
            async {
                let mut shared_methods = Vec::new();
                for _ in 0..2 {
                    let cmd = played.command().await;
                    assert!(
                        cmd.get("sessionId").is_none(),
                        "shared restoration command must target browser context, not page session: {cmd}"
                    );
                    shared_methods.push(cmd["method"].as_str().unwrap_or_default().to_owned());
                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                let mut local_methods = Vec::new();
                for _ in 0..9 {
                    let cmd = played.command().await;
                    assert_eq!(
                        cmd.get("sessionId").and_then(Value::as_str),
                        Some(SESSION),
                        "page-local restoration command must target the lent page session: {cmd}"
                    );
                    local_methods.push(cmd["method"].as_str().unwrap_or_default().to_owned());
                    played.send(&[replay::answer(&cmd, json!({}))]).await;
                }
                drop(played);
                (shared_methods, local_methods)
            }
        );

        shared_res.unwrap();
        local_res.unwrap();
        assert_eq!(
            shared_cmds,
            vec!["Browser.resetPermissions", "Browser.grantPermissions"]
        );
        assert!(
            local_cmds
                .iter()
                .all(|m| m.starts_with("Emulation.") || m.starts_with("Network.")),
            "page-local restoration must only send page-scoped emulation/network commands: {local_cmds:?}"
        );
    });
}
