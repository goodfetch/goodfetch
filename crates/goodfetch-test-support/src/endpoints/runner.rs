//! `EndpointRunner` (ADR 0067): applies every row of a listener's column of
//! the committed endpoint table to that listener, one attempt per row,
//! asserts each answer, and checks each refusal in the listener's Audit log
//! through the product's verifier. It first tries the valid `hello` or
//! request, the positive control, so a listener that refuses everything,
//! or a wrong address, fails instead of passing every row. No row is ever
//! skipped: a row whose attempt cannot be built fails.
//!
//! Size: one concern, `EndpointRunner` executing every row of the committed
//! endpoint table and checking each protocol answer and Audit refusal.

use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

use serde_json::{Map, Value};

use super::connection::{ListenerAddress, ListenerTls};
use super::table::{EndpointTable, Expected, ListenerKind, Row, Rule, Transport};
use super::{http, http_proxy, json_rpc, websocket};

/// The method of the first message that is not a `hello`.
const NOT_HELLO: &str = "ping";
/// The foreign host a DNS-rebinding page's request names (RFC 2606).
const FOREIGN_HOST: &str = "foreign.invalid";
/// A foreign page's origin.
const FOREIGN_ORIGIN: &str = "https://foreign.invalid";
/// The ops listener's probes (ADR 0050).
const PROBES: [&str; 2] = ["/livez", "/readyz"];
/// The `hello` a JSON-RPC stream listener accepts, without its token: its
/// params, and the field of the params that carries the token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    params: Map<String, Value>,
    token_field: String,
}

impl Hello {
    /// A `hello` with these params, whose `token_field` the runner sets to
    /// each attempt's token.
    pub fn new(params: Map<String, Value>, token_field: impl Into<String>) -> Self {
        Self {
            params,
            token_field: token_field.into(),
        }
    }

    /// The first message: a call of `method` with the params and `token`.
    fn message(&self, method: &str, token: Option<&str>) -> Value {
        let mut params = self.params.clone();
        params.remove(&self.token_field);
        if let Some(token) = token {
            params.insert(self.token_field.clone(), Value::String(token.to_owned()));
        }
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
    }
}

/// The `open` a Live view channel accepts as its first message, without
/// its token: its other fields, such as the Session and the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    fields: Map<String, Value>,
}

impl Open {
    /// An `open` with these fields, whose `token` the runner sets to each
    /// attempt's token.
    pub fn new(fields: Map<String, Value>) -> Self {
        Self { fields }
    }

    /// The first message: a message of `kind` with the fields and `token`.
    fn message(&self, kind: &str, token: Option<&str>) -> Value {
        let mut message = self.fields.clone();
        message.remove(LIVE_VIEW_TOKEN);
        message.insert("kind".to_owned(), Value::String(kind.to_owned()));
        if let Some(token) = token {
            message.insert(LIVE_VIEW_TOKEN.to_owned(), Value::String(token.to_owned()));
        }
        Value::Object(message)
    }
}

/// The field of a Live view channel's `open` that carries the token.
const LIVE_VIEW_TOKEN: &str = "token";
/// The kind of the Live view's first message that is not an `open`.
const NOT_OPEN: &str = "acknowledge";

