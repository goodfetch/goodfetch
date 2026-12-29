//! The fetch driver (ADR 0129): what every tier that fetches a document
//! shares, above the one primitive each fills, [`Transport::send`], which
//! sends one hop and answers its head, its body still arriving. The driver
//! bounds the hop by the engine's timeouts (`timeout.first_byte` for its
//! head, `timeout.navigation` for all of it), reads its body, decodes its
//! content codings as Chrome does (ADR 0119) and owns the transport-failure
//! enum, [`TransportFailure`], with the Error code each variant ends an
//! attempt with (ADR 0118). Cancelling a fetch is dropping it. A fetch is
//! one hop: the `chain` module follows a crawl request's redirects and
//! refresh stubs over it (#762); retries join with their ticket. Each hop
//! leaves with the headers its transport's Session presents (ADR 0021),
//! the hop's own over them. A Session that may move to the browser keeps
//! its cookies in its browser context, which browser-fetch sends from
//! (`transports`); one that sends its HTTP itself keeps them in its own
//! jar (the `cookies` module).
//!
//! **Cut bodies (ADR 0118; pitfall H15):** once a hop's head arrived, any
//! failure of its body, or a compressed stream that stops before its end,
//! is `response_truncated`: retryable, and the body is never handed on. A
//! body its connection's close delimits is whole at the close.
//!
//! **Resends (ADR 0118; pitfall H05):** a hop the site never processed
//! (an HTTP/2 stream refused, `REFUSED_STREAM` or a `GOAWAY` below it, an
//! HTTP/2 `HTTP_1_1_REQUIRED`, a 421, and for a read only a reused idle
//! connection that closes before answering or answers 408) is sent once
//! more on a new connection, inside the same fetch: no attempt, retry or
//! Politeness start counts it. The resend's own failure or answer is the
//! fetch's, never sent again.
//!
//! Size: one hop's fetch pipeline — transport trait, failure enum, header
//! composition/signing, resend loop and bounded body decoding — each stage
//! sharing the hop's private state and types.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_encoding::{Kind, content_type};
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::egress::Refused;
use goodfetch_engine::happy_eyeballs::FamilyUnavailable;
use goodfetch_engine::ledger::RunCharging;
use goodfetch_engine::request_signing::SignedHeaders;
use goodfetch_engine::response_limits::{BodyFailure, Decoding, Limits};
use goodfetch_engine::run_trace::{
    NetworkTraceDetail, RequestLog, RunTrace, TimelineRecord, TransportResend,
    TransportResendReason,
};
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::tls::{CertificateChanged, CertificateInvalid, ExceptionUsed};
use goodfetch_frontier::backoff_classes::Met;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::dns::IpFamily;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::page::proxy::{
    PROXY_AUTH_FAILED, PROXY_UNAVAILABLE, ProxyAuthFailedDetails, ProxyUnavailableDetails,
};
use goodfetch_protocol::page::{
    NAVIGATION_FAILED, NavigationFailedDetails, RESPONSE_TRUNCATED, ResponseTruncatedDetails,
};
use goodfetch_protocol::run_trace::TimelineKind;
use goodfetch_protocol::settings::{TIMEOUT_FIRST_BYTE, TIMEOUT_NAVIGATION};
use goodfetch_protocol::tls::CertificateFailure;
use goodfetch_protocol::usage::PROXY_BYTES;
use url::Url;

use crate::charset::{Stream, Streamed};
use crate::content_types::{Accepts, declared, is_document, typed};
use crate::decoding;
use crate::headers::Headers;
use crate::sniffing::MAX_BYTES_TO_SNIFF;
use crate::untouched::{Passed, UntouchedPass, UntouchedReaders};

#[cfg(test)]
mod tests;

/// One hop of a fetch: one request as it leaves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    /// Its URL.
    pub url: Url,
    /// Its method.
    pub method: http::Method,
    /// Its headers, in order.
    pub headers: Headers,
    /// Its body, if any.
    pub body: Option<Bytes>,
    /// Whether it only reads, so a site that may have seen it is sent it
    /// again after a reused connection closed (ADR 0118): a crawl
    /// request's hop whatever its method, which ADR 0106 makes a read, and
    /// any other only for a method [`Hop::idempotent`] names.
    pub read: bool,
}

impl Hop {
    /// A `GET` of `url` with no header of its own, a read.
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: http::Method::GET,
            headers: Headers::new(),
            body: None,
            read: true,
        }
    }

    /// Whether `method` is idempotent, so a request of it is a read
    /// (RFC 9110, section 9.2.2).
    pub fn idempotent(method: &http::Method) -> bool {
        [
            http::Method::GET,
            http::Method::HEAD,
            http::Method::OPTIONS,
            http::Method::TRACE,
            http::Method::PUT,
            http::Method::DELETE,
        ]
        .contains(method)
    }
}

/// A boxed future the primitives answer, so a transport stays object-safe.
pub type Sending<'a, T> = Pin<Box<dyn Future<Output = Result<T, TransportFailure>> + Send + 'a>>;

/// A boxed future a [`Body`] hook answers, so a body stays object-safe.
pub type Finishing<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// When a response carried by a [`Body`] was originally observed (for
/// anchoring localized field evidence on replay and cache hits; ADR 0123).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ObservationTime {
    /// Observed live now: resolve from the fetch's [`Clock::wall`].
    #[default]
    Live,
    /// Preserved from an earlier observation (Response cache `fetched_at` or
    /// Response recording `recorded_at`).
    At(SystemTime),
    /// Explicitly unavailable (e.g., a Response recording without
    /// `WARC-Date` or HTTP `Date`): never replace with the replay clock.
    Unknown,
}

/// A body still arriving, as a transport reads it.
pub trait Body: Send {
    /// Its next bytes; `None` once it ended whole.
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>>;

    /// Commits any side effect held until the body decoded whole (default:
    /// no-op).
    fn finish(&mut self) -> Finishing<'_> {
        Box::pin(async {})
    }

    /// Reports that the body broke off during decoding (default: no-op), so
    /// a recording Run still records it truncated while the Response cache
    /// stores nothing (ADR 0118).
    fn truncated(&mut self) -> Finishing<'_> {
        Box::pin(async {})
    }

    /// Stops an unread or refused body cleanly (default: no-op), e.g., failing
    /// a paused browser-fetch response before closing its page (issue 1632).
    fn abort(&mut self) -> Finishing<'_> {
        Box::pin(async {})
    }

    /// The HTTP protocol the response arrived on (`"http/1.1"`, `"h2"`, etc.),
    /// when reported by the transport (default: `None`).
    fn protocol(&self) -> Option<&'static str> {
        None
    }

    /// When the response this body carries was originally observed (default:
    /// [`ObservationTime::Live`]).
    fn observation_time(&self) -> ObservationTime {
        ObservationTime::Live
    }
}

