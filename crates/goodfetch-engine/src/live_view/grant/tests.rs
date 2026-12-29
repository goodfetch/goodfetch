//! Exhaustive rstest matrix covering every `(state, event)` pair of the Live
//! view grant table (ADR 0128; issue 1014).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are not prose (ADR 0072)"
)]

use goodfetch_protocol::live_view::{LiveViewEnd, LiveViewGrantRefusalReason};
use rstest::rstest;

use super::{
    GrantEffect, GrantEndReason, GrantEvent, GrantState, GrantTransition, origin_matches,
    transition, validate_origin,
};

/// Every `(state, event)` pair of the Live view grant table (5 states × 6
/// events = 30 named cases), each asserting exact next state, effects, and
/// refusal.
///
/// Covers: story:12-59, story:12-63, error:live_view_grant_invalid
#[rstest]
// --- Issued ---
#[case::issued_open(
    GrantState::Issued,
    GrantEvent::Open,
    GrantTransition {
        state: GrantState::Open,
        effects: vec![GrantEffect::AdmitChannel, GrantEffect::AuditOpened],
        refusal: None,
    }
)]
#[case::issued_open_bad_origin(
    GrantState::Issued,
    GrantEvent::OpenBadOrigin,
    GrantTransition {
        state: GrantState::Issued,
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Origin),
    }
)]
#[case::issued_close(
    GrantState::Issued,
    GrantEvent::Close,
    GrantTransition {
        state: GrantState::Issued,
        effects: vec![],
        refusal: None,
    }
)]
#[case::issued_revoke(
    GrantState::Issued,
    GrantEvent::Revoke,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![GrantEffect::AuditEnded(GrantEndReason::Revoked)],
        refusal: None,
    }
)]
#[case::issued_session_ended(
    GrantState::Issued,
    GrantEvent::SessionEnded,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![GrantEffect::AuditEnded(GrantEndReason::Revoked)],
        refusal: None,
    }
)]
#[case::issued_expire(
    GrantState::Issued,
    GrantEvent::Expire,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![GrantEffect::AuditEnded(GrantEndReason::Expired)],
        refusal: None,
    }
)]
// --- Open ---
#[case::open_open(
    GrantState::Open,
    GrantEvent::Open,
    GrantTransition {
        state: GrantState::Open,
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Used),
    }
)]
#[case::open_open_bad_origin(
    GrantState::Open,
    GrantEvent::OpenBadOrigin,
    GrantTransition {
        state: GrantState::Open,
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Used),
    }
)]
#[case::open_close(
    GrantState::Open,
    GrantEvent::Close,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![GrantEffect::AuditEnded(GrantEndReason::Used)],
        refusal: None,
    }
)]
#[case::open_revoke(
    GrantState::Open,
    GrantEvent::Revoke,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![
            GrantEffect::CloseChannel(LiveViewEnd::GrantRevoked),
            GrantEffect::AuditEnded(GrantEndReason::Revoked),
        ],
        refusal: None,
    }
)]
#[case::open_session_ended(
    GrantState::Open,
    GrantEvent::SessionEnded,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![
            GrantEffect::CloseChannel(LiveViewEnd::SessionClosed),
            GrantEffect::AuditEnded(GrantEndReason::Revoked),
        ],
        refusal: None,
    }
)]
#[case::open_expire(
    GrantState::Open,
    GrantEvent::Expire,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![
            GrantEffect::CloseChannel(LiveViewEnd::GrantExpired),
            GrantEffect::AuditEnded(GrantEndReason::Expired),
        ],
        refusal: None,
    }
)]
// --- Ended(Used) ---
#[case::ended_used_open(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::Open,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Used),
    }
)]
#[case::ended_used_open_bad_origin(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::OpenBadOrigin,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Used),
    }
)]
#[case::ended_used_close(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::Close,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_used_revoke(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::Revoke,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_used_session_ended(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::SessionEnded,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_used_expire(
    GrantState::Ended(GrantEndReason::Used),
    GrantEvent::Expire,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Used),
        effects: vec![],
        refusal: None,
    }
)]
// --- Ended(Revoked) ---
#[case::ended_revoked_open(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::Open,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Revoked),
    }
)]
#[case::ended_revoked_open_bad_origin(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::OpenBadOrigin,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Revoked),
    }
)]
#[case::ended_revoked_close(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::Close,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_revoked_revoke(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::Revoke,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_revoked_session_ended(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::SessionEnded,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_revoked_expire(
    GrantState::Ended(GrantEndReason::Revoked),
    GrantEvent::Expire,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Revoked),
        effects: vec![],
        refusal: None,
    }
)]
// --- Ended(Expired) ---
#[case::ended_expired_open(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::Open,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Expired),
    }
)]
#[case::ended_expired_open_bad_origin(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::OpenBadOrigin,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: Some(LiveViewGrantRefusalReason::Expired),
    }
)]
#[case::ended_expired_close(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::Close,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_expired_revoke(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::Revoke,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_expired_session_ended(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::SessionEnded,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: None,
    }
)]
#[case::ended_expired_expire(
    GrantState::Ended(GrantEndReason::Expired),
    GrantEvent::Expire,
    GrantTransition {
        state: GrantState::Ended(GrantEndReason::Expired),
        effects: vec![],
        refusal: None,
    }
)]
fn grant_transition_table(
    #[case] state: GrantState,
    #[case] event: GrantEvent,
    #[case] expected: GrantTransition,
) {
    assert_eq!(transition(state, event), expected);
}

#[rstest]
#[case::http_origin("http://127.0.0.1:4321", Ok("http://127.0.0.1:4321"))]
#[case::https_upper("https://App.Example.COM:8443", Ok("https://app.example.com:8443"))]
#[case::wildcard_refused("https://*.example.com", Err(()))]
#[case::path_refused("https://app.example.com/live", Err(()))]
#[case::ws_scheme_refused("ws://127.0.0.1:4321", Err(()))]
#[case::userinfo_refused("https://user@app.example.com", Err(()))]
fn validate_origin_checks_format(#[case] raw: &str, #[case] expected: Result<&str, ()>) {
    let actual = validate_origin(raw);
    match expected {
        Ok(normalized) => assert_eq!(actual.as_deref(), Ok(normalized)),
        Err(()) => assert!(
            actual.is_err(),
            "expected error for `{raw}`, got {actual:?}"
        ),
    }
}

#[rstest]
#[case::empty_allows_none(&[], None, true)]
#[case::empty_refuses_origin(&[], Some("http://127.0.0.1:4321"), false)]
#[case::listed_allows_match(&["http://127.0.0.1:4321"], Some("http://127.0.0.1:4321"), true)]
#[case::listed_case_insensitive(&["https://app.example.com"], Some("https://APP.example.com"), true)]
#[case::listed_refuses_other(&["http://127.0.0.1:4321"], Some("http://127.0.0.1:9999"), false)]
#[case::listed_refuses_none(&["http://127.0.0.1:4321"], None, false)]
fn origin_matching_follows_adr_0149(
    #[case] allowed: &[&str],
    #[case] given: Option<&str>,
    #[case] expected: bool,
) {
    let allowed: Vec<String> = allowed.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(origin_matches(&allowed, given), expected);
}