/// How the runner reaches a listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    /// A newline-delimited JSON-RPC stream that opens with `hello`.
    JsonRpc {
        /// Where it listens.
        address: ListenerAddress,
        /// The `hello` it accepts.
        hello: Hello,
    },
    /// An HTTP/1.1 listener on loopback TCP.
    Http {
        /// Where it listens.
        address: SocketAddr,
    },
    /// The Daemon's HTTP JSON-RPC listener (`POST /v1/rpc`, ADR 0027).
    HttpRpc {
        /// Where it listens.
        address: SocketAddr,
        /// The `Goodfetch-Protocol` header value (such as `"0.1"`).
        protocol: String,
        /// The `Goodfetch-Product` header value (`"collie"` or `"foxhound"`).
        product: String,
    },
    /// A `GET` route on the Daemon's HTTP listener (such as
    /// `GET /v1/runs/<run>/datasets/<dataset>/records?from=1&to=10`, ADR 0027).
    HttpGet {
        /// Where it listens.
        address: SocketAddr,
        /// The target path and query string.
        path: String,
        /// The `Goodfetch-Protocol` header value (such as `"0.1"`).
        protocol: String,
        /// The `Goodfetch-Product` header value (`"collie"` or `"foxhound"`).
        product: String,
    },
    /// A WebSocket listener on loopback TCP, whose valid handshake names
    /// `address` as its `Host` and `http://<address>` as its `Origin`, or
    /// over TLS its server name and port and `https://` with them, and
    /// whose first message is a `hello`.
    WebSocket {
        /// Where it listens.
        address: SocketAddr,
        /// The `hello` it accepts.
        hello: Hello,
    },
    /// An HTTP proxy on loopback TCP that tunnels to `target` for the
    /// `Proxy-Authorization: Basic` credentials of `username`, whose
    /// password is the token.
    HttpProxy {
        /// Where it listens.
        address: SocketAddr,
        /// The username of its credentials.
        username: String,
        /// The `host:port` the valid `CONNECT` tunnels to.
        target: String,
    },
    /// A Live view channel: a WebSocket at `path` on loopback TCP, whose
    /// valid handshake names `address` as its `Host` and `http://<address>`
    /// as its `Origin`, and whose first message is an `open`, answered by
    /// an `opened`.
    LiveView {
        /// Where it listens.
        address: SocketAddr,
        /// The channel's path.
        path: String,
        /// The `open` it accepts.
        open: Open,
    },
    /// A Daemon group's peer link on TCP (ADR 0055): mutual TLS 1.3 carrying
    /// newline-delimited JSON-RPC opened with `hello`.
    PeerLink {
        /// Where it listens.
        address: SocketAddr,
        /// The `hello` params it accepts (no token; authenticated by mTLS).
        hello: Map<String, Value>,
    },
    /// The MCP server's Streamable HTTP listener (`POST /mcp`, ADRs 0017 and
    /// 0070).
    McpHttp {
        /// Where it listens.
        address: SocketAddr,
    },
    /// A Lent page's scoped WebSocket CDP listener (ADRs 0017, 0067 and 0089),
    /// authenticating with `Authorization: Bearer <token>` on upgrade.
    LentWebSocket {
        /// Where it listens.
        address: SocketAddr,
        /// The WebSocket path (e.g. `/devtools/browser/<id>`).
        path: String,
    },
}

/// The listener under test, as a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    kind: ListenerKind,
    endpoint: Endpoint,
    token: String,
    /// The token each row that presents a token of its own presents.
    given: BTreeMap<Rule, String>,
    /// The client certificate and PKCS #8 key (DER) each mutual-TLS
    /// certificate rule presents.
    given_certificates: BTreeMap<Rule, (Vec<u8>, Vec<u8>)>,
    /// The TLS the listener terminates, if any, which every attempt but
    /// the `plain_where_tls_configured` row's opens.
    tls: Option<ListenerTls>,
}

impl Listener {
    /// A listener of `kind` at `endpoint` that accepts `token`.
    pub fn new(kind: ListenerKind, endpoint: Endpoint, token: impl Into<String>) -> Self {
        Self {
            kind,
            endpoint,
            token: token.into(),
            given: BTreeMap::new(),
            given_certificates: BTreeMap::new(),
            tls: None,
        }
    }

    /// The listener terminates `tls`: every attempt opens it, but the
    /// `plain_where_tls_configured` row's, which connects in plain.
    #[must_use]
    pub fn over_tls(mut self, tls: ListenerTls) -> Self {
        self.tls = Some(tls);
        self
    }

    /// The valid token of another listener, which the
    /// `token_from_another_listener` row presents.
    #[must_use]
    pub fn with_other_listener_token(self, token: impl Into<String>) -> Self {
        self.giving(Rule::TokenFromAnotherListener, token)
    }

    /// The token of the listener's earlier launch, which the
    /// `token_expired` row presents.
    #[must_use]
    pub fn with_expired_token(self, token: impl Into<String>) -> Self {
        self.giving(Rule::TokenExpired, token)
    }

    /// A token the listener took until it was replaced, which the
    /// `token_revoked` row presents.
    #[must_use]
    pub fn with_revoked_token(self, token: impl Into<String>) -> Self {
        self.giving(Rule::TokenRevoked, token)
    }

    /// A token of the same Daemon scoped to another listener or use, which
    /// the `token_scoped_elsewhere` row presents.
    #[must_use]
    pub fn with_scoped_elsewhere_token(self, token: impl Into<String>) -> Self {
        self.giving(Rule::TokenScopedElsewhere, token)
    }