/// A hop's answer, its head read and its body still arriving.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent hop fact reported by the transport to the driver"
)]
pub struct Sent {
    /// Its status.
    pub status: u16,
    /// Its headers, their names lower-cased, in order.
    pub headers: Headers,
    /// Its body, exactly as it arrives: no content coding decoded.
    pub body: Box<dyn Body>,
    /// Whether it came on an idle connection an earlier hop left, whose
    /// 408 means the site timed the connection out, not the request.
    pub reused: bool,
    /// Whether its body arrives with its content codings decoded already,
    /// as the browser hands a body over on the browser-fetch tier, which
    /// the driver then only checks (ADR 0119).
    pub decoded: bool,
    /// The invalid-certificate exception of `tls.accept_invalid_certs` its
    /// host was reached through (ADR 0042); none when its certificate
    /// verified, or it came over plain HTTP.
    pub certificate_exception: Option<ExceptionUsed>,
    /// Whether the hop was fetched under any custom TLS policy
    /// (`tls.trusted_cas`, `tls.client_certificates` or
    /// `tls.accept_invalid_certs`), keeping it out of the Response cache
    /// (ADR 0046).
    pub custom_tls: bool,
    /// The Response recording or Response cache that answered in place of
    /// the network (ADRs 0046 and 0105, issue 802).
    pub origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// Whether an HTTP or HTTPS forward proxy forwarded this hop itself
    /// (an `http:` URL not bypassed by `proxy.bypass`, not over SOCKS, and
    /// not answered from a cache, recording or route; ADR 0053).
    pub forwarded: bool,
}

impl std::fmt::Debug for Sent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sent")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("reused", &self.reused)
            .field("decoded", &self.decoded)
            .field("certificate_exception", &self.certificate_exception)
            .field("custom_tls", &self.custom_tls)
            .field("forwarded", &self.forwarded)
            .finish_non_exhaustive()
    }
}

/// Whether a hop may go out on a network connection an earlier hop left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reuse {
    /// On any of the transport's connections: an idle one an earlier hop
    /// left, or a new one.
    Allowed,
    /// On a new connection, never one an earlier hop used: a resend's (ADR
    /// 0118).
    Never,
    /// On a dedicated, non-coalesced connection of the origin's own, never
    /// shared with another origin or pooled request: a `421` resend (ADR
    /// 0118; RFC 9110 §15.5.20).
    DedicatedOrigin,
}

/// The primitive a tier that sends HTTP itself fills (ADR 0129): it sends
/// `hop` once, on a connection `reuse` allows, and answers its head. It
/// follows no redirect, resends nothing, decodes no content coding and sets
/// no timeout of its own: the driver does each. An origin that answered
/// [`TransportFailure::Http11Required`] is sent HTTP/1.1 from then on.
pub trait Transport: Send + Sync {
    /// Sends `hop` on a connection `reuse` allows and answers its head.
    fn send<'a>(&'a self, hop: &'a Hop, reuse: Reuse) -> Sending<'a, Sent>;

    /// The headers its Session presents on a request to `url` beside the
    /// request's own (ADR 0021), their names in lowercase, in the order
    /// they leave in: a `standard` Session's own transport presents its
    /// browser's document request. None by default, for a transport whose
    /// client presents its own, as the browser does on browser-fetch.
    fn presents(&self, url: &Url) -> Headers {
        let _ = url;
        Headers::new()
    }

    /// The Web Bot Auth signature headers an `identified` Session's own
    /// HTTP transport adds to a request to `url` (ADRs 0021 and 0045;
    /// issues 1551 and 2497). None for `standard` and `stealth` Sessions,
    /// and for browser-fetch, whose browser signs at its own interception.
    fn sign(&self, url: &Url) -> Option<SignedHeaders> {
        let _ = url;
        None
    }

    /// The proxy its hops leave through, when it has one: what a failure
    /// of the proxy's own names it by, never with its password.
    fn proxy(&self) -> Option<Url> {
        None
    }

    /// The tier its hops are sent on, which Provenance names (ADR 0023):
    /// `http`, the transport's own client, unless it sends from a
    /// Session's browser.
    fn tier(&self) -> FetchTier {
        FetchTier::Http
    }

    /// Run trace request log for recording transport-level resends
    /// (`fetch.transport_resend`, ADR 0118).
    fn resend_trace(&self) -> Option<&RequestLog> {
        None
    }

    /// Run trace for recording non-browser fetch-tier Timeline entries
    /// (ADRs 0031 and 0093; issue #1026).
    fn run_trace(&self) -> Option<&RunTrace> {
        None
    }

    /// Usage charging and optional proxy kind for charging transport-level
    /// resend wire bytes (`PROXY_BYTES`, ADR 0118). Returns `None` for direct
    /// or proxy-bypassed hops so unproxied traffic never charges `PROXY_BYTES`.
    fn resend_charging(&self, url: &Url) -> Option<(&RunCharging, Option<&str>)> {
        let _ = url;
        None
    }
}

/// Forwards the non-`send` metadata and resend hooks of [`Transport`] to an
/// inner transport field (`self.<field>`), avoiding duplicate forwarding
/// boilerplate across wrapper transports (`Cached`, `WarcTap`, `WithJar`).
macro_rules! delegate_transport_meta {
    ($field:ident) => {
        fn tier(&self) -> goodfetch_protocol::foxhound::fetch::FetchTier {
            self.$field.tier()
        }

        fn proxy(&self) -> Option<url::Url> {
            self.$field.proxy()
        }

        fn sign(&self, url: &url::Url) -> Option<goodfetch_engine::request_signing::SignedHeaders> {
            self.$field.sign(url)
        }

        fn resend_trace(&self) -> Option<&goodfetch_engine::run_trace::RequestLog> {
            self.$field.resend_trace()
        }

        fn run_trace(&self) -> Option<&goodfetch_engine::run_trace::RunTrace> {
            self.$field.run_trace()
        }

        fn resend_charging(
            &self,
            url: &url::Url,
        ) -> Option<(&goodfetch_engine::ledger::RunCharging, Option<&str>)> {
            self.$field.resend_charging(url)
        }
    };
    ($field:ident, presents) => {
        $crate::driver::delegate_transport_meta!($field);

        fn presents(&self, url: &url::Url) -> $crate::headers::Headers {
            self.$field.presents(url)
        }
    };
}
pub(crate) use delegate_transport_meta;

