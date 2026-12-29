//! Pure synchronous HTTP endpoint guards shared across Goodfetch's listeners
//! (ADRs 0017, 0049, 0050, and 0067): OS-generated 256-bit bearer tokens,
//! branchless constant-time token comparison, `Authorization: Bearer` and
//! query-string token checks, `Host` and `Origin` admission rules, trusted
//! upstream proxy matching, and TLS `ClientHello` record-byte detection.

use std::fmt::Write as _;
use std::net::{IpAddr, SocketAddr};

use goodfetch_protocol::audit::RefusalReason;
use goodfetch_protocol::daemon::TrustedProxy;
use http::{HeaderMap, header};
use subtle::ConstantTimeEq as _;

/// The `tracing` target of a listener's refusals.
pub const REFUSAL_TARGET: &str = "goodfetch::rpc::refusal";

/// Content type of a TLS handshake record, which a `ClientHello` opens with
/// (RFC 8446, section 5.1).
pub const TLS_HANDSHAKE_RECORD_TYPE: u8 = 0x16;

/// How many bytes of the OS generator a token takes: 256 bits.
const TOKEN_BYTES: usize = 32;

/// Whether `first_byte` of an accepted stream opens a TLS handshake record
/// (`ClientHello`, RFC 8446 section 5.1).
#[must_use]
pub const fn is_tls_client_hello(first_byte: u8) -> bool {
    first_byte == TLS_HANDSHAKE_RECORD_TYPE
}

/// A new token from the OS generator, never from `Entropy` (ADR 0059): 32
/// bytes, in lowercase hex.
///
/// # Errors
///
/// Returns [`getrandom::Error`] when the OS generator gives nothing.
pub fn new_token() -> Result<String, getrandom::Error> {
    let mut bytes = [0u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut token, byte| {
        let _ = write!(token, "{byte:02x}");
        token
    }))
}

/// Whether `given` is the secret `expected`, such as a token or a MAC, in
/// time that depends only on their lengths, so a Client cannot guess one
/// byte at a time.
///
/// Accumulates XOR differences branchlessly with [`std::hint::black_box`] and
/// converts to `bool` once at the end, avoiding per-byte `Choice::from`
/// `debug_assert!` branches under debug-assertion builds (`[profile.ci-test]`)
/// that LLVM lowers to secret-dependent branches on `aarch64`.
#[must_use]
pub fn same_token(given: &str, expected: &str) -> bool {
    let (given, expected) = (given.as_bytes(), expected.as_bytes());
    if given.len() != expected.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&left, &right) in given.iter().zip(expected.iter()) {
        diff = std::hint::black_box(diff | (left ^ right));
    }
    bool::from(std::hint::black_box(diff).ct_eq(&0))
}

/// Extracts the bearer token from an `Authorization: Bearer <token>` header,
/// requiring a non-empty token after the scheme.
#[must_use]
pub fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let trimmed = token.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Whether a request's query string carries a `token` or `access_token`
/// parameter (including percent-encoded parameter names), which ADR 0017
/// forbids.
#[must_use]
pub fn query_carries_token(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    url::form_urlencoded::parse(query.as_bytes()).any(|(key, _)| {
        key.eq_ignore_ascii_case("access_token") || key.eq_ignore_ascii_case("token")
    })
}

/// Why a request's bearer authentication was refused (ADR 0017).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BearerRefusal {
    /// No `Authorization: Bearer <token>` header was present or its token was empty.
    Missing,
    /// The query string carried a `token` or `access_token` parameter.
    QueryString,
    /// The presented bearer token did not match the expected secret.
    Wrong,
}

impl BearerRefusal {
    /// The rule name recorded in logs and the Audit log.
    #[must_use]
    pub const fn reason(self) -> RefusalReason {
        match self {
            Self::Missing => RefusalReason::TokenMissing,
            Self::QueryString | Self::Wrong => RefusalReason::TokenWrong,
        }
    }

    /// A client-facing explanation carrying no secret material.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Missing => "a bearer token is required in `Authorization: Bearer`",
            Self::QueryString => "tokens in the query string are refused",
            Self::Wrong => "the bearer token was refused",
        }
    }
}

/// Checks `Authorization: Bearer` against `expected` in constant time and
/// refuses tokens carried in the query string (ADR 0017).
///
/// Checks for a missing header before rejecting a query-string token so a
/// request carrying only `?token=...` with no `Authorization: Bearer` header
/// reports [`BearerRefusal::Missing`] (`RefusalReason::TokenMissing`).
///
/// # Errors
///
/// Returns [`BearerRefusal`] naming which authentication rule failed.
pub fn check_bearer_token(
    query: Option<&str>,
    headers: &HeaderMap,
    expected: &str,
) -> Result<(), BearerRefusal> {
    let query_token = query_carries_token(query);
    let Some(given) = bearer_token(headers) else {
        return Err(BearerRefusal::Missing);
    };
    if query_token {
        return Err(BearerRefusal::QueryString);
    }
    if !same_token(given, expected) {
        return Err(BearerRefusal::Wrong);
    }
    Ok(())
}