    /// A certificate signed by another group's authority, which the
    /// `certificate_unknown_authority` row presents.
    #[must_use]
    pub fn with_unknown_authority_certificate(
        self,
        certificate: impl Into<Vec<u8>>,
        key: impl Into<Vec<u8>>,
    ) -> Self {
        self.giving_certificate(Rule::CertificateUnknownAuthority, certificate, key)
    }

    /// A revoked Group member certificate, which the `certificate_revoked`
    /// row presents.
    #[must_use]
    pub fn with_revoked_certificate(
        self,
        certificate: impl Into<Vec<u8>>,
        key: impl Into<Vec<u8>>,
    ) -> Self {
        self.giving_certificate(Rule::CertificateRevoked, certificate, key)
    }

    /// An expired Group member certificate, which the `certificate_expired`
    /// row presents.
    #[must_use]
    pub fn with_expired_certificate(
        self,
        certificate: impl Into<Vec<u8>>,
        key: impl Into<Vec<u8>>,
    ) -> Self {
        self.giving_certificate(Rule::CertificateExpired, certificate, key)
    }

    fn giving(mut self, rule: Rule, token: impl Into<String>) -> Self {
        self.given.insert(rule, token.into());
        self
    }

    fn giving_certificate(
        mut self,
        rule: Rule,
        certificate: impl Into<Vec<u8>>,
        key: impl Into<Vec<u8>>,
    ) -> Self {
        self.given_certificates
            .insert(rule, (certificate.into(), key.into()));
        self
    }
}

/// The product's reader of the listener's Audit log.
pub trait AuditVerifier {
    /// Whether the Audit log records the listener's refusal of `rule`'s
    /// attempt, asked once the listener has answered it.
    fn records(&mut self, listener: ListenerKind, rule: Rule) -> Result<bool, AuditUnreadable>;
}

impl<F> AuditVerifier for F
where
    F: FnMut(ListenerKind, Rule) -> Result<bool, AuditUnreadable>,
{
    fn records(&mut self, listener: ListenerKind, rule: Rule) -> Result<bool, AuditUnreadable> {
        self(listener, rule)
    }
}

/// The verifier could not read the Audit log.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the Audit log cannot be read: {message}")]
pub struct AuditUnreadable {
    message: String,
}

impl AuditUnreadable {
    /// Why the Audit log cannot be read.
    pub fn new(message: impl fmt::Display) -> Self {
        Self {
            message: message.to_string(),
        }
    }
}

/// What the listener did with an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Observed {
    /// A JSON-RPC stream listener replied with a `result`, or a Live view
    /// channel with `opened`.
    Replied,
    /// The listener closed the connection without answering.
    Closed,
    /// The listener neither answered nor closed before the deadline.
    StayedOpen,
    /// An HTTP listener answered with this status and body length.
    Answered {
        /// The status.
        status: u16,
        /// The body's length in bytes.
        body_length: usize,
    },
    /// The listener refused a post-`hello` request with `setup_required`.
    SetupRequired,
    /// The answer was no JSON-RPC line or HTTP response.
    Malformed,
    /// The runner could not reach the listener.
    Unreachable {
        /// The connection's error.
        error: std::io::ErrorKind,
    },
}

impl Observed {
    /// Whether this answer is the cell's.
    fn meets(self, expected: Expected) -> bool {
        match (expected, self) {
            (Expected::Closed, Self::Closed) | (Expected::SetupRequired, Self::SetupRequired) => {
                true
            }
            (
                Expected::Status { status },
                Self::Answered {
                    status: observed, ..
                },
            ) => observed == status,
            (Expected::StatusOnly, Self::Answered { body_length, .. }) => body_length == 0,
            (Expected::Accepted, observed) => observed.accepts(),
            (Expected::Challenge, Self::Answered { status, .. }) => status == 407,
            _ => false,
        }
    }

    /// Whether this answer accepts the valid `hello` or request.
    fn accepts(self) -> bool {
        match self {
            Self::Replied => true,
            Self::Answered { status, .. } => (200..300).contains(&status),
            _ => false,
        }
    }
}

/// Why a row failed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Failure {
    /// The listener's answer is not the cell's.
    Unexpected {
        /// The cell.
        expected: Expected,
        /// What the listener did.
        observed: Observed,
    },
    /// The listener refused, but its Audit log does not record it.
    NotAudited,
    /// The verifier could not read the Audit log.
    AuditUnreadable {
        /// Why.
        message: String,
    },
    /// The row presents a token of its own, such as another listener's or
    /// an expired one, which the listener's description lacks.
    TokenNotGiven,
    /// The row connects in plain where the listener terminates TLS, which
    /// the listener's description does not say it does.
    TlsNotGiven,
    /// The row presents a client certificate of its own, which the listener's
    /// description lacks.
    CertificateNotGiven,
}