/// Why a hop got no whole answer: each transport's library, TLS and HTTP
/// failures, translated where the transport meets its library (ADR 0127),
/// each named after the network error Chrome gives the same failure, so the
/// browser tier and the others report one failure alike.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportFailure {
    /// The egress policy refused the request or an address its host
    /// resolved to (ADRs 0014, 0017): `egress_refused`.
    Egress(Refused),
    /// The host's name resolved to no address (`net::ERR_NAME_NOT_RESOLVED`).
    NameNotResolved,
    /// The host's name resolved only to addresses of the family the
    /// Session holds no local address of (ADR 0044):
    /// `address_family_unavailable` (`net::ERR_ADDRESS_UNREACHABLE`).
    AddressFamily {
        /// The host's name.
        name: String,
        /// The one family the Session holds.
        held: IpFamily,
    },
    /// The host refused the connection (`net::ERR_CONNECTION_REFUSED`).
    ConnectionRefused,
    /// The connection timed out (`net::ERR_CONNECTION_TIMED_OUT`).
    ConnectionTimedOut,
    /// The connection was reset (`net::ERR_CONNECTION_RESET`).
    ConnectionReset,
    /// The connection closed before the answer was whole
    /// (`net::ERR_CONNECTION_CLOSED`).
    ConnectionClosed,
    /// An idle connection an earlier hop left closed or was reset before
    /// any byte of the answer: the site never processed the request
    /// (`net::ERR_EMPTY_RESPONSE`), which only a read is sent again for.
    ClosedAtReuse,
    /// The site sent a remote graceful HTTP/2 `GOAWAY(NO_ERROR)` whose last
    /// stream ID sits below this request's stream, proving the site never
    /// processed it (`net::ERR_HTTP2_SERVER_REFUSED_STREAM`, RFC 9113 §6.8).
    GoAwayUnprocessed,
    /// The site refused the HTTP/2 stream unprocessed with `REFUSED_STREAM`
    /// (`net::ERR_HTTP2_SERVER_REFUSED_STREAM`, RFC 9113 §8.7).
    RefusedStream,
    /// The site asked over HTTP/2 for HTTP/1.1 (`HTTP_1_1_REQUIRED`), having
    /// processed nothing (`net::ERR_HTTP_1_1_REQUIRED`).
    Http11Required,
    /// The site reset the HTTP/2 stream, or closed the connection, with
    /// `ENHANCE_YOUR_CALM`: it asks for less load, and its domain backs off
    /// as on a 503 (ADR 0118). Chromium names it as every HTTP/2 reset it
    /// has no error of its own for (`net::ERR_HTTP2_PROTOCOL_ERROR`).
    EnhanceYourCalm,
    /// The host's certificate failed verification so, and no exception
    /// covers its domain (`net::ERR_CERT_AUTHORITY_INVALID`): nothing was
    /// sent to it, and the attempt ends with `certificate_invalid` (ADR
    /// 0042).
    CertificateInvalid(CertificateFailure),
    /// The host's pinned key changed, now or earlier in the Run, and
    /// nothing was sent to it (`net::ERR_SSL_PINNED_KEY_NOT_IN_CERT_CHAIN`):
    /// `certificate_changed` (ADR 0042).
    CertificateChanged(CertificateChanged),
    /// The client certificate `tls.client_certificates` lists for the host
    /// could not be presented, its key's reference unresolved, the host
    /// reached through an exception or the certificate unusable
    /// (`net::ERR_BAD_SSL_CLIENT_AUTH_CERT`): the error it ends with.
    ClientCertificate(CallFailure),
    /// The TLS handshake failed otherwise (`net::ERR_SSL_PROTOCOL_ERROR`).
    Tls,
    /// The answer's head is no valid HTTP: a line without a colon, a bare
    /// CR or a NUL in a value, which Goodfetch refuses on every tier it
    /// reads heads itself (`net::ERR_INVALID_HTTP_RESPONSE`).
    InvalidResponse,
    /// The proxy refused the tunnel `CONNECT` asked for (ADR 0053), a
    /// refusal of the proxy's own, never the site's
    /// (`net::ERR_TUNNEL_CONNECTION_FAILED`).
    TunnelRefused,
    /// The proxy asked for credentials before it opens the tunnel (ADR
    /// 0053; `net::ERR_PROXY_AUTH_REQUESTED`).
    ProxyAuthenticationRequired,
    /// The proxy itself could not be reached
    /// (`net::ERR_PROXY_CONNECTION_FAILED`).
    ProxyUnreachable,
    /// The Session's proxy did not open, or answered or failed the hop
    /// itself (#1640): the error it ended with, `proxy_unavailable`,
    /// `proxy_auth_failed` or `proxy_relay_unavailable` among them
    /// (`net::ERR_PROXY_CONNECTION_FAILED`). The proxy's answer is never
    /// the site's.
    Proxy(CallFailure),
    /// A content coding the body is labelled with did not decode
    /// (`net::ERR_CONTENT_DECODING_FAILED`, ADR 0119).
    ContentDecodingFailed,
    /// A zstd body asked for a window past RFC 9659's 8 MiB
    /// (`net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG`, ADRs 0067 and 0119).
    ZstdWindowSizeTooBig,
    /// The browser of the browser-fetch tier ended the hop with this
    /// error of its own, its network error named as the browser names it
    /// (ADR 0020): the browser resends and decodes itself, so it is never
    /// sent again.
    Browser(CallFailure),
    /// A replaying Run's Response recording lacked the request: refused as
    /// `response_not_recorded`, never retried and never sent (ADR 0105).
    Recorded(CallFailure),
    /// A Fetch backend Plugin or SDK handler failed or was unavailable
    /// (ADRs 0033 and 0104; spec #597): carries the backend's own error.
    Backend(CallFailure),
    /// Any other failure: the generic case (ADR 0118; `net::ERR_FAILED`).
    Other,
}

/// An error a transport ended a hop with, two of them equal when their
/// codes and messages are.
#[derive(Clone)]
pub struct CallFailure(pub CallError);

impl PartialEq for CallFailure {
    fn eq(&self, other: &Self) -> bool {
        self.0.code() == other.0.code() && self.0.message() == other.0.message()
    }
}

impl Eq for CallFailure {}

impl std::fmt::Debug for CallFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CallFailure")
            .field("code", &self.0.code())
            .field("message", &self.0.message())
            .finish()
    }
}

impl TransportFailure {
    /// The failure as a hop to `url` reports it: an egress refusal names
    /// the hop's URL, whatever URL the library's error carried; any other
    /// failure stays as it is. Every transport's translation ends here
    /// (ADR 0129).
    pub(crate) fn of_hop(self, url: &Url) -> Self {
        match self {
            Self::Egress(refused) => Self::Egress(Refused {
                url: url.to_string(),
                ..refused
            }),
            failure => failure,
        }
    }

