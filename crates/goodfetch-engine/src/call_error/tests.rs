use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, Form, WaitedFor};
use goodfetch_protocol::settings::{
    SETTING_INVALID, SettingInvalidDetails, SettingLimit, SettingsLayer,
};
use serde_json::json;

use super::{CallError, named};

/// A failure that marks a setting reads canonically to every reader but
/// its Connection, a log and a command of the executable included, and in
/// its Connection's form on the wire, the head of its call and a text of
/// its details included; its structured fields stay canonical.
#[test]
fn a_marked_failure_reads_canonically_but_on_its_connection() {
    let setting = named::setting("timeout.first_byte");
    let error = CallError::new(
        &SETTING_INVALID,
        format!("`{setting}` is 0"),
        &SettingInvalidDetails {
            key: "timeout.first_byte".to_owned(),
            layer: Some(SettingsLayer::Run),
            reason: "0 ends the call at once".to_owned(),
            limit: None,
            fix: Some(format!("raise `{setting}`")),
        },
    )
    .in_call("page.wait_for_url", Form::Typescript);

    let on_wire = error.to_error_object_in(Form::Typescript);

    assert_eq!(
        (
            error.to_string(),
            error.details().map(|details| details["fix"].clone()),
        ),
        (
            "setting_invalid: page.waitForURL: `timeout.first_byte` is 0".to_owned(),
            Some(json!("raise `timeout.first_byte`")),
        )
    );
    assert_eq!(
        (
            on_wire.message.as_str(),
            &on_wire.data.details["fix"],
            &on_wire.data.details["key"],
            &on_wire.data.details["operation"],
        ),
        (
            "page.waitForURL: `timeout.firstByte` is 0",
            &json!("raise `timeout.firstByte`"),
            &json!("timeout.first_byte"),
            &json!("page.wait_for_url"),
        )
    );
}

/// A catalog error marked non-retryable carries `retryable: false` on the wire
/// and keeps it when reconstructed via `CallError::from_wire`, even when its
/// catalog definition defaults to `retryable: true` (#4783).
#[test]
fn non_retryable_overrides_catalog_default_and_survives_from_wire_round_trip() {
    let error = CallError::new(
        &DEADLINE_EXCEEDED,
        "input may already have reached the site",
        &DeadlineExceededDetails {
            limit: SettingLimit {
                key: "timeout.action".to_owned(),
                value: json!(1_000),
                layer: SettingsLayer::Run,
                origin: None,
            },
            elapsed: 1_000,
            waited_for: WaitedFor::TARGET_RECEIVES_EVENTS,
            ended_by: None,
            observed: Some("release intercepted after delivered press".to_owned()),
        },
    );
    assert!(error.retryable());

    let uncertain = error.non_retryable();
    assert!(!uncertain.retryable());
    let wire = uncertain.to_error_object();
    assert_eq!(wire.data.code, "deadline_exceeded");
    assert!(!wire.data.retryable);
    assert_eq!(
        wire.data.details.get("observed"),
        Some(&json!("release intercepted after delivered press"))
    );
    assert!(
        !uncertain
            .to_error_object_in(Form::Typescript)
            .data
            .retryable
    );

    let round_tripped = CallError::from_wire(wire);
    assert_eq!(round_tripped.code(), "deadline_exceeded");
    assert!(!round_tripped.retryable());
    assert_eq!(
        round_tripped.details().and_then(|d| d.get("observed")),
        Some(&json!("release intercepted after delivered press"))
    );
}