/// A row the listener failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowFailure {
    /// The row's rule.
    pub rule: Rule,
    /// Why it failed.
    pub failure: Failure,
}

/// Why a listener fails the endpoint table.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EndpointRunError {
    /// The listener's endpoint is not its kind's transport.
    #[error("{listener:?} is described with another kind's transport")]
    TransportMismatch {
        /// The listener's kind.
        listener: ListenerKind,
    },
    /// The listener did not accept the valid `hello` or request.
    #[error("the listener did not accept the valid hello or request: {observed:?}")]
    ControlRefused {
        /// What it did.
        observed: Observed,
    },
    /// No row of the listener's column cites the advisory.
    #[error("no row of {listener:?}'s column cites {advisory}")]
    NoRowCites {
        /// The listener's kind.
        listener: ListenerKind,
        /// The advisory.
        advisory: String,
    },
    /// Rows the listener failed.
    #[error("the listener failed {} rows of the endpoint table: {failures:?}", failures.len())]
    Rows {
        /// Each failed row, in the table's order.
        failures: Vec<RowFailure>,
    },
}

/// Applies the committed endpoint table to listeners, checking refusals
/// through `A`, the product's Audit log verifier.
pub struct EndpointRunner<A> {
    table: EndpointTable,
    audit: A,
}

impl<A: AuditVerifier> EndpointRunner<A> {
    /// A runner over the committed table.
    pub fn new(audit: A) -> Self {
        Self {
            table: EndpointTable::committed(),
            audit,
        }
    }

    /// Applies every row of `listener`'s column to it.
    pub fn run(&mut self, listener: &Listener) -> Result<(), EndpointRunError> {
        self.run_rows(listener, |_| true)
    }

    /// Applies the rows of `listener`'s column that cite `advisory`, such
    /// as `CVE-2025-49596`: its regression test. A column with no such row
    /// fails rather than passing nothing.
    pub fn run_advisory(
        &mut self,
        listener: &Listener,
        advisory: &str,
    ) -> Result<(), EndpointRunError> {
        let cited = |row: &Row| row.advisories.iter().any(|cited| cited == advisory);
        if !self
            .table
            .rules
            .values()
            .any(|row| cited(row) && row.listeners.contains_key(&listener.kind))
        {
            return Err(EndpointRunError::NoRowCites {
                listener: listener.kind,
                advisory: advisory.to_owned(),
            });
        }
        self.run_rows(listener, cited)
    }

    fn run_rows(
        &mut self,
        listener: &Listener,
        chosen: impl Fn(&Row) -> bool,
    ) -> Result<(), EndpointRunError> {
        let reach = reach_of(listener)?;
        let single_attach = matches!(reach, Reach::LentWebSocket { .. });
        if !single_attach {
            let control = reach.attempt(&listener.token, Attempt::Valid, listener.tls.as_ref());
            if !control.accepts() {
                return Err(EndpointRunError::ControlRefused { observed: control });
            }
        }
        let mut failures = Vec::new();
        for (&rule, row) in &self.table.rules {
            let Some(&expected) = row.listeners.get(&listener.kind) else {
                continue;
            };
            if !chosen(row) {
                continue;
            }
            if let Some(failure) = apply(&mut self.audit, listener, &reach, rule, expected) {
                failures.push(RowFailure { rule, failure });
            }
        }
        if single_attach {
            let control = reach.attempt(&listener.token, Attempt::Valid, listener.tls.as_ref());
            if !control.accepts() {
                return Err(EndpointRunError::ControlRefused { observed: control });
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(EndpointRunError::Rows { failures })
        }
    }
}

fn reach_of(listener: &Listener) -> Result<Reach<'_>, EndpointRunError> {
    match (&listener.endpoint, listener.kind.transport()) {
        (Endpoint::JsonRpc { address, hello }, Transport::JsonRpcStream) => {
            Ok(Reach::JsonRpc { address, hello })
        }
        (Endpoint::Http { address }, Transport::Http { protected_path }) => Ok(Reach::Http {
            address: *address,
            protected_path,
        }),
        (
            Endpoint::HttpRpc {
                address,
                protocol,
                product,
            },
            Transport::HttpRpc { path },
        ) => Ok(Reach::HttpRpc {
            address: *address,
            path,
            protocol,
            product,
        }),
        (
            Endpoint::HttpGet {
                address,
                path,
                protocol,
                product,
            },
            Transport::HttpRpc { .. },
        ) => Ok(Reach::HttpGet {
            address: *address,
            path,
            protocol,
            product,
        }),
        (Endpoint::WebSocket { address, hello }, Transport::WebSocket) => Ok(Reach::WebSocket {
            address: *address,
            hello,
        }),
        (
            Endpoint::HttpProxy {
                address,
                username,
                target,
            },
            Transport::HttpProxy,
        ) => Ok(Reach::HttpProxy(ProxyReach {
            address: *address,
            username,
            target,
        })),
        (
            Endpoint::LiveView {
                address,
                path,
                open,
            },
            Transport::LiveViewChannel,
        ) => Ok(Reach::LiveView {
            address: *address,
            path,
            open,
        }),
        (Endpoint::PeerLink { address, hello }, Transport::PeerMutualTls) => Ok(Reach::PeerLink {
            address: *address,
            hello,
        }),
        (Endpoint::McpHttp { address }, Transport::McpHttp { path }) => Ok(Reach::McpHttp {
            address: *address,
            path,
        }),
        (Endpoint::LentWebSocket { address, path }, Transport::LentWebSocket) => {
            Ok(Reach::LentWebSocket {
                address: *address,
                path,
            })
        }
        _ => Err(EndpointRunError::TransportMismatch {
            listener: listener.kind,
        }),
    }
}