    /// What a hop that failed so met, as the backoff classes read it: its
    /// network error, Chrome's name for it, the proxy's own for a tunnel
    /// the proxy refused, asked credentials for or never opened.
    pub fn met(&self) -> Met<'static> {
        Met::Failure {
            error: self.network_error(),
        }
    }

    /// The network error Chrome names the same failure with.
    pub(crate) fn network_error(&self) -> &'static str {
        match self {
            Self::Egress(_) | Self::Recorded(_) => "net::ERR_BLOCKED_BY_CLIENT",
            Self::NameNotResolved => "net::ERR_NAME_NOT_RESOLVED",
            Self::AddressFamily { .. } => "net::ERR_ADDRESS_UNREACHABLE",
            Self::ConnectionRefused => "net::ERR_CONNECTION_REFUSED",
            Self::ConnectionTimedOut => "net::ERR_CONNECTION_TIMED_OUT",
            Self::ConnectionReset => "net::ERR_CONNECTION_RESET",
            Self::ConnectionClosed => "net::ERR_CONNECTION_CLOSED",
            Self::ClosedAtReuse => "net::ERR_EMPTY_RESPONSE",
            Self::GoAwayUnprocessed | Self::RefusedStream => "net::ERR_HTTP2_SERVER_REFUSED_STREAM",
            Self::Http11Required => "net::ERR_HTTP_1_1_REQUIRED",
            Self::EnhanceYourCalm => "net::ERR_HTTP2_PROTOCOL_ERROR",
            Self::CertificateInvalid(_) => "net::ERR_CERT_AUTHORITY_INVALID",
            Self::CertificateChanged(_) => "net::ERR_SSL_PINNED_KEY_NOT_IN_CERT_CHAIN",
            Self::ClientCertificate(_) => "net::ERR_BAD_SSL_CLIENT_AUTH_CERT",
            Self::Tls => "net::ERR_SSL_PROTOCOL_ERROR",
            Self::InvalidResponse => "net::ERR_INVALID_HTTP_RESPONSE",
            Self::TunnelRefused => "net::ERR_TUNNEL_CONNECTION_FAILED",
            Self::ProxyAuthenticationRequired => "net::ERR_PROXY_AUTH_REQUESTED",
            Self::ProxyUnreachable | Self::Proxy(_) => "net::ERR_PROXY_CONNECTION_FAILED",
            Self::ContentDecodingFailed => "net::ERR_CONTENT_DECODING_FAILED",
            Self::ZstdWindowSizeTooBig => "net::ERR_ZSTD_WINDOW_SIZE_TOO_BIG",
            Self::Browser(_) | Self::Backend(_) | Self::Other => "net::ERR_FAILED",
        }
    }

    /// What it ends the attempt fetching `url` with: `egress_refused` for
    /// the egress policy's refusal, the browser's own error on the
    /// browser-fetch tier, `certificate_invalid` and `certificate_changed`
    /// for a certificate (ADR 0042), neither retryable, the client
    /// certificate's own error, the error the Session's proxy did not open
    /// with, and `navigation_failed` with its network
    /// error for every other failure, retryable (ADR 0118).
    pub(crate) fn error(&self, url: &str) -> CallError {
        match self {
            Self::Egress(refused) => return refused.error(),
            Self::Browser(failure)
            | Self::ClientCertificate(failure)
            | Self::Proxy(failure)
            | Self::Recorded(failure)
            | Self::Backend(failure) => {
                return failure.0.clone();
            }
            Self::CertificateChanged(changed) => return changed.error(),
            Self::CertificateInvalid(failure) => {
                let host = Url::parse(url)
                    .ok()
                    .and_then(|url| url.host_str().map(str::to_owned))
                    .unwrap_or_default();
                return CertificateInvalid {
                    host,
                    failure: failure.clone(),
                }
                .error();
            }
            Self::AddressFamily { name, held } => {
                return FamilyUnavailable {
                    name: name.clone(),
                    held: *held,
                }
                .into();
            }
            _ => {}
        }
        let error = self.network_error();
        CallError::new(
            &NAVIGATION_FAILED,
            format!("The fetch of {url} failed: {error}."),
            &NavigationFailedDetails {
                url: Some(url.to_owned()),
                error: Some(error.to_owned()),
            },
        )
    }

    /// Whether the site never processed a hop that failed so, which is
    /// then sent once more on a new connection (ADR 0118): a remote graceful
    /// `GOAWAY(NO_ERROR)` above `last_stream_id`, `REFUSED_STREAM`, and
    /// `HTTP_1_1_REQUIRED` whatever the hop, and a positively proven reused
    /// idle connection's close only for a [read](Hop::read) (RFC 9110 §9.2.2).
    fn resend_reason(&self, hop: &Hop, reuse: Reuse) -> Option<TransportResendReason> {
        match self {
            Self::GoAwayUnprocessed => Some(TransportResendReason::GoawayUnprocessed),
            Self::RefusedStream => Some(TransportResendReason::RefusedStream),
            Self::Http11Required => Some(TransportResendReason::Http11Required),
            Self::ClosedAtReuse if reuse == Reuse::Allowed && hop.read => {
                Some(TransportResendReason::ReusedConnectionClosed)
            }
            _ => None,
        }
    }
}

/// What a single transport-level resend of an unprocessed hop needs (ADR 0118).
struct ResendPlan {
    reason: TransportResendReason,
    next_reuse: Reuse,
    protocol: &'static str,
    reused: bool,
    discarded_head_bytes: u64,
}

/// Wire bytes of `hop` as sent on the connection (request line, headers, and
/// body).
fn hop_wire_bytes(hop: &Hop) -> u64 {
    let target = hop.url.path().len() + hop.url.query().map_or(0, |query| 1 + query.len());
    // `<METHOD> <path[?query]> HTTP/1.1\r\n` + host header + terminating `\r\n`
    let mut bytes = (hop.method.as_str().len() + 1 + target + 11 + 2) as u64;
    if let Some(host) = hop.url.host_str() {
        bytes = bytes.saturating_add((6 + host.len() + 2) as u64);
    }
    for (name, value) in &hop.headers {
        bytes = bytes.saturating_add((name.len() + 2 + value.len() + 2) as u64);
    }
    if let Some(body) = &hop.body {
        bytes = bytes.saturating_add(body.len() as u64);
    }
    bytes
}

/// Wire bytes of a discarded response head (`421` / `408`), before aborting its
/// body.
fn response_head_wire_bytes(status: u16, headers: &Headers) -> u64 {
    let _ = status;
    // `HTTP/1.1 <code>\r\n` + terminating `\r\n`
    let mut bytes: u64 = 16;
    for (name, value) in headers {
        bytes = bytes.saturating_add((name.len() + 2 + value.len() + 2) as u64);
    }
    bytes
}

/// Records `plan` on the Run trace (`fetch.transport_resend`, obeying `E5`
/// zero-work when off/stopped) and charges its wire bytes to Usage
/// (`PROXY_BYTES`, zero `REQUESTS`, zero Politeness start).
async fn account_resend(
    hop: &Hop,
    plan: &ResendPlan,
    trace: Option<&RequestLog>,
    charging: Option<(&RunCharging, Option<&str>)>,
) {
    let wire_bytes = hop_wire_bytes(hop).saturating_add(plan.discarded_head_bytes);
    if let Some(log) = trace
        && !log.is_stopped()
    {
        let record = TransportResend {
            url: hop.url.to_string(),
            reason: plan.reason,
            bytes: wire_bytes,
            protocol: plan.protocol.to_owned(),
            reused: plan.reused,
        };
        log.transport_resend(&record);
    }
    if let Some((charging, proxy_kind)) = charging
        && wire_bytes > 0
    {
        let outcome = match proxy_kind {
            Some(kind) => {
                charging
                    .charge_part(PROXY_BYTES, kind, wire_bytes, None)
                    .await
            }
            None => charging.charge(PROXY_BYTES, wire_bytes).await,
        };
        if let Err(error) = outcome {
            tracing::debug!(%error, bytes = wire_bytes, "transport resend wire bytes were not charged");
        }
    }
}

