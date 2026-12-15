//! ADR 0069's exit-code table, in process (Quick suite): each Error code
//! with a row of its own exits with it, every other one with its group's,
//! the table maps every Error code the catalog declares, and its rows are
//! ADR 0069's, one for each exit code.
//!
//! Covers: story:11-205, story:11-206

use goodfetch_protocol::point_in_time;

use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::cli::{REFUSED_AT_HELLO, exit_code_table};
use goodfetch_protocol::entries::MODULES;
use goodfetch_protocol::run::{
    Completeness, EndingError, Lifecycle, RunId, RunReport, RunUsage, Verdict,
};
use rstest::rstest;

use super::{DAEMON_REFUSED, of_ending, of_error, of_report};

#[rstest]
#[case::call_cancelled("call_cancelled", ErrorGroup::Unavailable, 8)]
#[case::engine_output_invalid("engine_output_invalid", ErrorGroup::Internal, 1)]
#[case::engine_panicked("engine_panicked", ErrorGroup::Internal, 1)]
#[case::a_code_no_entry_declares("made_up_code", ErrorGroup::Page, 5)]
#[case::a_model_code_no_entry_declares("made_up_code", ErrorGroup::Model, 6)]
fn a_code_exits_with_its_own_row_else_its_groups(
    #[case] code: &str,
    #[case] group: ErrorGroup,
    #[case] exit: u8,
) {
    assert_eq!(of_error(code, group), exit);
}

/// ADR 0079 assigns the group by number even when the name suggests another group.
#[rstest]
#[case::method_not_found(-32601, "parse_error", ErrorGroup::Program, 3)]
#[case::invalid_params(-32602, "future_failure", ErrorGroup::Program, 3)]
#[case::parse_error(-32700, "invalid_params", ErrorGroup::Internal, 1)]
#[case::invalid_request(-32600, "method_not_found", ErrorGroup::Internal, 1)]
#[case::internal_error(-32603, "invalid_params", ErrorGroup::Internal, 1)]
#[case::unknown_server_class(-32099, "invalid_params", ErrorGroup::Internal, 1)]
#[case::unknown_number_and_name(-32999, "future_failure", ErrorGroup::Internal, 1)]
#[case::program(-32001, "call_cancelled", ErrorGroup::Program, 3)]
#[case::refused(-32002, "future_failure", ErrorGroup::Refused, 4)]
#[case::page(-32003, "future_failure", ErrorGroup::Page, 5)]
#[case::model(-32004, "future_failure", ErrorGroup::Model, 6)]
#[case::deadline(-32005, "future_failure", ErrorGroup::DeadlineExceeded, 7)]
#[case::unavailable(-32006, "invalid_params", ErrorGroup::Unavailable, 8)]
#[case::internal(-32007, "future_failure", ErrorGroup::Internal, 1)]
#[case::dedicated_exit(-32003, "protocol_version_unsupported", ErrorGroup::Page, 11)]
fn command_failure_uses_the_numeric_class(
    #[case] class: i32,
    #[case] code: &str,
    #[case] group: ErrorGroup,
    #[case] exit: u8,
) {
    let wire = super::unknown(
        code.to_owned(),
        class,
        "failed".to_owned(),
        serde_json::Map::new(),
    );
    let failure = super::super::output::command_failed(wire, Some("run.finish")).error;

    assert_eq!(failure.code, code);
    assert_eq!(failure.group, group);
    assert_eq!(of_error(&failure.code, failure.group), exit);
}

#[rstest]
#[case::same_operation(Some("run.finish"), "run.finish")]
#[case::nested_failure(Some("run.report"), "run.finish")]
#[case::before_call(None, "run.finish")]
fn command_json_keeps_one_authoritative_group_beside_error_details(
    #[case] called: Option<&str>,
    #[case] reported: &str,
) {
    use serde_json::json;

    let mut wire: goodfetch_protocol::jsonrpc::ErrorObject = serde_json::from_value(json!({
        "code": -32006,
        "message": "failed",
        "data": {
            "code": "future_failure", "retryable": true, "group": "page", "fix": "retry",
            "operation": reported, "message": "inner", "cause": {"message": "nested"}
        }
    }))
    .unwrap();
    // A Run report's details can also supply keys the wire decoder would consume.
    wire.data.details.insert("code".to_owned(), json!("other"));
    wire.data
        .details
        .insert("retryable".to_owned(), json!(false));
    let failure = super::super::output::command_failed(wire, called);
    let bytes = serde_json::to_vec(&failure).unwrap();
    let parsed: goodfetch_protocol::cli::CommandFailed = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(parsed.error.group, ErrorGroup::Unavailable);
    assert_eq!(parsed.error.code, "future_failure");
    assert!(parsed.error.retryable);
    assert_eq!(parsed.error.operation.as_deref(), called);
    assert_eq!(parsed.error.message, "failed");
    assert_eq!(parsed.error.details["cause"]["message"], "nested");
    assert_eq!(parsed.error.details["fix"], "retry");
}