/// Tries `rule`'s attempt on `listener`, and checks a refusal through
/// `audit`.
fn apply(
    audit: &mut impl AuditVerifier,
    listener: &Listener,
    reach: &Reach<'_>,
    rule: Rule,
    expected: Expected,
) -> Option<Failure> {
    let token = listener.token.as_str();
    let tls = listener.tls.as_ref();
    let observed = match rule {
        Rule::TokenMissing => reach.attempt(token, Attempt::Token(None), tls),
        Rule::TokenWrong => reach.attempt(token, Attempt::Token(Some(&wrong_token(token))), tls),
        Rule::TokenFromAnotherListener
        | Rule::TokenExpired
        | Rule::TokenRevoked
        | Rule::TokenScopedElsewhere => {
            let Some(given) = listener.given.get(&rule) else {
                return Some(Failure::TokenNotGiven);
            };
            reach.attempt(token, Attempt::Given(given), tls)
        }
        Rule::TokenInQueryString => reach.attempt(token, Attempt::TokenInQuery, tls),
        Rule::HostForeign => reach.attempt(token, Attempt::ForeignHost, tls),
        Rule::OriginForeign => reach.attempt(token, Attempt::ForeignOrigin, tls),
        Rule::OriginMissing => reach.attempt(token, Attempt::NoOrigin, tls),
        Rule::OriginMissingWithoutHeaderToken => reach.attempt(token, Attempt::TokenInCookie, tls),
        Rule::HelloNotFirst => reach.attempt(token, Attempt::NotHello, tls),
        Rule::PlainWhereTlsConfigured => {
            if tls.is_none() {
                return Some(Failure::TlsNotGiven);
            }
            reach.attempt(token, Attempt::Valid, None)
        }
        Rule::CertificateUnknownAuthority | Rule::CertificateRevoked | Rule::CertificateExpired => {
            let Some(base_tls) = tls else {
                return Some(Failure::TlsNotGiven);
            };
            let Some((cert, key)) = listener.given_certificates.get(&rule) else {
                return Some(Failure::CertificateNotGiven);
            };
            let presented = base_tls
                .clone()
                .with_client_certificate(cert.clone(), key.clone());
            reach.attempt(token, Attempt::Valid, Some(&presented))
        }
        Rule::ProbesAnswerStatusOnly => {
            return PROBES
                .iter()
                .map(|path| reach.attempt(token, Attempt::Probe(path), tls))
                .find(|observed| !observed.meets(expected))
                .map(|observed| Failure::Unexpected { expected, observed });
        }
        Rule::SetupRequired => reach.attempt(token, Attempt::BeforeSetup, tls),
    };
    if !observed.meets(expected) {
        return Some(Failure::Unexpected { expected, observed });
    }
    if !expected.is_refusal() {
        return None;
    }
    match audit.records(listener.kind, rule) {
        Ok(true) => None,
        Ok(false) => Some(Failure::NotAudited),
        Err(error) => Some(Failure::AuditUnreadable {
            message: error.message,
        }),
    }
}