/// The head of `hop`'s answer through `transport`, sent once more on a new
/// connection when the site positively proved it never processed it (ADR 0118):
/// `GoAwayUnprocessed`, `RefusedStream`, `Http11Required`, a `421` on a
/// dedicated non-coalesced origin connection, or a positively proven idle
/// reused HTTP/1.1 connection's close/reset or `408` for an eligible read.
/// The resend's answer or failure is the hop's, never sent again.
async fn answer(
    transport: &dyn Transport,
    hop: &Hop,
    reuse: Reuse,
) -> Result<Sent, TransportFailure> {
    let plan = match transport.send(hop, reuse).await {
        Err(failure) => {
            let Some(reason) = failure.resend_reason(hop, reuse) else {
                return Err(failure);
            };
            let (protocol, reused) = match reason {
                TransportResendReason::ReusedConnectionClosed => ("http/1.1", true),
                _ => ("h2", false),
            };
            ResendPlan {
                reason,
                next_reuse: Reuse::Never,
                protocol,
                reused,
                discarded_head_bytes: 0,
            }
        }
        Ok(mut sent) if sent.status == 421 => {
            let protocol =
                sent.body
                    .protocol()
                    .unwrap_or(if sent.reused { "http/1.1" } else { "http" });
            let discarded_head_bytes = response_head_wire_bytes(sent.status, &sent.headers);
            let reused = sent.reused;
            sent.body.abort().await;
            ResendPlan {
                reason: TransportResendReason::MisdirectedRequest421,
                next_reuse: Reuse::DedicatedOrigin,
                protocol,
                reused,
                discarded_head_bytes,
            }
        }
        Ok(mut sent)
            if sent.status == 408
                && reuse == Reuse::Allowed
                && sent.reused
                && hop.read
                && sent.body.protocol() != Some("h2") =>
        {
            let discarded_head_bytes = response_head_wire_bytes(sent.status, &sent.headers);
            sent.body.abort().await;
            ResendPlan {
                reason: TransportResendReason::ReusedHttp1408,
                next_reuse: Reuse::Never,
                protocol: "http/1.1",
                reused: true,
                discarded_head_bytes,
            }
        }
        Ok(sent) => return Ok(sent),
    };
    Box::pin(account_resend(
        hop,
        &plan,
        transport.resend_trace(),
        transport.resend_charging(&hop.url),
    ))
    .await;
    transport.send(hop, plan.next_reuse).await
}

/// A fetched document: where it ended, its status and headers, and its body
/// with its content codings decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    /// The URL that answered.
    pub url: Url,
    /// Its status.
    pub status: u16,
    /// Its headers, their names lower-cased, in order.
    pub headers: Headers,
    /// Its body, decoded as its `Content-Encoding` lists; empty when it
    /// was dropped for its type.
    pub body: Bytes,
    /// The type of a response that would reach the handler but whose
    /// type the request's Label does not take (`crawl.content_types`,
    /// ADR 0119), its body then dropped: unread when its head named the
    /// type, read only as far as the sniffer reads when it named none.
    pub unaccepted: Option<String>,
    /// The invalid-certificate exception its host was reached through (ADR
    /// 0042, pitfall H03), which the Provenance of its Records marks.
    pub certificate_exception: Option<ExceptionUsed>,
    /// The Response recording or Response cache that answered in place of
    /// the network, which the Provenance of its Records marks (ADRs 0046 and
    /// 0105, issue 802).
    pub origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// When the response was originally observed: wall time on a live fetch,
    /// `fetched_at` on a Response cache hit, `recorded_at` on a Response
    /// recording, or `None` when unavailable (e.g. a WARC entry lacking a
    /// date).
    pub observed_at: Option<SystemTime>,
    /// Whether an HTTP or HTTPS forward proxy forwarded this response itself
    /// (ADR 0053).
    pub forwarded: bool,
    /// What was read of the text of a crawl request's own document, which
    /// its `Content-Type` typed as one, as its bytes arrived (issue 2187):
    /// none for any other body, or when its encoding was still to find.
    pub(crate) text: Option<Streamed>,
    /// What the readers of its untouched page read of that text in one
    /// pass as it arrived (issue 2188): none when no text was read, or
    /// when the pass cannot serve every reader.
    pub(crate) pass: Option<Passed>,
}

/// What a crawl request's own document is fetched under.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OwnDocument<'a> {
    /// Its Label's `crawl.content_types` (ADR 0119): a response it does
    /// not take answers as [`fetch_with`] says.
    pub(crate) accepts: &'a Accepts,
    /// `fetch.encoding`, which its text is read under.
    pub(crate) encoding: Option<&'static Encoding>,
    /// The readers of its untouched page, which read its text in one
    /// pass as it arrives when they can.
    pub(crate) readers: Option<&'a Arc<UntouchedReaders>>,
}

/// The engine's timeouts a fetch waits under, and the limits it reads its
/// body under (ADR 0067, SC-05).
#[derive(Clone, Debug, PartialEq)]
pub struct FetchBounds {
    /// `timeout.first_byte`: until the answer's head.
    pub first_byte: Deadline,
    /// `timeout.navigation`: until the whole document.
    pub navigation: Deadline,
    /// `network.max_body_size` and `network.max_decompression_ratio`, judged
    /// as the body is read and decoded.
    pub limits: Limits,
}

impl FetchBounds {
    /// The timeouts and limits a Run's resolved settings give, whose
    /// timeout keys always hold a duration.
    pub(crate) fn of(settings: &Resolved) -> Self {
        Self {
            first_byte: Deadline::of(settings, &TIMEOUT_FIRST_BYTE)
                .expect("invariant: `timeout.first_byte` resolves to a duration"),
            navigation: Deadline::of(settings, &TIMEOUT_NAVIGATION)
                .expect("invariant: `timeout.navigation` resolves to a duration"),
            limits: Limits::of(settings),
        }
    }
}

/// The codings a fetch asks for, as Chrome asks for them.
const ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";

/// Fetches `hop` through `transport` under `bounds` on `clock`: its head
/// within `timeout.first_byte`, its whole body within `timeout.navigation`,
/// then its content codings decoded, every byte judged against the limits
/// as it is read and decoded (ADR 0067). A hop that names no
/// `Accept-Encoding` asks for every coding Chrome decodes.
///
/// # Errors
///
/// `deadline_exceeded` naming the timeout that passed,
/// `response_limit_exceeded` naming the limit the body passed, or the
/// transport failure's own error ([`TransportFailure::error`]).
///
/// # Cancel safety
///
/// Dropping the future closes the hop's connection.
pub async fn fetch(
    transport: &dyn Transport,
    hop: &Hop,
    bounds: &FetchBounds,
    clock: &Clock,
) -> Result<Fetched, FetchFailure> {
    fetch_on(transport, hop, bounds, clock, FetchOptions::default()).await
}

/// How a crate-internal fetch differs from [`fetch`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FetchOptions<'a> {
    /// Whether the first send may reuse an idle connection.
    pub(crate) reuse: Reuse,
    /// A crawl request's own document: judged by its Label's
    /// `crawl.content_types` (ADR 0119), with a refused response's body
    /// dropped and its type in [`Fetched::unaccepted`]; a document its head
    /// types as HTML or XHTML has its text read as its bytes arrive, in
    /// [`Fetched::text`].
    pub(crate) own: Option<OwnDocument<'a>>,
    /// The most decoded bytes kept, the read stopped there: a robots.txt's
    /// or a signal file's first 500 KiB, which is all RFC 9309 has a
    /// crawler parse.
    pub(crate) keep: Option<usize>,
}

impl Default for FetchOptions<'_> {
    fn default() -> Self {
        Self {
            reuse: Reuse::Allowed,
            own: None,
            keep: None,
        }
    }
}

/// [`fetch`] with crate-internal [`FetchOptions`]: connection reuse (a
/// hedge's [`Reuse::Never`], ADR 0040), a crawl request's own-document
/// handling (ADR 0119), or a decoded-byte cap.
///
/// # Errors
///
/// As [`fetch`]'s.
///
/// # Cancel safety
///
/// As [`fetch`]'s.
pub(crate) async fn fetch_with(
    transport: &dyn Transport,
    hop: &Hop,
    bounds: &FetchBounds,
    clock: &Clock,
    options: FetchOptions<'_>,
) -> Result<Fetched, FetchFailure> {
    fetch_on(transport, hop, bounds, clock, options).await
}

