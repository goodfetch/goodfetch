//! Unit tests for Run `Lifecycle` termination classification (ADR 0102).

use goodfetch_protocol::connection::{
    CONNECTION_OVERLOADED, ConnectionOverloadedDetails, EngineExitedDetails, OverloadedBound,
};
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ProtocolFailure};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::{RunOrigin, SettingInvalidDetails, SettingLimit, SettingsLayer};
use serde_json::{Map, json};

use super::{
    confirms_run_ended, confirms_run_ended_error, is_ended_lifecycle, is_non_terminal_ending_code,
    is_recording_ending_method, says_ended,
};
use crate::error::Error;

fn answered(code: &str) -> Error {
    Error::answered(ErrorObject {
        code: -32001,
        message: format!("engine error: {code}"),
        data: ErrorData {
            code: code.to_owned(),
            retryable: false,
            details: Map::new(),
        },
    })
}

#[test]
fn ending_methods_match_all_five_catalog_operations() {
    for method in [
        "run.finish",
        "run.stop",
        "run.abort",
        "run.report",
        "crawl.serve",
    ] {
        assert!(
            is_recording_ending_method(method),
            "{method} must settle recordings"
        );
    }
    for method in [
        "run.start",
        "run.progress",
        "run.checkpoint",
        "run.discard",
        "run.migrate",
        "page.goto",
        "recording.save_as",
    ] {
        assert!(
            !is_recording_ending_method(method),
            "{method} must not settle recordings directly"
        );
    }
}

#[test]
fn lifecycle_and_reply_classify_running_versus_terminal() {
    assert!(!is_ended_lifecycle(Lifecycle::Running));
    assert!(is_ended_lifecycle(Lifecycle::Finished));
    assert!(is_ended_lifecycle(Lifecycle::Stopped));
    assert!(is_ended_lifecycle(Lifecycle::Failed));

    assert!(!says_ended(&json!({ "lifecycle": "running" })));
    assert!(!says_ended(&json!({})));
    assert!(!says_ended(&json!({ "lifecycle": "unknown_future" })));
    assert!(says_ended(&json!({ "lifecycle": "finished" })));
    assert!(says_ended(&json!({ "lifecycle": "stopped" })));
    assert!(says_ended(&json!({ "lifecycle": "failed" })));

    assert!(!confirms_run_ended(&Ok(json!({ "lifecycle": "running" }))));
    assert!(confirms_run_ended(&Ok(json!({ "lifecycle": "finished" }))));
    assert!(confirms_run_ended(&Ok(json!({ "lifecycle": "stopped" }))));
    assert!(confirms_run_ended(&Ok(json!({ "lifecycle": "failed" }))));
}

#[test]
fn closed_non_terminal_engine_answered_codes_do_not_confirm_termination() {
    let invalid_params = ErrorCode::new(ProtocolFailure::InvalidParams.name()).unwrap();
    let non_terminal_codes = [
        ErrorCode::DEADLINE_EXCEEDED,
        ErrorCode::CALL_CANCELLED,
        ErrorCode::CONNECTION_LOST,
        ErrorCode::CLOSED,
        ErrorCode::ENGINE_EXITED,
        ErrorCode::CONNECTION_OVERLOADED,
        ErrorCode::TOO_MANY_CALLS,
        ErrorCode::RUN_IN_USE,
        ErrorCode::RUN_BUSY,
        ErrorCode::RUN_CONFLICT,
        ErrorCode::RUN_NOT_FOUND,
        ErrorCode::RUN_INTERRUPTED,
        ErrorCode::RUN_STATE_UNAVAILABLE,
        ErrorCode::RUN_MOVED,
        ErrorCode::TOKEN_NOT_AUTHORIZED,
        ErrorCode::SETTING_INVALID,
        ErrorCode::SETTING_NOT_APPLICABLE,
        invalid_params,
    ];
    assert_eq!(non_terminal_codes.len(), 18);

    for code in non_terminal_codes {
        assert!(
            is_non_terminal_ending_code(code),
            "{code} must be in the closed non-terminal set"
        );
        let error = answered(code.as_str());
        assert!(error.is_answer());
        assert!(
            !confirms_run_ended_error(&error),
            "engine-answered {code} must keep recording armed"
        );
        assert!(!confirms_run_ended(&Err(error)));
    }
}

#[test]
fn local_unanswered_errors_never_confirm_termination() {
    let limit = SettingLimit {
        key: "timeout.run".to_owned(),
        value: json!(5000),
        layer: SettingsLayer::Run,
        origin: Some(RunOrigin::Argument),
    };
    let local_errors = [
        Error::timed_out(),
        Error::queue_timed_out(limit.clone(), 5000),
        Error::relink_timed_out(limit, 5000),
        Error::closed(),
        Error::cancelled_by_close(),
        Error::cancelled_by_program(),
        Error::lost_call(),
        Error::connection_forked(),
        Error::engine_exited(&EngineExitedDetails::without_evidence()),
        Error::refused("run.finish", "bad params", "fix params"),
        Error::setting_invalid(
            "invalid setting".to_owned(),
            &SettingInvalidDetails {
                key: "timeout.run".to_owned(),
                layer: Some(SettingsLayer::Run),
                reason: "must be positive".to_owned(),
                limit: None,
                fix: None,
            },
        ),
        Error::refused_by_client(
            &CONNECTION_OVERLOADED,
            "too many pending calls",
            "wait",
            &ConnectionOverloadedDetails {
                bound: OverloadedBound::PendingCalls,
                value: 16,
            },
        ),
        Error::shape(serde_json::from_str::<serde_json::Value>("{").unwrap_err()),
    ];

    for error in local_errors {
        assert!(!error.is_answer(), "{error:?} must be local (!is_answer)");
        assert!(
            !confirms_run_ended_error(&error),
            "local error {} must keep recording armed",
            error.code()
        );
        assert!(!confirms_run_ended(&Err(error)));
    }
}

#[test]
fn run_ended_and_terminal_engine_failures_confirm_termination() {
    let run_ended_answered = answered(ErrorCode::RUN_ENDED.as_str());
    assert!(confirms_run_ended_error(&run_ended_answered));
    assert!(confirms_run_ended(&Err(run_ended_answered)));

    let run_ended_local = Error::of_sdk(
        &goodfetch_protocol::run::RUN_ENDED,
        "Run ended",
        "Start a new Run.",
        &json!({}),
    );
    assert!(!run_ended_local.is_answer());
    assert!(!confirms_run_ended_error(&run_ended_local));
    assert!(!confirms_run_ended(&Err(run_ended_local)));

    for code in [
        ErrorCode::LIMIT_REACHED.as_str(),
        ErrorCode::RESOURCES_EXHAUSTED.as_str(),
        ErrorCode::INTERNAL.as_str(),
        ErrorCode::BROWSER_LAUNCH_FAILED.as_str(),
        "future_terminal_engine_error",
    ] {
        let error = answered(code);
        assert!(error.is_answer());
        assert!(
            confirms_run_ended_error(&error),
            "engine-answered terminal failure {code} must confirm Run termination"
        );
        assert!(confirms_run_ended(&Err(error)));
    }
}
