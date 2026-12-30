//! An attempt's failure is classed where it enters the crawl: a fetch's
//! by what its transport met, an error object's by its code and details,
//! read once.

use std::time::{Duration, UNIX_EPOCH};

use goodfetch_engine::CallError;
use goodfetch_fetch_tier::{CallFailure, FetchFailure, TransportFailure};
use goodfetch_frontier::Url;
use goodfetch_protocol::connection::DEADLINE_EXCEEDED;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::HANDLER_FAILED;
use goodfetch_protocol::foxhound::fetch::{FETCH_BACKEND_UNAVAILABLE, FETCH_HANDLER_FAILED};
use goodfetch_protocol::page::proxy::{PROXY_AUTH_FAILED, PROXY_UNAVAILABLE};
use goodfetch_protocol::page::{BLOCKED, NAVIGATION_FAILED};
use goodfetch_protocol::usage::LIMIT_REACHED;
use rstest::rstest;
use serde_json::{Map, Value, json};

use super::{AttemptFailure, Why};

const URL: &str = "https://shop.test/1";

/// A fetch's failure is classed by what its transport met: a site that
/// refused, timed out or reset the connection is unreachable, and any
/// other failure of the site's says nothing more than its `retryable`.
#[rstest]
#[case::refused(TransportFailure::ConnectionRefused, Why::Unreachable)]
#[case::timed_out(TransportFailure::ConnectionTimedOut, Why::Unreachable)]
#[case::enhance_your_calm(TransportFailure::EnhanceYourCalm, Why::Unreachable)]
#[case::name_not_resolved(TransportFailure::NameNotResolved, Why::Other)]
#[case::reset(TransportFailure::ConnectionReset, Why::Other)]
#[case::closed(TransportFailure::ConnectionClosed, Why::Other)]
#[case::closed_at_reuse(TransportFailure::ClosedAtReuse, Why::Other)]
#[case::refused_stream(TransportFailure::RefusedStream, Why::Other)]
#[case::http_1_1_required(TransportFailure::Http11Required, Why::Other)]
#[case::tls(TransportFailure::Tls, Why::Other)]
#[case::invalid_response(TransportFailure::InvalidResponse, Why::Other)]
#[case::content_decoding(TransportFailure::ContentDecodingFailed, Why::Other)]
#[case::other(TransportFailure::Other, Why::Other)]
fn a_sites_transport_failure_is_classed_by_what_the_hop_met(
    #[case] met: TransportFailure,
    #[case] why: Why,
) {
    let failure = AttemptFailure::of_fetch(&FetchFailure::of(met, URL, None));

    assert_eq!(failure.why(), &why);
    assert_eq!(failure.code, NAVIGATION_FAILED.name);
    assert!(failure.retryable);
}

/// A proxy's own failure is the proxy's, with its Error code: a 407 is
/// not retried, and a tunnel it refused or a proxy nothing answers on is.
#[rstest]
#[case::credentials(TransportFailure::ProxyAuthenticationRequired, PROXY_AUTH_FAILED.name, false)]
#[case::tunnel_refused(TransportFailure::TunnelRefused, PROXY_UNAVAILABLE.name, true)]
#[case::unreachable(TransportFailure::ProxyUnreachable, PROXY_UNAVAILABLE.name, true)]
fn a_proxy_s_own_failure_is_the_proxy_s(
    #[case] met: TransportFailure,
    #[case] code: &str,
    #[case] retryable: bool,
) {
    let proxy = Url::parse("http://user:secret@proxy.test:3128").unwrap();

    let failure = AttemptFailure::of_fetch(&FetchFailure::of(met, URL, Some(&proxy)));

    assert_eq!(failure.why(), &Why::Proxy);
    assert_eq!(
        (failure.code.as_str(), failure.retryable),
        (code, retryable)
    );
    assert_eq!(failure.details["proxy"], json!("http://proxy.test:3128"));
}

/// The details of an error object entering the crawl.
fn details(value: Value) -> Map<String, Value> {
    let Value::Object(details) = value else {
        panic!("details are a table");
    };
    details
}

