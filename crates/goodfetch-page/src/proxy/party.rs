//! The Session relay answers for an unreachable proxy. The answer is a
//! proxy failure, but it does not lower the proxy's ceiling (ADR 0053).

use goodfetch_engine::net_error::NetError;
pub(crate) use goodfetch_engine::proxy_party::proxy_error;
pub use goodfetch_engine::proxy_party::{Answer, party};

pub use crate::blocks::Party;
use crate::egress_relay::answers::{RELAY, failed};
pub(crate) use crate::proxy_status::PROXY_STATUS;
use crate::proxy_status::{name, nearest};

/// The relay's answer to the browser when an HTTP proxy cannot be reached:
/// its own `502`, whose `Proxy-Status` member names the relay, so it stays
/// the proxy's failure yet is no refusal by the proxy.
pub(crate) fn relay_unreachable() -> Vec<u8> {
    failed("502 Bad Gateway", "connection_refused")
}

/// Whether the nearest member of the `Proxy-Status` field `field` is the
/// Session's own relay's.
pub(crate) fn relays(field: &str) -> bool {
    nearest(field).map(name) == Some(RELAY)
}

/// Whether `answer` is the proxy refusing a request its plan does not
/// admit, which lowers its learned ceiling (ADR 0053; spec #577): its own
/// 429 or 502, or a tunnel it refused, which Chromium reports only as
/// [`NetError::TunnelRefused`]. Its 407, a site's answer of any status,
/// a proxy that cannot be reached and the Session's relay answering for a
/// proxy it cannot reach are no such refusal.
pub(crate) fn refusal(answer: Answer<'_>, status: Option<u16>) -> bool {
    match answer {
        Answer::Failure { error } => *error == NetError::TunnelRefused,
        Answer::Response { proxy_status, .. } => {
            matches!(status, Some(429 | 502))
                && party(answer) == Party::Proxy
                && proxy_status.and_then(nearest).map(name) != Some(RELAY)
        }
    }
}

#[cfg(test)]
mod tests;