/// One attempt on a listener.
#[derive(Clone, Copy)]
enum Attempt<'a> {
    /// The valid `hello` or request.
    Valid,
    /// The valid message or request with this token, or none.
    Token(Option<&'a str>),
    /// The valid message or request with a token the listener's
    /// description gives a row: another listener's, an expired, a revoked
    /// or an out-of-scope one.
    Given(&'a str),
    /// An HTTP request carrying the valid token in its query string only.
    TokenInQuery,
    /// An HTTP request with the valid token and a foreign `Host`.
    ForeignHost,
    /// An HTTP request or WebSocket handshake with the valid token and a
    /// foreign `Origin`.
    ForeignOrigin,
    /// A WebSocket handshake or a request without an `Origin`, then the
    /// valid `hello`, or with the valid header token.
    NoOrigin,
    /// An HTTP request without an `Origin` whose valid token is only a
    /// cookie.
    TokenInCookie,
    /// A first message with the valid token that is no `hello`.
    NotHello,
    /// A request without a token for one of the ops listener's probes.
    Probe(&'a str),
    /// A post-`hello` request sent to an Exposed Daemon before setup.
    BeforeSetup,
}

/// A listener's endpoint, with what its kind's transport adds.
enum Reach<'a> {
    JsonRpc {
        address: &'a ListenerAddress,
        hello: &'a Hello,
    },
    Http {
        address: SocketAddr,
        protected_path: &'static str,
    },
    HttpRpc {
        address: SocketAddr,
        path: &'static str,
        protocol: &'a str,
        product: &'a str,
    },
    HttpGet {
        address: SocketAddr,
        path: &'a str,
        protocol: &'a str,
        product: &'a str,
    },
    WebSocket {
        address: SocketAddr,
        hello: &'a Hello,
    },
    HttpProxy(ProxyReach<'a>),
    LiveView {
        address: SocketAddr,
        path: &'a str,
        open: &'a Open,
    },
    PeerLink {
        address: SocketAddr,
        hello: &'a Map<String, Value>,
    },
    McpHttp {
        address: SocketAddr,
        path: &'static str,
    },
    LentWebSocket {
        address: SocketAddr,
        path: &'a str,
    },
}

/// An HTTP proxy, and the `CONNECT` target and username of its valid
/// attempt.
struct ProxyReach<'a> {
    address: SocketAddr,
    username: &'a str,
    target: &'a str,
}

impl Reach<'_> {
    /// Tries `attempt` on a listener whose valid token is `token`, over
    /// `tls` if any. The table's check keeps each rule to the transports
    /// that can carry its attempt, so an attempt a transport cannot carry
    /// is never asked for.
    fn attempt(&self, token: &str, attempt: Attempt<'_>, tls: Option<&ListenerTls>) -> Observed {
        match self {
            Self::JsonRpc { address, hello } => {
                json_rpc_attempt(address, hello, token, attempt, tls)
            }
            Self::WebSocket { address, hello } => websocket_attempt(
                (*address, tls),
                "/",
                token,
                attempt,
                |token| hello.message("hello", token),
                &hello.message(NOT_HELLO, Some(token)),
                |answer| answer.get("result").is_some(),
            ),
            Self::LiveView {
                address,
                path,
                open,
            } => websocket_attempt(
                (*address, tls),
                path,
                token,
                attempt,
                |token| open.message("open", token),
                &open.message(NOT_OPEN, Some(token)),
                |answer| answer.get("kind").and_then(Value::as_str) == Some("opened"),
            ),
            Self::PeerLink { address, hello } => peer_link_attempt(*address, hello, attempt, tls),
            Self::HttpProxy(reach) => reach.attempt(token, attempt, tls),
            Self::Http {
                address,
                protected_path,
            } => http_attempt(
                (*address, tls),
                "GET",
                protected_path,
                &[],
                None,
                token,
                attempt,
            ),
            Self::HttpRpc {
                address,
                path,
                protocol,
                product,
            } => http_attempt(
                (*address, tls),
                "POST",
                path,
                &[
                    ("Goodfetch-Protocol", protocol),
                    ("Goodfetch-Product", product),
                    ("Goodfetch-Form", "catalog"),
                ],
                Some(r#"{"jsonrpc":"2.0","id":1,"method":"engine.info","params":{}}"#),
                token,
                attempt,
            ),
            Self::HttpGet {
                address,
                path,
                protocol,
                product,
            } => http_attempt(
                (*address, tls),
                "GET",
                path,
                &[
                    ("Goodfetch-Protocol", protocol),
                    ("Goodfetch-Product", product),
                    ("Goodfetch-Form", "catalog"),
                ],
                None,
                token,
                attempt,
            ),
            Self::McpHttp { address, path } => http_attempt(
                (*address, tls),
                "POST",
                path,
                &[("Accept", "application/json, text/event-stream")],
                Some(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"endpoint-runner","version":"0.1.0"}}}"#,
                ),
                token,
                attempt,
            ),
            Self::LentWebSocket { address, path } => {
                lent_websocket_attempt((*address, tls), path, token, attempt)
            }
        }
    }
}