#[test]
fn person_required_is_a_refusal_that_is_not_retryable() {
    let declared = MODULES
        .iter()
        .flat_map(|entries| entries.error_codes)
        .find(|definition| definition.name == "person_required")
        .map(|definition| (definition.group, definition.retryable));

    assert_eq!(declared, Some((ErrorGroup::Refused, false)));
}

#[test]
fn the_table_maps_every_error_code_the_catalog_declares() {
    let table: Vec<u8> = exit_code_table().iter().map(|row| row.code).collect();

    let unmapped: Vec<(&str, u8)> = MODULES
        .iter()
        .flat_map(|entries| entries.error_codes)
        .map(|definition| (definition.name, of_error(definition.name, definition.group)))
        .filter(|(_, exit)| !table.contains(exit))
        .collect();

    assert_eq!(unmapped, []);
}

#[test]
fn the_table_has_the_rows_adr_0069_gives() {
    let rows: Vec<(u8, &str)> = exit_code_table()
        .iter()
        .map(|row| (row.code, row.name))
        .collect();

    assert_eq!(
        rows,
        [
            (0, "success"),
            (1, "internal"),
            (2, "usage"),
            (3, "program"),
            (4, "refused"),
            (5, "page"),
            (6, "model"),
            (7, "deadline_exceeded"),
            (8, "unavailable"),
            (10, "not_in_product"),
            (11, "protocol_version_unsupported"),
            (12, "browser_host_outdated"),
            (13, "path_not_writable"),
            (14, "file_write_failed"),
            (15, "resources_exhausted"),
            (16, "limit_reached"),
            (20, "run_stopped"),
            (21, "verdict_not_verified"),
            (22, "audit_log_not_intact"),
            (130, "interrupted"),
            (143, "terminated"),
        ]
    );
}

fn report(lifecycle: Lifecycle, verdict: Verdict) -> RunReport {
    RunReport {
        run_id: RunId::parse("first").unwrap(),
        lifecycle,
        stop_reason: None,
        verdict,
        verdict_reasons: Vec::new(),
        completeness: Completeness::Complete,
        completeness_reasons: Vec::new(),
        started_at: point_in_time::from_rfc3339("2026-10-22T06:00:00Z").unwrap(),
        ended_at: point_in_time::from_rfc3339("2026-10-22T06:00:01Z").unwrap(),
        usage: RunUsage::default(),
        weakened: Vec::new(),
        plan: None,
        policy_version: None,
        settings: None,
        plugins: None,
        warnings: Vec::new(),
        recording: None,
        clean_up_rules: None,
        cache_mode: None,
        checkpoint: None,
        nothing_done: None,
        uncertain_effects: None,
        error: None,
        redone: None,
        kind_parts: serde_json::Map::new(),
    }
}

/// The refusal of `hello` by Product or version that cannot hand over
/// exits `11` whatever its code, and the published table says so on that
/// row (ADR 0069).
#[test]
fn the_published_table_names_the_exit_11_exception() {
    let row = exit_code_table()
        .into_iter()
        .find(|row| row.code == DAEMON_REFUSED)
        .map(|row| row.description);

    assert_eq!(row, Some(REFUSED_AT_HELLO));
}

/// A Run that ended with an `error` exits by that error's row, as a call
/// that ends it fails with it; one that ended `failed` without one exits
/// with the `internal` row, never success (611-2).
#[rstest]
#[case::failed_with_its_error(Lifecycle::Failed, Some("file_write_failed"), 14)]
#[case::failed_with_a_program_error(Lifecycle::Failed, Some("run_not_found"), 3)]
#[case::failed_without_one(Lifecycle::Failed, None, 1)]
#[case::stopped_with_an_error(Lifecycle::Stopped, Some("limit_reached"), 16)]
fn a_run_report_with_an_error_exits_by_its_row(
    #[case] lifecycle: Lifecycle,
    #[case] code: Option<&str>,
    #[case] exit: u8,
) {
    let mut ended = report(lifecycle, Verdict::Verified);
    ended.error = code.map(|code| EndingError {
        code: code.to_owned(),
        message: "The Run ended on it.".to_owned(),
        details: serde_json::Map::new(),
    });

    assert_eq!(of_report(&ended, false), exit);
}