/// An error object entering the crawl, a handler's answer, is read once.
#[rstest]
#[case::rate_limit("blocked", json!({ "cause": "rate_limit" }), Why::Blocked(BlockCause::RateLimit))]
#[case::unsolved("challenge_unsolved", json!({ "block_cause": "captcha" }), Why::Blocked(BlockCause::Captcha))]
#[case::missing("blocked", json!({}), Why::Other)]
#[case::malformed("challenge_unsolved", json!({ "block_cause": false }), Why::Other)]
#[case::consent("blocked", json!({ "cause": "consent_required" }), Why::Blocked(BlockCause::ConsentRequired))]
#[case::unavailable("response_unavailable", json!({ "status": 503 }), Why::Unavailable(Some(503)))]
#[case::unsent("response_unavailable", json!({ "status": null }), Why::Unavailable(None))]
#[case::refused("navigation_failed", json!({ "error": "net::ERR_CONNECTION_REFUSED" }), Why::Unreachable)]
#[case::aborted("navigation_failed", json!({ "error": "net::ERR_ABORTED" }), Why::Other)]
#[case::first_byte("deadline_exceeded", json!({ "limit": { "key": "timeout.first_byte" } }), Why::TimedOut)]
#[case::handler_deadline("deadline_exceeded", json!({ "limit": { "key": "timeout.handler" } }), Why::Other)]
#[case::decoy(
    "page_check_failed",
    json!({ "noindex": true, "url": URL, "status": 200 }),
    Why::PageCheckFailed { noindex: Some((URL.to_owned(), 200)) }
)]
#[case::page_check("page_check_failed", json!({ "url": URL }), Why::PageCheckFailed { noindex: None })]
#[case::logged_out("logged_out", json!({ "url": URL, "status": 200 }), Why::LoggedOut)]
#[case::saved_identity_not_found("saved_identity_not_found", json!({ "name": "ghost" }), Why::SourceUnavailable)]
#[case::saved_identity_mismatch("saved_identity_mismatch", json!({ "name": "alice", "field": "proxy" }), Why::SourceUnavailable)]
#[case::session_bound_to_machine("session_bound_to_machine", json!({ "run_id": "r1" }), Why::SourceUnavailable)]
#[case::handler(HANDLER_FAILED.name, json!({}), Why::Handler)]
#[case::a_hooks_own_exception("hook_failed", json!({ "wrapped_code": null }), Why::Hook)]
#[case::a_hooks_wrapped_code("hook_failed", json!({ "wrapped_code": "header_forbidden" }), Why::Other)]
#[case::a_hooks_deadline("deadline_exceeded", json!({ "limit": { "key": "timeout.hook" } }), Why::Other)]
#[case::a_page_a_panic_closed("engine_panicked", json!({ "ended": "page", "id": "page-1" }), Why::Panicked)]
#[case::unknown("something_else", json!({ "error": "net::ERR_CONNECTION_REFUSED" }), Why::Other)]
fn an_error_object_is_classed_as_it_enters(
    #[case] code: &str,
    #[case] given: Value,
    #[case] why: Why,
) {
    let failure = AttemptFailure::entered(code.to_owned(), true, String::new(), details(given));

    assert_eq!(failure.why(), &why);
}

/// The time a site asked to wait for is read as the error enters.
#[test]
fn the_time_a_site_asked_for_is_read_as_the_error_enters() {
    let failure = AttemptFailure::entered(
        BLOCKED.name.to_owned(),
        true,
        String::new(),
        details(json!({ "cause": "rate_limit", "retry_after": "2026-01-05T09:01:00Z" })),
    );

    assert_eq!(
        failure.retry_after(),
        Some(UNIX_EPOCH + Duration::from_hours(491_001) + Duration::from_mins(1))
    );
}

/// A Fetch backend's own error is classed as an error object entering the
/// crawl, never overwritten as a generic site transport failure (spec #597).
#[rstest]
#[case::handler_failed(
    CallError::new(&FETCH_HANDLER_FAILED, "backend failed".to_owned(), &json!({})),
    Why::Handler,
    FETCH_HANDLER_FAILED.name,
    false,
)]
#[case::backend_unavailable(
    CallError::new(&FETCH_BACKEND_UNAVAILABLE, "backend dropped".to_owned(), &json!({})),
    Why::Other,
    FETCH_BACKEND_UNAVAILABLE.name,
    true,
)]
#[case::navigation_timeout(
    CallError::new(
        &DEADLINE_EXCEEDED,
        "timed out".to_owned(),
        &json!({ "limit": { "key": "timeout.navigation" } }),
    ),
    Why::TimedOut,
    DEADLINE_EXCEEDED.name,
    true,
)]
#[case::first_byte_timeout(
    CallError::new(
        &DEADLINE_EXCEEDED,
        "timed out".to_owned(),
        &json!({ "limit": { "key": "timeout.first_byte" } }),
    ),
    Why::TimedOut,
    DEADLINE_EXCEEDED.name,
    true,
)]
#[case::limit_reached(
    CallError::new(&LIMIT_REACHED, "limit reached".to_owned(), &json!({})),
    Why::Other,
    LIMIT_REACHED.name,
    false,
)]
fn a_fetch_backends_own_failure_keeps_its_entered_classification(
    #[case] error: CallError,
    #[case] why: Why,
    #[case] code: &str,
    #[case] retryable: bool,
) {
    let failure = AttemptFailure::of_fetch(&FetchFailure::of(
        TransportFailure::Backend(CallFailure(error)),
        URL,
        None,
    ));

    assert_eq!(failure.why(), &why);
    assert_eq!(
        (failure.code.as_str(), failure.retryable),
        (code, retryable)
    );
}

/// A truncated 429 keeps `response_truncated` (`Why::Other`, never `Why::Blocked`)
/// while carrying its trusted `CutResponseHead` for answering-domain backoff (#4851).
#[test]
fn cut_429_preserves_cut_head_while_remaining_response_truncated() {
    use goodfetch_fetch_tier::CutResponseHead;
    use goodfetch_protocol::page::RESPONSE_TRUNCATED;

    let head = CutResponseHead {
        url: "https://other.test/limited".to_owned(),
        status: 429,
        retry_after: Some("120".to_owned()),
        date: None,
        proxy_status: None,
        forwarded: false,
    };
    let fetch_failure = FetchFailure::from(CallError::new(
        &RESPONSE_TRUNCATED,
        "response truncated".to_owned(),
        &json!({ "url": "https://other.test/limited", "received": 10, "expected": 500 }),
    ))
    .with_cut_head(head.clone());

    let failure = AttemptFailure::of_fetch(&fetch_failure);
    assert_eq!(failure.code, RESPONSE_TRUNCATED.name);
    assert_eq!(failure.why(), &Why::Other);
    assert_eq!(failure.cut_head(), Some(&head));
}
