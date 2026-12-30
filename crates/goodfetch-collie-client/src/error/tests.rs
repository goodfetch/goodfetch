use std::fmt;
use std::time::Duration;

use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::catalog::{ErrorGroup, Product};
use goodfetch_protocol::checkpoint::PathNotWritableDetails;
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::hook::HookFailedDetails;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
use goodfetch_protocol::model::{ModelUnavailableDetails, ModelUnavailableReason};
use goodfetch_protocol::page::BlockedDetails;
use goodfetch_protocol::page::ai_work::PageNavigatedDuringCallDetails;
use goodfetch_protocol::secrets::{SecretFailure, SecretUnavailableDetails};
use goodfetch_protocol::settings::{RunOrigin, SettingLimit, SettingsLayer};
use serde_json::{Map, Value, json};

use super::{BoxError, Error};

/// The code a handler's own error fails with (ADR 0079), which this crate
/// names by value, since only Foxhound's crates name its constants.
const HANDLER_FAILED: ErrorCode = ErrorCode::from_static("handler_failed");

/// The engine's answer `code`, in `group`'s class, with `details`.
fn answer(code: &str, group: ErrorGroup, details: &Value) -> Error {
    let Value::Object(details) = details.clone() else {
        panic!("details are an object");
    };
    Error::answered(ErrorObject {
        code: group.json_rpc_class(),
        message: format!("failed with {code}"),
        data: ErrorData {
            code: code.to_owned(),
            retryable: true,
            details,
        },
    })
}

fn hook_failed_details() -> Value {
    json!({
        "stage": "before_request",
        "hook": "sign",
        "label": null,
        "exception_type": "BoxError",
        "exception_message": "bad key",
        "exception_stack": "",
        "wrapped_code": null,
        "operation": "crawl.run",
        "fix": "Fix the Hook.",
    })
}

/// A program's own handler, which `?` turns any error into a box in.
fn parse_count(text: &str) -> Result<u32, BoxError> {
    Ok(text.parse::<u32>()?)
}

/// A program's own error whose cause is `source`.
#[derive(Debug)]
struct Wrapping(Error);

impl fmt::Display for Wrapping {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("could not sign")
    }
}