/// The failure an ending error raises keeps its Error code, with the
/// code's group and retryability, and one this executable does not know
/// is internal (611-2).
#[rstest]
#[case::known("file_write_failed", ErrorGroup::Unavailable, false)]
#[case::unknown("made_up_code", ErrorGroup::Internal, false)]
fn an_ending_error_fails_with_its_code(
    #[case] code: &str,
    #[case] group: ErrorGroup,
    #[case] retryable: bool,
) {
    let failure = of_ending(&EndingError {
        code: code.to_owned(),
        message: "The Run ended on it.".to_owned(),
        details: serde_json::Map::new(),
    });

    assert_eq!(
        (
            failure.data.code.as_str(),
            failure.group(),
            failure.data.retryable
        ),
        (code, group, retryable)
    );
}

#[rstest]
#[case::finished_and_verified(Lifecycle::Finished, Verdict::Verified, false, 0)]
#[case::finished_and_rejected(Lifecycle::Finished, Verdict::Rejected, false, 0)]
#[case::stopped(Lifecycle::Stopped, Verdict::Verified, false, 20)]
#[case::finished_and_verified_when_required(Lifecycle::Finished, Verdict::Verified, true, 0)]
#[case::rejected_when_required(Lifecycle::Finished, Verdict::Rejected, true, 21)]
#[case::to_review_when_required(Lifecycle::Finished, Verdict::NeedsReview, true, 21)]
#[case::stopped_to_review_when_required(Lifecycle::Stopped, Verdict::NeedsReview, true, 20)]
fn a_run_report_exits_by_how_its_run_ended(
    #[case] lifecycle: Lifecycle,
    #[case] verdict: Verdict,
    #[case] require_verified: bool,
    #[case] exit: u8,
) {
    assert_eq!(
        of_report(&report(lifecycle, verdict), require_verified),
        exit
    );
}

/// `session_persistence_failed` projects on the CLI as a non-retryable
/// `unavailable` failure preserving post-input delivery evidence, distinct
/// from pre-input refusals (`session_not_savable`, `domain_not_allowed`,
/// `secret_input_refused`; Spec #4748 / #4785).
#[test]
fn session_persistence_failed_projects_non_retryable_distinct_from_pre_input_refusals() {
    use goodfetch_engine::CallError;
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::session::{
        DOMAIN_NOT_ALLOWED, SESSION_NOT_SAVABLE, SESSION_PERSISTENCE_FAILED,
        SessionPersistenceFailedDetails, SessionPersistenceStage,
    };
    use goodfetch_protocol::secrets::SECRET_INPUT_REFUSED;

    let details = SessionPersistenceFailedDetails {
        session_id: SessionId("run-1/session-1".to_owned()),
        operation: "page.mouse.click".to_owned(),
        stage: SessionPersistenceStage::Storage,
        input_dispatched: true,
        recovery_confirmed: false,
        saved_identity_retained: Some("acct-main".to_owned()),
        fix: "Do not automatically repeat `page.mouse.click`; verify the outcome at the site."
            .to_owned(),
    };
    let wire = CallError::new(
        &SESSION_PERSISTENCE_FAILED,
        "Session state persistence failed after `page.mouse.click`.",
        &details,
    )
    .to_error_object();

    assert_eq!(
        of_error(&wire.data.code, wire.group()),
        ErrorGroup::Unavailable.exit_code()
    );
    let projected = super::super::output::command_failed(wire, Some("page.mouse.click"));
    assert_eq!(projected.error.code, "session_persistence_failed");
    assert_eq!(projected.error.group, ErrorGroup::Unavailable);
    assert!(!projected.error.retryable);
    assert_eq!(projected.error.details["stage"], "storage");
    assert_eq!(projected.error.details["input_dispatched"], true);
    assert_eq!(projected.error.details["recovery_confirmed"], false);
    assert_eq!(
        projected.error.details["saved_identity_retained"],
        "acct-main"
    );

    // Pre-input refusals stay under their distinct groups and exit codes.
    assert_eq!(
        (
            SESSION_NOT_SAVABLE.group,
            SESSION_NOT_SAVABLE.retryable,
            of_error(SESSION_NOT_SAVABLE.name, SESSION_NOT_SAVABLE.group)
        ),
        (ErrorGroup::Program, false, ErrorGroup::Program.exit_code())
    );
    assert_eq!(
        (
            DOMAIN_NOT_ALLOWED.group,
            DOMAIN_NOT_ALLOWED.retryable,
            of_error(DOMAIN_NOT_ALLOWED.name, DOMAIN_NOT_ALLOWED.group)
        ),
        (ErrorGroup::Refused, false, ErrorGroup::Refused.exit_code())
    );
    assert_eq!(
        (
            SECRET_INPUT_REFUSED.group,
            SECRET_INPUT_REFUSED.retryable,
            of_error(SECRET_INPUT_REFUSED.name, SECRET_INPUT_REFUSED.group)
        ),
        (ErrorGroup::Refused, false, ErrorGroup::Refused.exit_code())
    );
}