fn json_rpc_attempt(
    address: &ListenerAddress,
    hello: &Hello,
    token: &str,
    attempt: Attempt<'_>,
    tls: Option<&ListenerTls>,
) -> Observed {
    if matches!(attempt, Attempt::BeforeSetup) {
        let follow_up = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "daemon.status",
            "params": {},
        });
        return json_rpc::attempt_after_hello(
            address,
            tls,
            &hello.message("hello", Some(token)),
            &follow_up,
        );
    }
    let message = match attempt {
        Attempt::Token(token) => hello.message("hello", token),
        Attempt::Given(token) => hello.message("hello", Some(token)),
        Attempt::NotHello => hello.message(NOT_HELLO, Some(token)),
        Attempt::Valid
        | Attempt::TokenInQuery
        | Attempt::ForeignHost
        | Attempt::ForeignOrigin
        | Attempt::NoOrigin
        | Attempt::Probe(_)
        | Attempt::TokenInCookie
        | Attempt::BeforeSetup => hello.message("hello", Some(token)),
    };
    json_rpc::attempt(address, tls, &message)
}

fn peer_link_attempt(
    address: SocketAddr,
    hello: &Map<String, Value>,
    attempt: Attempt<'_>,
    tls: Option<&ListenerTls>,
) -> Observed {
    let method = match attempt {
        Attempt::NotHello => NOT_HELLO,
        _ => "hello",
    };
    let message = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": hello,
    });
    json_rpc::attempt(&ListenerAddress::Tcp(address), tls, &message)
}

fn http_attempt(
    (address, tls): (SocketAddr, Option<&ListenerTls>),
    method: &str,
    protected_path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
    token: &str,
    attempt: Attempt<'_>,
) -> Observed {
    let authority = authority(address, tls);
    let cookie = format!("token={token}");
    let mut request = http::Request {
        method,
        target: protected_path.to_owned(),
        host: &authority,
        bearer: Some(token),
        origin: None,
        cookie: None,
        extra_headers,
        body,
    };
    match attempt {
        Attempt::Valid | Attempt::NotHello | Attempt::NoOrigin | Attempt::BeforeSetup => {}
        Attempt::TokenInCookie => {
            request.bearer = None;
            request.cookie = Some(&cookie);
        }
        Attempt::Token(token) => request.bearer = token,
        Attempt::Given(token) => request.bearer = Some(token),
        Attempt::TokenInQuery => {
            let sep = if protected_path.contains('?') {
                '&'
            } else {
                '?'
            };
            request.target = format!(
                "{protected_path}{sep}access_token={}",
                percent_encoded(token)
            );
            request.bearer = None;
        }
        Attempt::ForeignHost => request.host = FOREIGN_HOST,
        Attempt::ForeignOrigin => request.origin = Some(FOREIGN_ORIGIN),
        Attempt::Probe(path) => {
            path.clone_into(&mut request.target);
            request.bearer = None;
        }
    }
    http::attempt(address, tls, &request)
}

