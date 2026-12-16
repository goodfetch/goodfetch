//! The `Proxy-Status` field (RFC 9209) as a structured field list (RFC
//! 9651, obsoleting RFC 8941): its members, each an intermediary's name
//! and its `;key=value` parameters, a value a token or a quoted string.
//! The proxy-or-site rule ([`crate::proxy`]) and a hosted Proxy
//! provider's translation point ([`crate::proxy_provider`]) read the
//! field through it, so it is parsed one way.

pub(crate) use goodfetch_engine::proxy_party::{name, nearest, parameter};

/// The header an intermediary names its own errors in (RFC 9209), as the
/// browser gives a response's headers, lower-cased.
pub(crate) const PROXY_STATUS: &str = "proxy-status";
