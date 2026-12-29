use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{BrowserStop, Stop};
use goodfetch_protocol::browser_cache::ARTIFACT_UNAVAILABLE_OFFLINE;
use goodfetch_protocol::catalog::ErrorCodeDefinition;
use goodfetch_protocol::connection::{CALL_CANCELLED, CLOSED};
use goodfetch_protocol::egress::EGRESS_REFUSED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::run_handler::AttemptEnd;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    BLOCKED, CHALLENGE_UNSOLVED, NAVIGATION_FAILED, SITE_PREFERENCES_REFUSED,
};
use goodfetch_protocol::run::{RECORDING_INVALID, RESPONSE_NOT_RECORDED};
use serde_json::{Value, json};

use super::single_browser_error_end;

#[rstest::rstest]
#[case::rate_limit(CallError::new(&BLOCKED, "rate limited", &json!({ "cause": "rate_limit" })), Ok(AttemptEnd::Blocked { cause: BlockCause::RateLimit }))]
#[case::missing_cause(CallError::new(&BLOCKED, "challenge", &json!({})), Ok(AttemptEnd::Blocked { cause: BlockCause::Challenge }))]
#[case::protocol(
    CallError::protocol(ProtocolFailure::InvalidParams, "bad input"),
    Err(ProtocolFailure::InvalidParams.name())
)]
fn classify_browser_open_error_maps_attempt_outcomes_and_propagates_setup_errors(
    #[case] error: CallError,
    #[case] expected: Result<AttemptEnd, &'static str>,
) {
    let result =
        single_browser_error_end(&BrowserStop::default(), error).map_err(|error| error.code());
    assert_eq!(result, expected);
}

#[rstest::rstest]
#[case::egress(&EGRESS_REFUSED, json!({ "host": "x" }), SkipReason::DomainPolicy)]
#[case::robots(&SITE_PREFERENCES_REFUSED, json!({ "by": "robots_txt" }), SkipReason::RobotsTxt)]
#[case::signals(&SITE_PREFERENCES_REFUSED, json!({ "by": "content_signal" }), SkipReason::UseSignals)]
fn browser_refusal_skips_with_the_original_message(
    #[case] code: &'static ErrorCodeDefinition,
    #[case] details: Value,
    #[case] reason: SkipReason,
) {
    let error = CallError::new(code, "blocked by site", &details);
    let ended = single_browser_error_end(&BrowserStop::default(), error).unwrap();
    assert_eq!(
        ended,
        AttemptEnd::Skipped {
            reason,
            message: Some("blocked by site".to_owned())
        }
    );
}

#[rstest::rstest]
#[case::missing_recording(&RESPONSE_NOT_RECORDED)]
#[case::offline(&ARTIFACT_UNAVAILABLE_OFFLINE)]
#[case::invalid_recording(&RECORDING_INVALID)]
#[case::cancelled(&CALL_CANCELLED)]
#[case::closed(&CLOSED)]
fn setup_and_cancellation_errors_keep_their_rpc_details(
    #[case] code: &'static ErrorCodeDefinition,
) {
    let error = CallError::new(code, "setup failed", &json!({ "path": "a.warc" }));
    let returned = single_browser_error_end(&BrowserStop::default(), error).unwrap_err();
    assert_eq!(returned.code(), code.name);
    assert_eq!(returned.details().unwrap()["path"], "a.warc");
}

#[test]
fn a_navigation_failure_preserves_its_attempt_error() {
    let nav = CallError::new(
        &NAVIGATION_FAILED,
        "tls handshake failed",
        &json!({ "url": "https://example.test/" }),
    )
    .non_retryable();
    let ended = single_browser_error_end(&BrowserStop::default(), nav).unwrap();
    let AttemptEnd::Failed { error } = ended else {
        panic!("expected a failed attempt");
    };
    assert_eq!(error.code, NAVIGATION_FAILED.name);
    assert_eq!(error.message, "tls handshake failed");
    assert_eq!(error.details["url"], "https://example.test/");
    assert!(!error.retryable);
}

#[test]
fn a_recorded_browser_stop_wins_over_a_later_error() {
    let recorded = BrowserStop::default();
    recorded.record(Stop::NotModified {
        headers: Vec::new(),
    });
    let later = CallError::protocol(ProtocolFailure::InvalidParams, "ignored");

    let ended = single_browser_error_end(&recorded, later).unwrap();

    assert_eq!(ended, AttemptEnd::Returned);
}

#[rstest::rstest]
#[case::captcha(json!({ "block_cause": "captcha" }), "captcha")]
#[case::missing(json!({}), "challenge")]
#[case::malformed(json!({ "block_cause": 1 }), "challenge")]
#[case::newer_engine(json!({ "block_cause": "future_cause" }), "future_cause")]
fn classify_browser_open_error_maps_challenge_unsolved_to_blocked(
    #[case] details: Value,
    #[case] expected: &str,
) {
    let error = CallError::new(&CHALLENGE_UNSOLVED, "challenge unsolved", &details);
    let ended = single_browser_error_end(&BrowserStop::default(), error).unwrap();
    let AttemptEnd::Blocked { cause } = ended else {
        panic!("expected a blocked attempt");
    };
    assert_eq!(cause.as_str(), expected);
}