/// Network-layer document headers Chromium appends after the `Fetch` stage,
/// so a hop's extra headers land ahead of them (ADR 0021; issue 2536).
const NETWORK_TAIL: [&str; 6] = [
    "sec-fetch-site",
    "sec-fetch-mode",
    "sec-fetch-user",
    "sec-fetch-dest",
    "accept-encoding",
    "accept-language",
];
/// `hop` as it leaves on `transport`: the headers the transport's Session
/// presents on a request to its URL (ADR 0021), in their order, with
/// `Content-Length` first when a presenting transport sends a body, each name
/// the hop sets itself carrying the hop's values in its place, the hop's
/// other headers ahead of the browser's network-layer tail, and the codings
/// Chrome asks for when neither names any.
fn asked(transport: &dyn Transport, hop: &Hop) -> Hop {
    let presented = transport.presents(&hop.url);
    let mut headers = Headers::with_capacity(presented.len() + hop.headers.len() + 2);
    if !presented.is_empty()
        && let Some(body) = &hop.body
        && !hop.headers.contains("content-length")
    {
        headers.push("content-length", body.len().to_string());
    }
    let tail = presented
        .iter()
        .position(|(name, _)| NETWORK_TAIL.contains(&name))
        .unwrap_or(presented.len());
    let mut presented_head = presented.into_pairs();
    let presented_tail = presented_head.split_off(tail);
    let push_presented = |entries: Vec<(String, String)>, headers: &mut Headers| {
        for (name, value) in entries {
            if !hop.headers.contains(&name) {
                headers.push_lowercased(name, value);
            } else if !headers.contains(&name) {
                for own_value in hop.headers.all(&name) {
                    headers.push_lowercased(name.clone(), own_value.to_owned());
                }
            }
        }
    };
    push_presented(presented_head, &mut headers);
    let head_len = headers.len();
    for (name, value) in &hop.headers {
        let in_head = headers.as_pairs()[..head_len]
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name));
        let in_tail = presented_tail
            .iter()
            .any(|(tail_name, _)| tail_name.eq_ignore_ascii_case(name));
        if !in_head && !in_tail {
            headers.push_lowercased(name.to_owned(), value.to_owned());
        }
    }
    push_presented(presented_tail, &mut headers);
    if !headers.contains("accept-encoding") {
        headers.push("accept-encoding", ACCEPT_ENCODING);
    }
    if let Some(signed) = transport.sign(&hop.url) {
        headers.retain(|name, _| {
            !SignedHeaders::NAMES
                .iter()
                .any(|signed_name| signed_name.eq_ignore_ascii_case(name))
        });
        for (name, value) in signed.into_entries() {
            headers.push(name, value);
        }
    }
    Hop {
        headers,
        ..hop.clone()
    }
}

/// A response whose type the request's Label refused, its body dropped.
fn unaccepted_fetched(
    url: Url,
    sent: Sent,
    observed_at: Option<SystemTime>,
    refused: String,
) -> Fetched {
    Fetched {
        url,
        status: sent.status,
        headers: sent.headers,
        body: Bytes::new(),
        unaccepted: Some(refused),
        certificate_exception: sent.certificate_exception,
        origin: sent.origin,
        observed_at,
        forwarded: sent.forwarded,
        text: None,
        pass: None,
    }
}

/// Attaches [`CutResponseHead`] metadata when a retryable status (`429`,
/// `502`, `503`, `504`) terminates with `response_truncated`.
fn attach_cut_response_head(error: CallError, hop: &Hop, sent: &Sent) -> FetchFailure {
    let mut failure = FetchFailure::from(error);
    if failure.error().code() == RESPONSE_TRUNCATED.name
        && matches!(sent.status, 429 | 502 | 503 | 504)
    {
        failure = failure.with_cut_head(CutResponseHead {
            url: hop.url.to_string(),
            status: sent.status,
            retry_after: sent.headers.get("retry-after").map(str::to_owned),
            date: sent.headers.get("date").map(str::to_owned),
            proxy_status: sent.headers.get("proxy-status").map(str::to_owned),
            forwarded: sent.forwarded,
        });
    }
    failure
}

/// [`fetch`] under `options`: connection reuse, an `own` document, and a
/// `keep` cap as [`fetch_with`] says.
async fn fetch_on(
    transport: &dyn Transport,
    hop: &Hop,
    bounds: &FetchBounds,
    clock: &Clock,
    options: FetchOptions<'_>,
) -> Result<Fetched, FetchFailure> {
    let FetchOptions { reuse, own, keep } = options;
    let url = hop.url.as_str();
    let accepts = own.map(|own| own.accepts);
    let asked = asked(transport, hop);
    let hop = &asked;
    let trace_ctx = active_fetch_trace(transport, clock);
    let whole = async {
        let mut sent = bounds
            .first_byte
            .within(clock, WaitedFor::FIRST_BYTE, answer(transport, hop, reuse))
            .await?
            .map_err(|failure| FetchFailure::of(failure, url, transport.proxy().as_ref()))?;
        let observed_at = match sent.body.observation_time() {
            ObservationTime::Live => Some(clock.wall()),
            ObservationTime::At(at) => Some(at),
            ObservationTime::Unknown => None,
        };
        // A type that names none counts as none, so the body is sniffed.
        let declared = declared(sent.headers.get("content-type")).map(str::to_owned);
        // A type the head names is judged before any byte of the body is
        // read: the body is aborted unread, its connection with it.
        if let (Some(accepts), Some(declared)) = (accepts, &declared)
            && let Some(refused) = accepts.refused(sent.status, &typed(Some(declared), &[], "").0)
        {
            sent.body.abort().await;
            return Ok(unaccepted_fetched(
                hop.url.clone(),
                sent,
                observed_at,
                refused,
            ));
        }
        let codings: Vec<&str> = if sent.decoded {
            Vec::new()
        } else {
            sent.headers.all("content-encoding").collect()
        };
        let expected = content_length(&sent.headers);
        let sniffed = match (accepts, &declared) {
            (Some(accepts), None) => Some(accepts),
            _ => None,
        };
        let answered = (sent.status, expected);
        let reading = Reading {
            codings: &codings,
            sniffed,
            limits: &bounds.limits,
            keep,
        };
        let mut own_read = own.zip(declared.as_deref()).and_then(OwnRead::of);
        let read = read_body(&mut *sent.body, hop, answered, (reading, own_read.as_mut()))
            .await
            .map_err(|error| attach_cut_response_head(error, hop, &sent))?;
        let body = match read {
            Read::Whole(body) => body,
            Read::Refused(refused) => {
                sent.body.abort().await;
                return Ok(unaccepted_fetched(
                    hop.url.clone(),
                    sent,
                    observed_at,
                    refused,
                ));
            }
        };
        if decoding::still_compressed(declared.as_deref(), &body) {
            return Err(TransportFailure::ContentDecodingFailed.error(url).into());
        }
        sent.body.finish().await;
        let (text, pass) = own_read.map_or((None, None), |own_read| own_read.finish(&body));
        // An untyped body shorter than the sniffer reads is judged whole.
        let unaccepted = match (accepts, &declared) {
            (Some(accepts), None) => {
                accepts.refused(sent.status, &typed(None, &body, hop.url.path()).0)
            }
            _ => None,
        };
        Ok::<Fetched, FetchFailure>(Fetched {
            url: hop.url.clone(),
            status: sent.status,
            headers: sent.headers,
            body: if unaccepted.is_some() {
                Bytes::new()
            } else {
                body
            },
            unaccepted,
            certificate_exception: sent.certificate_exception,
            origin: sent.origin,
            observed_at,
            forwarded: sent.forwarded,
            text,
            pass,
        })
    };
    let result = Deadline::within(&bounds.navigation, clock, WaitedFor::NAVIGATION, whole)
        .await
        .map_err(FetchFailure::from)?;
    record_fetch_timeline(trace_ctx, transport.tier(), hop, clock, &result).await;
    result
}

