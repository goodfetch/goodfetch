//! Unit tests for `timeout.wait` resolution backing remote `page.body`
//! streaming (ADR 0024).

use std::time::Duration;

use goodfetch_protocol::settings::{SettingLimit, SettingsLayer, TIMEOUT_WAIT};
use serde_json::json;

use super::{default_wait_timeout, resolve_wait_timeout};

fn limit(key: &str, value: serde_json::Value) -> SettingLimit {
    SettingLimit {
        key: key.to_owned(),
        value,
        layer: SettingsLayer::Default,
        origin: None,
    }
}

#[test]
fn resolve_wait_timeout_falls_back_to_catalog_default_when_absent() {
    assert_eq!(resolve_wait_timeout(&[]), Some(default_wait_timeout()));
    assert_eq!(resolve_wait_timeout(&[]), Some(Duration::from_secs(30)));
    assert_eq!(
        resolve_wait_timeout(&[limit("timeout.navigation", json!(1500))]),
        Some(Duration::from_secs(30))
    );
}

#[test]
fn resolve_wait_timeout_uses_positive_milliseconds() {
    assert_eq!(
        resolve_wait_timeout(&[limit(TIMEOUT_WAIT.name, json!(250))]),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        resolve_wait_timeout(&[
            limit(TIMEOUT_WAIT.name, json!(5000)),
            limit(TIMEOUT_WAIT.name, json!(125)),
        ]),
        Some(Duration::from_millis(125))
    );
}

#[test]
fn resolve_wait_timeout_treats_null_or_zero_as_unbounded() {
    assert_eq!(
        resolve_wait_timeout(&[limit(TIMEOUT_WAIT.name, json!(null))]),
        None
    );
    assert_eq!(
        resolve_wait_timeout(&[limit(TIMEOUT_WAIT.name, json!(0))]),
        None
    );
}