impl std::error::Error for Wrapping {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Covers: `story:11-30`, `story:11-36`, `story:11-187`, `error:hook_failed`
#[test]
fn an_answer_keeps_its_code_group_flag_and_fields_and_reads_its_details_by_type() {
    let error = answer("hook_failed", ErrorGroup::Program, &hook_failed_details());

    assert_eq!(error.code(), ErrorCode::HOOK_FAILED);
    assert_eq!(error.group(), ErrorGroup::Program);
    assert!(error.retryable());
    assert_eq!(error.to_string(), "failed with hook_failed");
    assert_eq!(error.operation(), Some("crawl.run"));
    assert_eq!(error.fix(), Some("Fix the Hook."));
    let details: HookFailedDetails = error.details().unwrap();
    assert_eq!(details.hook, "sign");
    assert_eq!(error.details::<PathNotWritableDetails>(), None);
}

/// Covers: `story:11-36`, `block-cause:decoy`
#[test]
fn a_blocked_answer_with_foxhounds_decoy_cause_reads_it_as_unknown() {
    let error = answer(
        "blocked",
        ErrorGroup::Page,
        &json!({
            "cause": "decoy",
            "url": "https://example.com/trap",
            "status": null,
            "retry_after": null,
        }),
    );

    let details: BlockedDetails = error.details().unwrap();
    let BlockCause::Unknown(cause) = details.cause else {
        panic!("{:?} is a cause Collie knows", details.cause);
    };
    assert_eq!(cause.as_str(), "decoy");
}

/// ADRs 0080 and 0101: how long a Model provider asks to wait reads as a
/// `Duration`, never a point in time, and as none when it asks for no wait.
///
/// Covers: `error:model_unavailable`
#[test]
fn a_model_unavailable_answer_reads_its_retry_after_as_a_duration() {
    let waiting = answer(
        "model_unavailable",
        ErrorGroup::Unavailable,
        &json!({ "reason": "rate_limited", "retry_after": 1500 }),
    );
    let not_waiting = answer(
        "model_unavailable",
        ErrorGroup::Unavailable,
        &json!({ "reason": "unreachable", "retry_after": null }),
    );

    assert_eq!(waiting.code(), ErrorCode::MODEL_UNAVAILABLE);
    assert_eq!(
        [waiting, not_waiting].map(|error| error
            .details::<ModelUnavailableDetails>()
            .map(|details| (details.reason, details.retry_after))),
        [
            Some((
                ModelUnavailableReason::RateLimited,
                Some(Duration::from_millis(1500))
            )),
            Some((ModelUnavailableReason::Unreachable, None)),
        ]
    );
}

/// Covers: `story:11-36`, `error:page_navigated_during_call`
#[test]
fn a_navigation_during_an_ai_verb_reads_both_documents_by_type() {
    let error = answer(
        "page_navigated_during_call",
        ErrorGroup::Page,
        &json!({
            "url": "https://travel.test/books",
            "navigated_to": "https://travel.test/books/1",
            "fix": "Await the Collie call before your driver acts on the page.",
        }),
    );

    assert_eq!(error.code(), ErrorCode::PAGE_NAVIGATED_DURING_CALL);
    assert_eq!(
        error.details::<PageNavigatedDuringCallDetails>(),
        Some(PageNavigatedDuringCallDetails {
            url: "https://travel.test/books".to_owned(),
            navigated_to: "https://travel.test/books/1".to_owned(),
        })
    );
}

/// Covers: `story:11-36`, `error:secret_unavailable`
#[test]
fn a_secret_provider_that_made_no_code_reads_as_no_code() {
    let error = answer(
        "secret_unavailable",
        ErrorGroup::Unavailable,
        &json!({
            "placeholder": "shop_totp",
            "reference": "bw:shop/totp",
            "provider": "bw",
            "failure": "no_code",
            "fix": "Check the seed in the vault.",
        }),
    );

    let details: SecretUnavailableDetails = error.details().unwrap();
    assert_eq!(details.failure, SecretFailure::NoCode);
}

/// Covers: `story:11-36`, `story:11-187`
#[test]
fn a_code_this_program_does_not_know_stays_a_value_of_its_group() {
    let error = answer("brand_new", ErrorGroup::Unavailable, &json!({}));

    assert_eq!(error.code().as_str(), "brand_new");
    assert_eq!(error.group(), ErrorGroup::Unavailable);
}

#[rstest::rstest]
#[case::method_not_found(-32601, "parse_error", ErrorGroup::Program)]
#[case::invalid_params(-32602, "future_failure", ErrorGroup::Program)]
#[case::parse_error(-32700, "invalid_params", ErrorGroup::Internal)]
#[case::invalid_request(-32600, "method_not_found", ErrorGroup::Internal)]
#[case::internal_error(-32603, "invalid_params", ErrorGroup::Internal)]
#[case::unknown_server_class(-32099, "invalid_params", ErrorGroup::Internal)]
#[case::unknown_number_and_name(-32999, "future_failure", ErrorGroup::Internal)]
#[case::program(-32001, "call_cancelled", ErrorGroup::Program)]
#[case::refused(-32002, "future_failure", ErrorGroup::Refused)]
#[case::page(-32003, "future_failure", ErrorGroup::Page)]
#[case::model(-32004, "future_failure", ErrorGroup::Model)]
#[case::deadline(-32005, "future_failure", ErrorGroup::DeadlineExceeded)]
#[case::unavailable(-32006, "invalid_params", ErrorGroup::Unavailable)]
#[case::internal(-32007, "future_failure", ErrorGroup::Internal)]
fn an_answer_uses_the_numeric_class_and_keeps_the_received_code(
    #[case] class: i32,
    #[case] code: &str,
    #[case] expected: ErrorGroup,
) {
    let error = Error::answered(ErrorObject {
        code: class,
        message: "failed".to_owned(),
        data: ErrorData {
            code: code.to_owned(),
            retryable: false,
            details: Map::new(),
        },
    });

    assert_eq!(error.group(), expected);
    assert_eq!(error.code().as_str(), code);
    assert!(!error.retryable());
}

/// A program written for Collie that meets a Foxhound engine (ADRs 0079
/// and 0095): each Error code only Foxhound carries reaches it as a value
/// of the code's group, with the code and retryable flag the engine sent.
/// Covers: `story:11-1143`
#[test]
fn each_code_only_foxhound_carries_reaches_a_collie_program_as_its_groups_value() {
    let foxhounds: Vec<_> = MODULES
        .into_iter()
        .filter(|entries| Product::of_module(entries.defined_in) == Product::Foxhound)
        .flat_map(|entries| entries.error_codes)
        .collect();

    let read: Vec<_> = foxhounds
        .iter()
        .map(|definition| {
            let error = Error::answered(ErrorObject {
                code: definition.group.json_rpc_class(),
                message: format!("failed with {}", definition.name),
                data: ErrorData {
                    code: definition.name.to_owned(),
                    retryable: definition.retryable,
                    details: Map::new(),
                },
            });
            (
                error.code().as_str().to_owned(),
                error.group(),
                error.retryable(),
            )
        })
        .collect();

    assert!(
        !foxhounds.is_empty(),
        "Foxhound's catalog has its own codes"
    );
    let sent: Vec<_> = foxhounds
        .iter()
        .map(|definition| {
            (
                definition.name.to_owned(),
                definition.group,
                definition.retryable,
            )
        })
        .collect();
    assert_eq!(read, sent);
}

/// Covers: `story:11-36`, `error:handler_failed`
#[test]
fn a_programs_own_error_fails_with_the_places_code_and_its_source_chain() {
    let own = parse_count("ten").unwrap_err();
    let error = Error::of_program(own, HANDLER_FAILED);

    assert_eq!(error.code(), HANDLER_FAILED);
    assert_eq!(error.group(), ErrorGroup::Program);
    let mut data = Map::new();
    data.insert("exception_type".to_owned(), "BoxError".into());
    data.insert(
        "exception_message".to_owned(),
        "invalid digit found in string".into(),
    );
    data.insert("exception_stack".to_owned(), "".into());
    assert_eq!(error.to_object().data.details, data);
    assert!(std::error::Error::source(&error).is_some());
}

/// Covers: `story:11-36`, `error:handler_failed`
#[test]
fn an_error_that_wraps_the_sdks_own_is_the_programs_own() {
    let wrapping: BoxError = Box::new(Wrapping(answer(
        "hook_failed",
        ErrorGroup::Program,
        &hook_failed_details(),
    )));

    let error = Error::of_program(wrapping, HANDLER_FAILED);

    assert_eq!(error.code(), HANDLER_FAILED);
    assert_eq!(
        error.to_object().data.details["exception_message"],
        "could not sign: failed with hook_failed"
    );
}

/// Covers: `error:hook_failed`
#[test]
fn a_box_holding_the_sdks_own_error_keeps_its_code_and_flag() {
    let sdk: BoxError = answer("hook_failed", ErrorGroup::Program, &hook_failed_details()).into();

    let error = Error::of_program(sdk, HANDLER_FAILED);

    assert_eq!(error.code(), ErrorCode::HOOK_FAILED);
    assert!(error.retryable());
    assert_eq!(error.to_object().data.code, "hook_failed");
}

/// Covers: `story:11-30`
#[test]
fn an_answers_limit_names_the_setting_its_value_layer_and_origin() {
    let error = answer(
        "setting_invalid",
        ErrorGroup::Program,
        &json!({
            "limit": { "key": "timeout", "value": 0, "layer": "run", "origin": "argument" },
        }),
    );

    assert_eq!(
        error.limit(),
        Some(SettingLimit {
            key: "timeout".to_owned(),
            value: json!(0),
            layer: SettingsLayer::Run,
            origin: Some(RunOrigin::Argument),
        })
    );
}

#[test]
fn session_persistence_failed_decodes_as_non_retryable_unavailable_with_typed_details() {
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::session::{
        SESSION_NOT_SAVABLE, SESSION_PERSISTENCE_FAILED, SessionPersistenceFailedDetails,
        SessionPersistenceStage,
    };

    let expected = SessionPersistenceFailedDetails {
        session_id: SessionId("run-1/session-1".to_owned()),
        operation: "page.mouse.click".to_owned(),
        stage: SessionPersistenceStage::Encryption,
        input_dispatched: true,
        recovery_confirmed: false,
        saved_identity_retained: Some("acct-main".to_owned()),
        fix: "Do not repeat `page.mouse.click`; verify the outcome at the site.".to_owned(),
    };
    let details = serde_json::to_value(&expected)
        .unwrap()
        .as_object()
        .cloned()
        .unwrap();
    let error = Error::answered(ErrorObject {
        code: SESSION_PERSISTENCE_FAILED.group.json_rpc_class(),
        message: "Session state persistence failed after `page.mouse.click`.".to_owned(),
        data: ErrorData {
            code: SESSION_PERSISTENCE_FAILED.name.to_owned(),
            retryable: SESSION_PERSISTENCE_FAILED.retryable,
            details,
        },
    });

    assert_eq!(error.code(), ErrorCode::SESSION_PERSISTENCE_FAILED);
    assert_eq!(error.group(), ErrorGroup::Unavailable);
    assert!(!error.retryable());
    assert_eq!(
        error.details::<SessionPersistenceFailedDetails>(),
        Some(expected)
    );

    let refusal = Error::answered(ErrorObject {
        code: SESSION_NOT_SAVABLE.group.json_rpc_class(),
        message: "Borrowed browser cannot be saved directly.".to_owned(),
        data: ErrorData {
            code: SESSION_NOT_SAVABLE.name.to_owned(),
            retryable: SESSION_NOT_SAVABLE.retryable,
            details: serde_json::to_value(json!({
                "source": "cdp_url",
                "alternative": "state_file",
            }))
            .unwrap()
            .as_object()
            .cloned()
            .unwrap(),
        },
    });
    assert_eq!(refusal.code(), ErrorCode::SESSION_NOT_SAVABLE);
    assert_eq!(refusal.group(), ErrorGroup::Program);
    assert!(!refusal.retryable());
}

#[test]
fn body_unavailable_from_forwards_correlation_metadata_and_source() {
    let source = answer(
        "body_not_found",
        ErrorGroup::Unavailable,
        &json!({
            "operation": "page.body",
            "call_id": "call-42",
            "run_id": "run-7",
            "fix": "Fetch the response body before the Run cleans up its spool.",
        }),
    );

    let normalized = Error::body_unavailable_from(source);

    assert_eq!(normalized.code(), ErrorCode::BODY_UNAVAILABLE);
    assert_eq!(normalized.operation(), Some("page.body"));
    assert_eq!(normalized.call_id(), Some("call-42"));
    assert_eq!(normalized.run_id(), Some("run-7"));
    assert_eq!(
        normalized.fix(),
        Some("Fetch the response body before the Run cleans up its spool.")
    );
    let inner = std::error::Error::source(&normalized)
        .and_then(|err| err.downcast_ref::<Error>())
        .expect("original error kept as source");
    assert_eq!(inner.code(), ErrorCode::BODY_NOT_FOUND);
}