fn active_fetch_trace<'a>(
    transport: &'a dyn Transport,
    clock: &Clock,
) -> Option<(&'a RunTrace, tokio::time::Instant)> {
    transport
        .run_trace()
        .filter(|trace| trace.is_timeline_active() && transport.tier() != FetchTier::Browser)
        .map(|trace| (trace, clock.now()))
}

/// Appends one non-browser fetch-tier `TimelineKind::Network` entry to
/// `trace` without touching browser-tier paths (ADRs 0031 and 0093).
async fn record_fetch_timeline(
    trace_ctx: Option<(&RunTrace, tokio::time::Instant)>,
    tier: FetchTier,
    hop: &Hop,
    clock: &Clock,
    result: &Result<Fetched, FetchFailure>,
) {
    let Some((trace, started)) = trace_ctx else {
        return;
    };
    let tier = tier.as_str().to_owned();
    let duration_ms = u64::try_from(clock.now().saturating_duration_since(started).as_millis())
        .unwrap_or(u64::MAX);
    let request_headers: Vec<(String, String)> = hop
        .headers
        .iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    let record = match result {
        Ok(fetched) => TimelineRecord {
            seq: 0,
            kind: TimelineKind::Network,
            timestamp: String::new(),
            page_id: None,
            name: Some("fetch".to_owned()),
            url: Some(fetched.url.to_string()),
            duration_ms: Some(duration_ms),
            outcome: Some(if fetched.unaccepted.is_some() {
                "unaccepted".to_owned()
            } else {
                "ok".to_owned()
            }),
            status: Some(fetched.status),
            method: Some(hop.method.as_str().to_owned()),
            level: Some(tier.clone()),
            message: None,
            network: Some(NetworkTraceDetail {
                resource_type: Some("document".to_owned()),
                mime_type: fetched.headers.get("content-type").map(str::to_owned),
                body_size: Some(u64::try_from(fetched.body.len()).unwrap_or(u64::MAX)),
                tier: Some(tier),
                request_headers,
                response_headers: fetched
                    .headers
                    .iter()
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect(),
            }),
            frame: None,
            dom_snapshot: None,
        },
        Err(failure) => TimelineRecord {
            seq: 0,
            kind: TimelineKind::Network,
            timestamp: String::new(),
            page_id: None,
            name: Some("fetch".to_owned()),
            url: Some(hop.url.to_string()),
            duration_ms: Some(duration_ms),
            outcome: Some(failure.error().code().to_owned()),
            status: None,
            method: Some(hop.method.as_str().to_owned()),
            level: Some(tier.clone()),
            message: None,
            network: Some(NetworkTraceDetail {
                resource_type: Some("document".to_owned()),
                mime_type: None,
                body_size: None,
                tier: Some(tier),
                request_headers,
                response_headers: Vec::new(),
            }),
            frame: None,
            dom_snapshot: None,
        },
    };
    trace.timeline_enqueue(record).await;
}

/// What reading an answer's body gave.
enum Read {
    /// The whole body, its codings decoded, or the bytes of it kept.
    Whole(Bytes),
    /// The type the sniffer gave its first bytes, which its Label does not
    /// take: the rest was left unread.
    Refused(String),
}

/// How an answer's body is read: under the codings its head lists, the
/// Label's types when the head named none, the Run's limits, and how much
/// of it is kept.
#[derive(Clone, Copy)]
struct Reading<'a> {
    /// The `Content-Encoding` fields' values, in order.
    codings: &'a [&'a str],
    /// The Label's types, when the answer named none.
    sniffed: Option<&'a Accepts>,
    /// `network.max_body_size`, which the bytes received never pass either.
    limits: &'a Limits,
    /// The most decoded bytes kept ([`FetchOptions::keep`]).
    keep: Option<usize>,
}

/// Reads the body of `hop`'s answer, `status`, as it arrives as `reading`
/// says, its `Content-Length` declaring `expected`, decoding its codings
/// with the engine's one decoder ([`Decoding`]) as its bytes arrive, and
/// its text and its untouched readers' pass with `own_read`, when it is a
/// crawl request's own document. The bytes received never pass
/// `network.max_body_size`, and a body kept for its first bytes stops once
/// they are decoded. With a type to sniff, the answer named no type: once
/// the sniffer's 1,024 bytes are decoded (`kMaxBytesToSniff`), a type the
/// Label refuses stops the read.
///
/// # Errors
///
/// `response_truncated` when the body breaks off or a compressed stream
/// stops before its end (ADR 0118); `navigation_failed` with
/// `net::ERR_CONTENT_DECODING_FAILED` as soon as the body shows it does
/// not decode; `response_limit_exceeded` once it passes a limit (ADR
/// 0067).
async fn read_body(
    body: &mut dyn Body,
    hop: &Hop,
    (status, expected): (u16, Option<u64>),
    (reading, mut own_read): (Reading<'_>, Option<&mut OwnRead>),
) -> Result<Read, CallError> {
    let url = hop.url.as_str();
    let Reading {
        codings,
        sniffed,
        limits,
        keep,
    } = reading;
    let mut sniffing = sniffed;
    let decoding = Decoding::new(url, codings.iter().copied(), *limits);
    let mut decoding = match keep {
        Some(keep) => decoding.keeping(keep),
        None => decoding,
    };
    let mut received = 0_usize;
    let failed = |failure, received| match failure {
        BodyFailure::Cut => truncated(url, received, expected),
        BodyFailure::Corrupt => TransportFailure::ContentDecodingFailed.error(url),
        BodyFailure::ZstdWindowTooBig => TransportFailure::ZstdWindowSizeTooBig.error(url),
        BodyFailure::Limit(exceeded) => exceeded.error(),
    };
    // Any transport failure once the head arrived cuts the body (ADR 0118),
    // except a browser-tier failure (such as content decoding or body limits)
    // reported while reading a paused browser-fetch body (issue 1632).
    while let Some(chunk) = body.chunk().await.map_err(|failure| match failure {
        TransportFailure::Browser(browser) => browser.0,
        TransportFailure::ContentDecodingFailed | TransportFailure::ZstdWindowSizeTooBig => {
            failure.error(url)
        }
        _ => truncated(url, received, expected),
    })? {
        received += chunk.len();
        limits
            .judge_decoded(url, u64::try_from(received).unwrap_or(u64::MAX), None)
            .map_err(|exceeded| exceeded.error())?;
        if let Err(failure) = decoding.push(&chunk) {
            if matches!(failure, BodyFailure::Cut) {
                body.truncated().await;
            }
            return Err(failed(failure, received));
        }
        if decoding.is_full() {
            break;
        }
        let decoded = decoding.decoded();
        if let Some(own_read) = own_read.as_deref_mut() {
            own_read.advance(decoded);
        }
        if let Some(accepts) = sniffing.filter(|_| decoded.len() >= MAX_BYTES_TO_SNIFF) {
            if let Some(refused) = accepts.refused(status, &typed(None, decoded, hop.url.path()).0)
            {
                return Ok(Read::Refused(refused));
            }
            // Judged and taken: the rest is read whole.
            sniffing = None;
        }
    }
    let body = match decoding.finish() {
        Ok(body) => body,
        Err(failure) => {
            if matches!(failure, BodyFailure::Cut) {
                body.truncated().await;
            }
            return Err(failed(failure, received));
        }
    };
    Ok(Read::Whole(Bytes::from(body)))
}

/// The length an answer's `Content-Length` declares, if it declares one.
fn content_length(headers: &Headers) -> Option<u64> {
    headers
        .get("content-length")
        .and_then(|value| value.trim().parse().ok())
}

/// `response_truncated` for the body of `url`, which broke off after
/// `received` bytes, as sent, of the `expected` its `Content-Length`
/// declared (ADR 0118): retryable, and never handed to a handler.
fn truncated(url: &str, received: usize, expected: Option<u64>) -> CallError {
    let received = u64::try_from(received).unwrap_or(u64::MAX);
    let of = expected.map_or_else(String::new, |expected| format!(" of {expected}"));
    CallError::new(
        &RESPONSE_TRUNCATED,
        format!("The body of {url} broke off after {received} bytes{of}."),
        &ResponseTruncatedDetails {
            url: url.to_owned(),
            received,
            expected,
        },
    )
}

/// Trusted response head metadata attached to a `response_truncated`
/// [`FetchFailure`] when a 429/502/503/504 body broke off, so Politeness
/// retains any trusted backoff and `Retry-After` on the answering domain while
/// the attempt still fails as a cut (ADR 0118; #4851).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutResponseHead {
    pub url: String,
    pub status: u16,
    pub retry_after: Option<String>,
    pub date: Option<String>,
    pub proxy_status: Option<String>,
    pub forwarded: bool,
}