/// Tries `attempt` on a WebSocket at `path` of `address`, over `tls` if
/// any, whose valid token is `token`: `first` builds its first message with a token or none,
/// `not_first` is a first message of another kind, and `replied` tells
/// the answer that accepts the valid one.
fn websocket_attempt(
    (address, tls): (SocketAddr, Option<&ListenerTls>),
    path: &str,
    token: &str,
    attempt: Attempt<'_>,
    first: impl Fn(Option<&str>) -> Value,
    not_first: &Value,
    replied: fn(&Value) -> bool,
) -> Observed {
    let authority = authority(address, tls);
    let origin = if tls.is_some() {
        format!("https://{authority}")
    } else {
        format!("http://{authority}")
    };
    let mut handshake = websocket::Handshake {
        target: path.to_owned(),
        host: &authority,
        origin: Some(&origin),
        bearer: None,
    };
    let mut message = first(Some(token));
    if matches!(attempt, Attempt::BeforeSetup) {
        let follow_up = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "daemon.status",
            "params": {},
        });
        return websocket::attempt_after_hello(
            address, tls, &handshake, &message, &follow_up, replied,
        );
    }
    match attempt {
        Attempt::Valid | Attempt::Probe(_) | Attempt::TokenInCookie | Attempt::BeforeSetup => {}
        Attempt::Token(token) => message = first(token),
        Attempt::Given(token) => message = first(Some(token)),
        Attempt::TokenInQuery => {
            handshake.target = format!("{path}?access_token={}", percent_encoded(token));
            message = first(None);
        }
        Attempt::ForeignHost => handshake.host = FOREIGN_HOST,
        Attempt::ForeignOrigin => handshake.origin = Some(FOREIGN_ORIGIN),
        Attempt::NoOrigin => handshake.origin = None,
        Attempt::NotHello => message = not_first.clone(),
    }
    websocket::attempt(address, tls, &handshake, &message, replied)
}

/// Tries `attempt` on a Lent page's WebSocket CDP listener, which checks
/// `Host`, `Origin`, and `Authorization: Bearer <token>` on upgrade.
fn lent_websocket_attempt(
    (address, tls): (SocketAddr, Option<&ListenerTls>),
    path: &str,
    token: &str,
    attempt: Attempt<'_>,
) -> Observed {
    let authority = authority(address, tls);
    let mut handshake = websocket::Handshake {
        target: path.to_owned(),
        host: &authority,
        origin: None,
        bearer: Some(token),
    };
    match attempt {
        Attempt::Valid
        | Attempt::NotHello
        | Attempt::NoOrigin
        | Attempt::Probe(_)
        | Attempt::TokenInCookie
        | Attempt::BeforeSetup => {}
        Attempt::Token(token) => handshake.bearer = token,
        Attempt::Given(token) => handshake.bearer = Some(token),
        Attempt::TokenInQuery => {
            handshake.target = format!("{path}?access_token={}", percent_encoded(token));
            handshake.bearer = None;
        }
        Attempt::ForeignHost => handshake.host = FOREIGN_HOST,
        Attempt::ForeignOrigin => handshake.origin = Some(FOREIGN_ORIGIN),
    }
    let message = serde_json::json!({
        "id": 1,
        "method": "Browser.getVersion",
        "params": {},
    });
    websocket::attempt(address, tls, &handshake, &message, |answer| {
        answer.get("result").is_some()
    })
}

/// The authority a Client names the listener at `address` by: the address,
/// or over `tls` the server name with its port.
fn authority(address: SocketAddr, tls: Option<&ListenerTls>) -> String {
    match tls {
        Some(tls) => format!("{}:{}", tls.server_name(), address.port()),
        None => address.to_string(),
    }
}

impl ProxyReach<'_> {
    /// Tries `attempt` with the valid password `token`, over `tls` if any.
    fn attempt(&self, token: &str, attempt: Attempt<'_>, tls: Option<&ListenerTls>) -> Observed {
        let password = match attempt {
            Attempt::Token(token) => token,
            Attempt::Given(token) => Some(token),
            Attempt::Valid
            | Attempt::TokenInQuery
            | Attempt::ForeignHost
            | Attempt::ForeignOrigin
            | Attempt::NoOrigin
            | Attempt::TokenInCookie
            | Attempt::NotHello
            | Attempt::Probe(_)
            | Attempt::BeforeSetup => Some(token),
        };
        http_proxy::attempt(
            self.address,
            tls,
            self.target,
            password.map(|password| (self.username, password)),
        )
    }
}

/// A token of the same length and alphabet as `token` that differs from it
/// in every letter and digit.
fn wrong_token(token: &str) -> String {
    let wrong: String = token
        .chars()
        .map(|character| match character {
            '9' => '0',
            'z' => 'a',
            'Z' => 'A',
            '0'..='8' | 'a'..='y' | 'A'..='Y' => {
                char::from_u32(u32::from(character) + 1).unwrap_or(character)
            }
            other => other,
        })
        .collect();
    if wrong == token {
        format!("{token}x")
    } else {
        wrong
    }
}

/// `value` with every byte outside RFC 3986's unreserved set
/// percent-encoded.
fn percent_encoded(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}
