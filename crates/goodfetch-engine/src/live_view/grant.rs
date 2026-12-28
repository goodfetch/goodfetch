//! The Live view grant state machine (ADRs 0031, 0128 and 0149; issue 1014):
//! each grant is an object `live_view`'s actor owns, changing state only
//! through the pure [`transition`] function with no wildcard enum match arms.
//!
//! States: `Issued`, `Open`, `Ended(Used | Revoked | Expired)`.
//! Refusals carry [`LiveViewGrantRefusalReason`]: `Origin`, `Used`, `Revoked`,
//! or `Expired`.
#![deny(clippy::wildcard_enum_match_arm)]

#[cfg(test)]
mod tests;

use goodfetch_protocol::live_view::{LiveViewEnd, LiveViewGrantRefusalReason};

/// Why a Live view grant ended (ADR 0128; issue 1014).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantEndReason {
    /// The single-use channel it opened closed normally.
    Used,
    /// Revoked by `session.revoke_live_view` or when its Session ended.
    Revoked,
    /// Its TTL elapsed.
    Expired,
}

impl GrantEndReason {
    /// The `snake_case` name recorded in Audit log details.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Used => "used",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }
}

/// The state of one Live view grant (ADR 0128; issue 1014).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantState {
    /// Issued and not yet used to open a channel.
    Issued,
    /// Currently backing one open Live view channel.
    Open,
    /// Terminal state; no further channel may open with this grant.
    Ended(GrantEndReason),
}

/// Every event that can arrive at a Live view grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantEvent {
    /// A viewer presented this grant's token on a handshake whose `Origin`
    /// matched the grant's allowed origins.
    Open,
    /// A viewer presented this grant's token on a handshake whose `Origin`
    /// did not match the grant's allowed origins.
    OpenBadOrigin,
    /// The open Live view channel closed (viewer disconnected or feed ended).
    Close,
    /// `session.revoke_live_view` was called for this grant.
    Revoke,
    /// The grant's Session closed.
    SessionEnded,
    /// The grant's TTL (`expires_at`) elapsed.
    Expire,
}

/// Side effects requested by [`transition`] for the Live view actor to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GrantEffect {
    /// Admit the viewer's channel.
    AdmitChannel,
    /// Close the open channel with this end reason.
    CloseChannel(LiveViewEnd),
    /// Record `live_view_grant_opened` in the Audit log.
    AuditOpened,
    /// Record `live_view_grant_revoked` in the Audit log with the end reason.
    AuditEnded(GrantEndReason),
}

/// Outcome of one Live view grant transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GrantTransition {
    /// The grant's next state.
    pub(crate) state: GrantState,
    /// Ordered side effects for the actor to execute.
    pub(crate) effects: Vec<GrantEffect>,
    /// Refusal reason (`live_view_grant_invalid`), if the event was refused.
    pub(crate) refusal: Option<LiveViewGrantRefusalReason>,
}

impl GrantTransition {
    fn ok(state: GrantState, effects: Vec<GrantEffect>) -> Self {
        Self {
            state,
            effects,
            refusal: None,
        }
    }

    fn noop(state: GrantState) -> Self {
        Self::ok(state, Vec::new())
    }

    fn refused(state: GrantState, reason: LiveViewGrantRefusalReason) -> Self {
        Self {
            state,
            effects: Vec::new(),
            refusal: Some(reason),
        }
    }
}