#[derive(Clone, Debug)]
struct FetchFailureInner {
    error: CallError,
    transport: Option<TransportFailure>,
    cut_head: Option<CutResponseHead>,
}

/// A fetch that failed: the error its attempt ends with, written once
/// here, and the transport's failure when one made it, which says what
/// the hop met to whoever retries or paces on it, so no one reads the
/// error's details back (ADR 0127).
#[derive(Clone, Debug)]
pub struct FetchFailure(Box<FetchFailureInner>);

impl FetchFailure {
    /// The failure of a hop to `url` that `transport` gave no whole answer
    /// to, through `proxy` when its transport leaves through one.
    #[must_use]
    pub fn of(transport: TransportFailure, url: &str, proxy: Option<&Url>) -> Self {
        Self(Box::new(FetchFailureInner {
            error: transport.error_through(url, proxy),
            transport: Some(transport),
            cut_head: None,
        }))
    }

    /// The error the attempt ends with.
    #[must_use]
    pub fn error(&self) -> &CallError {
        &self.0.error
    }

    /// The error the attempt ends with, the failure given up.
    #[must_use]
    pub fn into_error(self) -> CallError {
        self.0.error
    }

    /// The transport's failure, when one made it: none for an answer the
    /// crawl refuses, a deadline or a limit.
    #[must_use]
    pub fn transport(&self) -> Option<&TransportFailure> {
        self.0.transport.as_ref()
    }

    /// Trusted head metadata of a cut 429/502/503/504 response, if this
    /// failure truncated one.
    #[must_use]
    pub fn cut_head(&self) -> Option<&CutResponseHead> {
        self.0.cut_head.as_ref()
    }

    /// Attaches trusted head metadata from a cut 429/502/503/504 response.
    #[must_use]
    pub fn with_cut_head(mut self, head: CutResponseHead) -> Self {
        self.0.cut_head = Some(head);
        self
    }
}

impl From<CallError> for FetchFailure {
    fn from(error: CallError) -> Self {
        Self(Box::new(FetchFailureInner {
            error,
            transport: None,
            cut_head: None,
        }))
    }
}

impl TransportFailure {
    /// [`TransportFailure::error`] for a hop that left through `proxy`: a
    /// failure of the proxy's own ends the attempt with the proxy's Error
    /// code, never `navigation_failed` (ADRs 0053 and 0017): a 407 with
    /// `proxy_auth_failed`, not retryable, and a tunnel it refused or a
    /// proxy that could not be reached with `proxy_unavailable`.
    fn error_through(&self, url: &str, proxy: Option<&Url>) -> CallError {
        let Some(proxy) = proxy else {
            return self.error(url);
        };
        let server = format!(
            "{}://{}{}",
            proxy.scheme(),
            proxy.host_str().unwrap_or_default(),
            proxy
                .port_or_known_default()
                .map(|port| format!(":{port}"))
                .unwrap_or_default()
        );
        match self {
            Self::ProxyAuthenticationRequired => CallError::new(
                &PROXY_AUTH_FAILED,
                format!(
                    "The proxy {server} answered `407 Proxy Authentication Required` to the fetch of {url}."
                ),
                &ProxyAuthFailedDetails {
                    proxy: server,
                    url: url.to_owned(),
                    username: Some(proxy.username().to_owned()).filter(|name| !name.is_empty()),
                },
            ),
            Self::TunnelRefused | Self::ProxyUnreachable => {
                let error = self.network_error();
                CallError::new(
                    &PROXY_UNAVAILABLE,
                    format!("The proxy {server} failed the fetch of {url}: {error}."),
                    &ProxyUnavailableDetails {
                        proxy: server,
                        url: Some(url.to_owned()),
                        error: Some(error.to_owned()),
                    },
                )
            }
            _ => self.error(url),
        }
    }
}

/// What reads a crawl request's own document as its decoded bytes arrive:
/// its text, and the readers' pass over the text handed out (issue 2188).
struct OwnRead {
    stream: Stream,
    /// Boxed: the read is held across the body's awaits, and each of the
    /// futures above a fetch, some holding several, would carry the pass.
    pass: Option<Box<UntouchedPass>>,
}

impl OwnRead {
    /// The read of `own`, of the type its head `declared`: none when that
    /// type is no HTML or XHTML.
    fn of((own, declared): (OwnDocument<'_>, &str)) -> Option<Self> {
        let (essence, charset) = content_type(declared);
        is_document(&essence).then(|| Self {
            stream: Stream::new(Kind::of(&essence), charset, own.encoding),
            pass: own.readers.and_then(UntouchedReaders::pass).map(Box::new),
        })
    }

    /// Reads `decoded`, the body decoded so far.
    fn advance(&mut self, decoded: &[u8]) {
        let Self { stream, pass } = self;
        stream.advance(decoded, &mut |text| {
            if let Some(pass) = pass.as_mut() {
                pass.write(text);
            }
        });
    }

    /// The text of `body`, the whole body decoded, and what the pass read
    /// of it; neither when the text is still to find.
    fn finish(self, body: &Bytes) -> (Option<Streamed>, Option<Passed>) {
        let Self { stream, mut pass } = self;
        let text = stream.finish(body, &mut |text| {
            if let Some(pass) = pass.as_mut() {
                pass.write(text);
            }
        });
        let passed = text.as_ref().and(pass).map(|pass| pass.end());
        (text, passed)
    }
}