/// Scheme admitted in an HTTP `Origin` header for a listener (ADRs 0017 and 0049).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginScheme {
    /// Plain HTTP (`http://`).
    Http,
    /// TLS-protected HTTPS (`https://`).
    Https,
}

impl OriginScheme {
    const fn prefix(self) -> &'static str {
        match self {
            Self::Http => "http://",
            Self::Https => "https://",
        }
    }
}

/// The names a listener is reached at, as `host:port`, or `host` for a
/// default port: a request's `Host` names one of them, and its `Origin`
/// one of them over `http`, or over `https` on a Connection the listener
/// terminated TLS on (ADRs 0017 and 0049).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Authorities {
    names: Vec<String>,
    origin_scheme: OriginScheme,
}

impl Authorities {
    /// The names of a listener at the loopback `address`: the address
    /// itself and `localhost`, each with its port, over `http://`.
    #[must_use]
    pub fn loopback(address: SocketAddr) -> Self {
        let port = address.port();
        Self {
            names: vec![address.to_string(), format!("localhost:{port}")],
            origin_scheme: OriginScheme::Http,
        }
    }

    /// Authorities admitted on a listener bound at `bound` with `origin_scheme`
    /// and an optional explicit `public_authority` (for example, from
    /// `mcp.oauth.audience`). Wildcard bind addresses also admit loopback names
    /// on the same port.
    #[must_use]
    pub fn for_listener(
        bound: SocketAddr,
        origin_scheme: OriginScheme,
        public_authority: Option<&str>,
    ) -> Self {
        let port = bound.port();
        let mut names = vec![bound.to_string(), format!("localhost:{port}")];
        if bound.ip().is_unspecified() {
            names.push(format!("127.0.0.1:{port}"));
            if bound.is_ipv6() {
                names.push(format!("[::1]:{port}"));
            }
        }
        if let Some(authority) = public_authority
            && !authority.is_empty()
        {
            names.push(authority.to_owned());
        }
        Self {
            names,
            origin_scheme,
        }
    }

    /// These names on a Connection the listener terminated TLS on, which
    /// reached `local` naming `server_name` in its handshake: also that
    /// address and that name with its port, or bare at `443`, its `Origin`
    /// over `https`. A DNS-rebinding page cannot reach them, since its
    /// browser does not take the listener's certificate for its own name.
    #[must_use]
    pub fn over_tls(&self, server_name: Option<&str>, local: Option<SocketAddr>) -> Self {
        let mut names = self.names.clone();
        if let Some(local) = local {
            names.push(local.to_string());
            if let Some(server_name) = server_name {
                names.push(match local.port() {
                    443 => server_name.to_owned(),
                    port => format!("{server_name}:{port}"),
                });
            }
        }
        Self {
            names,
            origin_scheme: OriginScheme::Https,
        }
    }

    /// These names on a request a trusted proxy forwarded with `host` and
    /// `proto`, its `X-Forwarded-Host` and `X-Forwarded-Proto`, each read
    /// for its first value: when `proto` is `https`, also `host`, its
    /// `Origin` over `https`. A name forwarded over plain HTTP joins
    /// nothing, since a DNS-rebinding page could have sent it; over `https`
    /// the proxy served it a certificate for that name, which the page's
    /// browser takes for no other name.
    #[must_use]
    pub fn forwarded(&self, host: Option<&str>, proto: Option<&str>) -> Self {
        fn first(value: &str) -> &str {
            value.split(',').next().unwrap_or_default().trim()
        }
        if !proto.is_some_and(|proto| first(proto).eq_ignore_ascii_case("https")) {
            return self.clone();
        }
        let mut names = self.names.clone();
        if let Some(host) = host.map(first).filter(|host| !host.is_empty()) {
            names.push(host.to_owned());
        }
        Self {
            names,
            origin_scheme: OriginScheme::Https,
        }
    }

