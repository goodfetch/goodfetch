use rstest::rstest;

use super::{Failure, PartyText, Refusal};

fn refusal(message: &str) -> Refusal {
    match Failure::refused_parts("Page.navigate", -32000, message) {
        Failure::Refused { refusal, .. } => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

#[rstest]
#[case::target_closed("Target closed", Refusal::TargetGone)]
#[case::session_gone("Session with given id not found", Refusal::TargetGone)]
#[case::no_target("No target with given id found", Refusal::TargetGone)]
#[case::not_attached_to_active_page("Not attached to an active page", Refusal::PageNotActive)]
#[case::invalid_url("Cannot navigate to invalid URL", Refusal::InvalidUrl)]
#[case::context_unknown("Cannot find context with specified id", Refusal::ContextGone)]
#[case::context_destroyed("Execution context was destroyed.", Refusal::ContextGone)]
#[case::context_navigated("Inspected target navigated or closed", Refusal::ContextGone)]
#[case::object_gone("Could not find object with given id", Refusal::ContextGone)]
#[case::frame_gone("No frame for given id found", Refusal::ContextGone)]
#[case::no_resource("No resource with given identifier found", Refusal::ResourceGone)]
#[case::no_data_for_resource(
    "No data found for resource with given identifier",
    Refusal::ResourceGone
)]
#[case::unknown("Something the table has never seen", Refusal::Unrecognized)]
#[case::method_wasnt_found(
    "'Browser.setGlobalPrivacyControl' wasn't found",
    Refusal::MethodUnsupported
)]
fn each_message_of_the_browser_becomes_its_refusal(
    #[case] message: &str,
    #[case] expected: Refusal,
) {
    assert_eq!(refusal(message), expected);
}

#[rstest]
#[case::method_not_found_code(
    -32601,
    "Method not found",
    Refusal::MethodUnsupported
)]
#[case::server_error_wasnt_found(
    -32000,
    "'Browser.setGlobalPrivacyControl' wasn't found",
    Refusal::MethodUnsupported
)]
fn method_unsupported_codes_classify_in_cdp_failure(
    #[case] code: i64,
    #[case] message: &str,
    #[case] expected: Refusal,
) {
    assert!(matches!(
        Failure::refused_parts("Browser.setGlobalPrivacyControl", code, message),
        Failure::Refused { refusal, .. } if refusal == expected
    ));
}

#[test]
fn an_error_with_no_message_is_unrecognized() {
    assert!(matches!(
        Failure::refused_parts("Target.createTarget", 0, ""),
        Failure::Refused {
            refusal: Refusal::Unrecognized,
            code: 0,
            ..
        }
    ));
}

/// The browser's own text, which may echo a value it was given, such as a
/// cookie in an answer that did not read, reaches no message a call raises
/// from it: each failure formats it redacted (ADR 0127).
#[rstest]
#[case::refused(Failure::refused_parts(
    "Network.getCookies",
    -32000,
    "bad cookie session=hunter2"
))]
#[case::unreadable(Failure::Unreadable {
    method: std::borrow::Cow::Borrowed("Network.getCookies"),
    message: PartyText::new(r#"invalid type: string "session=hunter2""#),
})]
fn a_failure_formats_the_browsers_own_text_redacted(#[case] failure: Failure) {
    let formatted = format!("{failure} {failure:?}");

    assert!(!formatted.contains("hunter2"), "{formatted}");
}