/// The single pure transition function for a Live view grant (ADR 0128;
/// issue 1014).
pub(crate) fn transition(state: GrantState, event: GrantEvent) -> GrantTransition {
    match state {
        GrantState::Issued => match event {
            GrantEvent::Open => GrantTransition::ok(
                GrantState::Open,
                vec![GrantEffect::AdmitChannel, GrantEffect::AuditOpened],
            ),
            GrantEvent::OpenBadOrigin => {
                GrantTransition::refused(GrantState::Issued, LiveViewGrantRefusalReason::Origin)
            }
            GrantEvent::Close => GrantTransition::noop(GrantState::Issued),
            GrantEvent::Revoke | GrantEvent::SessionEnded => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Revoked),
                vec![GrantEffect::AuditEnded(GrantEndReason::Revoked)],
            ),
            GrantEvent::Expire => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Expired),
                vec![GrantEffect::AuditEnded(GrantEndReason::Expired)],
            ),
        },
        GrantState::Open => match event {
            GrantEvent::Open | GrantEvent::OpenBadOrigin => {
                GrantTransition::refused(GrantState::Open, LiveViewGrantRefusalReason::Used)
            }
            GrantEvent::Close => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Used),
                vec![GrantEffect::AuditEnded(GrantEndReason::Used)],
            ),
            GrantEvent::Revoke => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Revoked),
                vec![
                    GrantEffect::CloseChannel(LiveViewEnd::GrantRevoked),
                    GrantEffect::AuditEnded(GrantEndReason::Revoked),
                ],
            ),
            GrantEvent::SessionEnded => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Revoked),
                vec![
                    GrantEffect::CloseChannel(LiveViewEnd::SessionClosed),
                    GrantEffect::AuditEnded(GrantEndReason::Revoked),
                ],
            ),
            GrantEvent::Expire => GrantTransition::ok(
                GrantState::Ended(GrantEndReason::Expired),
                vec![
                    GrantEffect::CloseChannel(LiveViewEnd::GrantExpired),
                    GrantEffect::AuditEnded(GrantEndReason::Expired),
                ],
            ),
        },
        GrantState::Ended(reason) => match reason {
            GrantEndReason::Used => match event {
                GrantEvent::Open | GrantEvent::OpenBadOrigin => GrantTransition::refused(
                    GrantState::Ended(GrantEndReason::Used),
                    LiveViewGrantRefusalReason::Used,
                ),
                GrantEvent::Close
                | GrantEvent::Revoke
                | GrantEvent::SessionEnded
                | GrantEvent::Expire => {
                    GrantTransition::noop(GrantState::Ended(GrantEndReason::Used))
                }
            },
            GrantEndReason::Revoked => match event {
                GrantEvent::Open | GrantEvent::OpenBadOrigin => GrantTransition::refused(
                    GrantState::Ended(GrantEndReason::Revoked),
                    LiveViewGrantRefusalReason::Revoked,
                ),
                GrantEvent::Close
                | GrantEvent::Revoke
                | GrantEvent::SessionEnded
                | GrantEvent::Expire => {
                    GrantTransition::noop(GrantState::Ended(GrantEndReason::Revoked))
                }
            },
            GrantEndReason::Expired => match event {
                GrantEvent::Open | GrantEvent::OpenBadOrigin => GrantTransition::refused(
                    GrantState::Ended(GrantEndReason::Expired),
                    LiveViewGrantRefusalReason::Expired,
                ),
                GrantEvent::Close
                | GrantEvent::Revoke
                | GrantEvent::SessionEnded
                | GrantEvent::Expire => {
                    GrantTransition::noop(GrantState::Ended(GrantEndReason::Expired))
                }
            },
        },
    }
}

/// Validates and normalizes one grant origin (`http://host[:port]` or
/// `https://host[:port]`, no path, query, fragment, userinfo, or wildcard).
///
/// # Errors
///
/// Why `raw` is not a valid HTTP(S) origin.
pub(crate) fn validate_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let (scheme, authority) = if let Some(rest) = trimmed.strip_prefix("http://") {
        ("http", rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("https", rest)
    } else {
        return Err(format!(
            "grant origin `{raw}` must start with `http://` or `https://`"
        ));
    };
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
        || authority.contains('*')
        || authority.chars().any(char::is_whitespace)
    {
        return Err(format!(
            "grant origin `{raw}` must be `<scheme>://<host>[:<port>]` with no path, query, credentials, or wildcard"
        ));
    }
    Ok(format!("{scheme}://{}", authority.to_ascii_lowercase()))
}

/// Whether `given` (the WebSocket handshake's `Origin` header) matches a
/// grant's normalized `allowed` origins list (ADR 0149): an empty `allowed`
/// list admits only a viewer that sends no `Origin`.
pub(crate) fn origin_matches(allowed: &[String], given: Option<&str>) -> bool {
    match (allowed.is_empty(), given) {
        (true, None) => true,
        (true, Some(_)) | (false, None) => false,
        (false, Some(origin)) => allowed
            .iter()
            .any(|expected| expected.eq_ignore_ascii_case(origin)),
    }
}