    /// Whether `host`, a request's `Host`, is one of these names.
    #[must_use]
    pub fn admits_host(&self, host: &str) -> bool {
        self.names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(host))
    }

    /// Whether `origin`, a request's `Origin`, is one of these names over
    /// its scheme.
    #[must_use]
    pub fn admits_origin(&self, origin: &str) -> bool {
        origin
            .strip_prefix(self.origin_scheme.prefix())
            .is_some_and(|authority| self.admits_host(authority))
    }

    /// An external authority (`host:port` or `host`) for building URLs that
    /// remote callers fetch (such as thin webhook `fetch_url`, ADR 0027):
    /// prefers an explicit non-loopback hostname, then a non-loopback IP, and
    /// avoids unspecified wildcard bind addresses (`0.0.0.0`, `[::]`).
    #[must_use]
    pub fn advertised(&self, bound: SocketAddr) -> String {
        fn host_part(name: &str) -> &str {
            if let Some(rest) = name.strip_prefix('[') {
                rest.split(']').next().unwrap_or(name)
            } else {
                name.split(':').next().unwrap_or(name)
            }
        }
        let is_unspecified = |name: &str| {
            name == "0.0.0.0"
                || name.starts_with("0.0.0.0:")
                || name == "[::]"
                || name.starts_with("[::]:")
                || name == "::"
        };
        let is_loopback_name = |name: &str| {
            name.starts_with("127.")
                || name.starts_with("[::1]")
                || name == "localhost"
                || name.starts_with("localhost:")
        };
        if let Some(hostname) = self.names.iter().find(|name| {
            !is_unspecified(name)
                && !is_loopback_name(name)
                && host_part(name).parse::<IpAddr>().is_err()
        }) {
            return hostname.clone();
        }
        if let Some(public_ip) = self
            .names
            .iter()
            .find(|name| !is_unspecified(name) && !is_loopback_name(name))
        {
            return public_ip.clone();
        }
        if !bound.ip().is_unspecified() {
            return bound.to_string();
        }
        if let Some(non_wild) = self.names.iter().find(|name| !is_unspecified(name)) {
            return non_wild.clone();
        }
        format!("localhost:{}", bound.port())
    }
}

/// What a listener admits as a request's `Host`.
#[derive(Clone, Copy, Debug)]
pub enum Hosts<'a> {
    /// An IP address or `localhost`, with any port: a listener whose names
    /// its operator chooses, such as the ops listener a pod's address
    /// reaches.
    Address,
    /// One of the names it is reached at.
    Named(&'a Authorities),
}

/// What a listener admits as a request's `Origin`.
#[derive(Clone, Copy, Debug)]
pub enum Origins<'a> {
    /// None: no browser page calls the listener.
    Forbidden,
    /// Missing `Origin` is accepted (for requests carrying a header token
    /// that a browser page cannot send cross-site); when present, it must
    /// match one of these names over its scheme.
    Optional(&'a [&'a Authorities]),
    /// One of these names over its scheme, and a missing one is refused: a
    /// request a page of another origin could send, such as a WebSocket
    /// handshake.
    Required(&'a [&'a Authorities]),
}

/// Why a request was refused for its `Host` or its `Origin`, by its
/// endpoint table's rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The `Host` header was missing or not admitted.
    HostForeign,
    /// The `Origin` header was missing on a listener that requires one.
    OriginMissing,
    /// The `Origin` header was present but not admitted.
    OriginForeign,
}

impl Refusal {
    /// The rule, whose name the refusal's log record and Audit log entry
    /// carry.
    #[must_use]
    pub const fn reason(self) -> RefusalReason {
        match self {
            Self::HostForeign => RefusalReason::HostForeign,
            Self::OriginMissing => RefusalReason::OriginMissing,
            Self::OriginForeign => RefusalReason::OriginForeign,
        }
    }
}

/// The rule a request with `host` and `origin` breaks at a listener that
/// admits `hosts` and `origins`, if any: its `Host` first, then its
/// `Origin`.
#[must_use]
pub fn refusal(
    host: Option<&str>,
    origin: Option<&str>,
    hosts: Hosts<'_>,
    origins: Origins<'_>,
) -> Option<Refusal> {
    let host_admitted = match hosts {
        Hosts::Address => names_an_address(host),
        Hosts::Named(authorities) => host.is_some_and(|host| authorities.admits_host(host)),
    };
    if !host_admitted {
        return Some(Refusal::HostForeign);
    }
    let admitted = |origin: &str, among: &[&Authorities]| {
        among
            .iter()
            .any(|authorities| authorities.admits_origin(origin))
    };
    match (origins, origin) {
        (Origins::Forbidden | Origins::Optional(_), None) => None,
        (Origins::Required(_), None) => Some(Refusal::OriginMissing),
        (Origins::Forbidden, Some(_)) => Some(Refusal::OriginForeign),
        (Origins::Optional(among) | Origins::Required(among), Some(origin)) => {
            (!admitted(origin, among)).then_some(Refusal::OriginForeign)
        }
    }
}

/// Whether `peer` falls inside any configured trusted upstream proxy (ADR 0049).
#[must_use]
pub fn trusts_proxy(proxies: &[TrustedProxy], peer: Option<SocketAddr>) -> bool {
    peer.is_some_and(|peer| proxies.iter().any(|proxy| proxy.holds(peer.ip())))
}

/// Whether an HTTP request's `Host`, with or without a port, names an IP
/// address or `localhost`: a name a DNS-rebinding page could point at the
/// listener does not, and neither does a missing one.
fn names_an_address(host: Option<&str>) -> bool {
    let Some(host) = host else {
        return false;
    };
    let name = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or_default(),
        None => host.rsplit_once(':').map_or(host, |(name, _)| name),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok()
}

#[cfg(test)]
mod tests;
