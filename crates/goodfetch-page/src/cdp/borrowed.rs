//! A Borrowed browser's connection through its `cdp_url` (ADRs 0056 and
//! 0115): the address is resolved by the engine, through the Run's
//! `network.resolve` mapping, and judged by ADR 0056's address rules before
//! any connection, which reaches only the addresses judged; `http(s)://`
//! endpoints probe `GET /json/version` (re-judging the returned
//! `webSocketDebuggerUrl`), `ws(s)://` endpoints upgrade with any resolved
//! `headers` Secret references over the engine's `Trust`, and each failure
//! raises ADR 0115's code per remedy (`cdp_url_not_allowed`,
//! `cdp_url_unreachable`, `cdp_url_unauthorized`, `cdp_url_not_browser`, or
//! `deadline_exceeded`). The connection ends with the Session or Run, and
//! only the engine's own connection closes: a Borrowed browser is never
//! closed.
//!
//! Size: one concern — ADR 0060 isolates every Borrowed browser's outbound
//! TCP/TLS socket, `/json/version` HTTP probe, WebSocket upgrade, and
//! NUL-framed CDP bridge inside `cdp::borrowed` alone under one
//! `clippy::disallowed_types` expectation.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use crate::browser_run::BrowserRun;
use data_encoding::BASE64;
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use goodfetch_cdp::{CommandLog, Connection, Framer, MAX_FRAME};
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::CallError;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::deadline::Deadline;
use goodfetch_engine::dns::HostMapping;
use goodfetch_engine::egress::{
    CdpUrlOrigin, EndpointPolicy, Policy, cdp_url_address, judge_cdp_url,
};
use goodfetch_engine::http_client;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::secrets::{Purpose, secret_error};
use goodfetch_engine::settings::{Resolved, RunSettings};
use goodfetch_engine::tls::Trust;
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, DeadlineExceededDetails, WaitedFor};
use goodfetch_protocol::page::cdp_url::{
    CDP_URL_NOT_BROWSER, CDP_URL_UNAUTHORIZED, CDP_URL_UNREACHABLE, CdpUrlConnectFailure,
    CdpUrlNotBrowserDetails, CdpUrlUnauthorizedDetails, CdpUrlUnreachableDetails,
};
use goodfetch_protocol::page::{BROWSER_LAUNCH_FAILED, BrowserLaunchFailedDetails};
use goodfetch_protocol::secret_reference::SecretReference;
use goodfetch_protocol::settings::{
    SESSION_SOURCE, SETTING_INVALID, SettingInvalidDetails, SettingsLayer, TIMEOUT_LAUNCH,
};
use secrecy::zeroize::Zeroizing;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::io::{
    AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream, ReadBuf,
};
use tokio::time::Instant;
use tokio_rustls::client::TlsStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::{HeaderName, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};

/// How many bytes the engine's end and the bridge buffer between them.
const BUFFER: usize = 1024 * 1024;

/// Maximum bytes read from a `/json/version` or HTTP probe response.
const MAX_HTTP_RESPONSE: usize = 256 * 1024;

/// Supported CDP schemes.
const HTTP: &str = "http";
const HTTPS: &str = "https";
const WEBSOCKET: &str = "ws";
const WEBSOCKET_TLS: &str = "wss";

/// A `cdp_url` and who gave it.
#[derive(Clone, Debug)]
pub(crate) struct CdpUrl {
    /// The address, as given.
    pub(crate) url: String,
    /// Headers its connection sends, each value a Secret reference.
    pub(crate) headers: BTreeMap<String, String>,
    /// Who gave it.
    pub(crate) origin: CdpUrlOrigin,
    /// Whether the engine alone drives the browser (ADR 0056).
    pub(crate) exclusive: bool,
}

/// A parsed `cdp_url` endpoint ready for DNS lookup, TLS, and HTTP/WS framing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedEndpoint {
    pub(crate) tls: bool,
    pub(crate) is_http: bool,
    pub(crate) host: String,
    pub(crate) host_header: String,
    pub(crate) port: u16,
    pub(crate) path: String,
    pub(crate) path_and_query: String,
}

impl CdpUrl {
    /// The address as details and messages name it, without its query or
    /// credentials.
    pub(crate) fn address(&self) -> String {
        cdp_url_address(&self.url)
    }

    /// Parses `self.url` as an `http(s)://` or `ws(s)://` endpoint.
    pub(crate) fn parse_endpoint(&self) -> Option<ParsedEndpoint> {
        parse_endpoint(&self.url)
    }

    /// The host and port the engine reaches it at.
    pub(crate) fn host_and_port(&self) -> Option<(String, u16)> {
        let parsed = self.parse_endpoint()?;
        Some((parsed.host, parsed.port))
    }

    /// Whether this `cdp_url` names a single already-running browser instance
    /// (`/devtools/browser/<id>`) rather than a provider endpoint that creates
    /// a browser per Session (ADRs 0053, 0056, 0088).
    pub(crate) fn is_browser_instance(&self) -> bool {
        self.parse_endpoint()
            .is_some_and(|ep| ep.path.starts_with("/devtools/browser/"))
    }
}

/// Parses `raw` as an `http://`, `https://`, `ws://`, or `wss://` endpoint.
pub(crate) fn parse_endpoint(raw: &str) -> Option<ParsedEndpoint> {
    let parsed = Url::parse(raw).ok()?;
    let (tls, is_http, default_port) = match parsed.scheme() {
        HTTP => (false, true, 80),
        HTTPS => (true, true, 443),
        WEBSOCKET => (false, false, 80),
        WEBSOCKET_TLS => (true, false, 443),
        _ => return None,
    };
    let (host, host_for_header) = match parsed.host()? {
        Host::Ipv6(ip) => (ip.to_string(), format!("[{ip}]")),
        host => {
            let text = host.to_string();
            (text.clone(), text)
        }
    };
    let port = parsed.port_or_known_default().unwrap_or(default_port);
    let host_header = if port == default_port {
        host_for_header
    } else {
        format!("{host_for_header}:{port}")
    };
    let path = parsed.path().to_owned();
    let mut path_and_query = if path.is_empty() {
        "/".to_owned()
    } else {
        path.clone()
    };
    if let Some(query) = parsed.query() {
        path_and_query.push('?');
        path_and_query.push_str(query);
    }
    Some(ParsedEndpoint {
        tls,
        is_http,
        host,
        host_header,
        port,
        path,
        path_and_query,
    })
}

/// The `network.resolve` mapping of `settings`.
pub(crate) fn resolve_of(settings: Option<&Resolved>) -> HostMapping {
    settings.map(HostMapping::of).unwrap_or_default()
}

/// Stream transport supporting plain TCP and TLS over the engine's [`Trust`].
#[expect(
    clippy::disallowed_types,
    reason = "holds the TCP/TLS stream to a Borrowed browser (ADRs 0056 and 0060)"
)]
enum Transport {
    Plain(tokio::net::TcpStream),
    Tls(Box<TlsStream<tokio::net::TcpStream>>),
}

impl AsyncRead for Transport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

/// Result of a failed [`connect`] call distinguishing provider HTTP 429
/// refusals (which lower the learned cloud-browser provider ceiling) from
/// other probe errors.
pub(crate) enum ConnectError {
    TooManyRequests(CallError),
    Other(CallError),
}

impl ConnectError {
    pub(crate) fn into_error(self) -> CallError {
        match self {
            Self::TooManyRequests(err) | Self::Other(err) => err,
        }
    }
}

/// Information retained from a successful WebSocket connection so target
/// verification can look up `/json/version` on the same validated addresses if
/// the endpoint turns out to be a `page`/`node`/`worker` target or an
/// unsupported product.
pub(crate) struct VersionProbeTarget {
    addresses: Vec<SocketAddr>,
    host: String,
    host_header: String,
    resolved_headers: Vec<(String, SecretString)>,
    trust: Option<Trust>,
    deadline_at: Instant,
}

/// Output of [`connect`]: the bridged CDP [`Connection`] plus probe context
/// for post-upgrade browser/target verification.
pub(crate) struct ConnectedBorrowed {
    pub(crate) connection: Connection,
    pub(crate) ws_address: String,
    pub(crate) ws_path: String,
    pub(crate) deadline: Deadline,
    pub(crate) started: Instant,
    pub(crate) probe_target: VersionProbeTarget,
}

/// Validates `cdp_url` against ADR 0056's address rules before connecting or
/// waiting on a Human pause approval: parses its host/port, resolves its
/// addresses through `network.resolve`, and judges them with `judge_cdp_url`.
pub(crate) async fn validate_cdp_url(
    run: &BrowserRun,
    cdp_url: &CdpUrl,
) -> Result<Vec<SocketAddr>, CallError> {
    let endpoint = cdp_url
        .parse_endpoint()
        .ok_or_else(|| invalid_cdp_url(cdp_url))?;
    validate_endpoint(run, &cdp_url.url, cdp_url.origin, &endpoint).await
}

async fn validate_endpoint(
    run: &BrowserRun,
    raw_url: &str,
    origin: CdpUrlOrigin,
    endpoint: &ParsedEndpoint,
) -> Result<Vec<SocketAddr>, CallError> {
    let address = cdp_url_address(raw_url);
    let settings = run.identity.settings().map(RunSettings::resolved);
    let addresses = http_client::lookup(&endpoint.host, endpoint.port, &resolve_of(settings))
        .await
        .map_err(|_| {
            unreachable(
                &address,
                origin.layer,
                CdpUrlConnectFailure::NameNotResolved,
                "its host has no address",
            )
        })?;
    // Its private ranges are the ones a `cdp_url` a page can reach may use.
    let policy = Policy::of_optional(settings).map_err(|invalid| invalid.into_call_error(None))?;
    let endpoints = settings.map(EndpointPolicy::of).unwrap_or_default();
    judge_cdp_url(raw_url, &addresses, origin, &policy, endpoints)
        .map_err(|refused| refused.error())?;
    Ok(addresses)
}

/// Opens the engine's connection to the browser at `cdp_url` for `run`,
/// once ADR 0056's rules allow its address. Supports `http(s)://` (probing
/// `GET /json/version` and re-validating the returned `webSocketDebuggerUrl`)
/// and `ws(s)://`, resolving `headers` Secret references and bounding the
/// entire probe by `timeout.launch` (ADR 0115).
pub(crate) async fn connect(
    (run, on): (&BrowserRun, &RunIdentity),
    cdp_url: &CdpUrl,
    stopping: CancellationToken,
) -> Result<ConnectedBorrowed, ConnectError> {
    let original_address = cdp_url.address();
    let settings = run.identity.settings().map(RunSettings::resolved);
    let deadline = Deadline::of_resolved(settings, &TIMEOUT_LAUNCH);
    let clock = run.identity.clock();
    let started = clock.now();
    let deadline_at = started + deadline.duration();

    let endpoint = cdp_url
        .parse_endpoint()
        .ok_or_else(|| ConnectError::Other(invalid_cdp_url(cdp_url)))?;
    let addresses = validate_endpoint(run, &cdp_url.url, cdp_url.origin, &endpoint)
        .await
        .map_err(ConnectError::Other)?;
    let resolved_headers = resolve_headers(run, cdp_url, &endpoint.host)
        .await
        .map_err(ConnectError::Other)?;
    let mut trust_cache: Option<Trust> = None;

    let deadline_ctx = ProbeDeadline {
        deadline: &deadline,
        started,
        deadline_at,
    };

    let (ws_url, ws_endpoint, ws_addresses, same_origin) = if endpoint.is_http {
        let (ws_url, ws_ep, ws_addrs) = discover_http_ws(
            run,
            cdp_url,
            &endpoint,
            &addresses,
            &resolved_headers,
            &mut trust_cache,
            settings,
            &clock,
            deadline_ctx,
        )
        .await?;
        let same_origin =
            ws_ep.host.eq_ignore_ascii_case(&endpoint.host) && ws_ep.port == endpoint.port;
        (ws_url, ws_ep, ws_addrs, same_origin)
    } else {
        (cdp_url.url.clone(), endpoint, addresses, true)
    };

    let ws_headers: Vec<(String, SecretString)> = if same_origin {
        let mut headers = resolved_headers.clone();
        if !has_authorization_header(&headers)
            && basic_auth_from_url(&ws_url).is_none()
            && let Some(basic) = basic_auth_from_url(&cdp_url.url)
        {
            headers.push(("Authorization".to_owned(), basic));
        }
        headers
    } else {
        Vec::new()
    };

    let ws_trust = if ws_endpoint.tls {
        Some(get_or_load_trust(&mut trust_cache, run, settings).await)
    } else {
        None
    };
    let probe_target = VersionProbeTarget {
        addresses: ws_addresses.clone(),
        host: ws_endpoint.host.clone(),
        host_header: ws_endpoint.host_header.clone(),
        resolved_headers: ws_headers.clone(),
        trust: ws_trust.clone(),
        deadline_at,
    };

    let socket = upgrade_websocket(
        cdp_url,
        &ws_url,
        &ws_endpoint,
        &ws_addresses,
        &ws_headers,
        ws_trust.as_ref(),
        &probe_target,
        &clock,
        deadline_ctx,
    )
    .await?;

    let connection = connect_ws((run, on), &original_address, socket, stopping)
        .await
        .map_err(ConnectError::Other)?;
    Ok(ConnectedBorrowed {
        connection,
        ws_address: cdp_url_address(&ws_url),
        ws_path: ws_endpoint.path,
        deadline,
        started,
        probe_target,
    })
}

#[derive(Clone, Copy)]
struct ProbeDeadline<'a> {
    deadline: &'a Deadline,
    started: Instant,
    deadline_at: Instant,
}

#[derive(Clone, Copy)]
struct ProbeOrigin<'a> {
    original_address: &'a str,
    layer: SettingsLayer,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal HTTP `/json/version` discovery step sharing probe context"
)]
async fn discover_http_ws(
    run: &BrowserRun,
    cdp_url: &CdpUrl,
    endpoint: &ParsedEndpoint,
    addresses: &[SocketAddr],
    resolved_headers: &[(String, SecretString)],
    trust_cache: &mut Option<Trust>,
    settings: Option<&Resolved>,
    clock: &Clock,
    deadline: ProbeDeadline<'_>,
) -> Result<(String, ParsedEndpoint, Vec<SocketAddr>), ConnectError> {
    let original_address = cdp_url.address();
    let layer = cdp_url.origin.layer;
    let origin = ProbeOrigin {
        original_address: &original_address,
        layer,
    };
    let trust = if endpoint.tls {
        Some(get_or_load_trust(trust_cache, run, settings).await)
    } else {
        None
    };
    let requested_version =
        endpoint.path.is_empty() || endpoint.path == "/" || endpoint.path == "/json/version";
    let request_path = if endpoint.path.is_empty() || endpoint.path == "/" {
        match endpoint.path_and_query.split_once('?') {
            Some((_, query)) => format!("/json/version?{query}"),
            None => "/json/version".to_owned(),
        }
    } else {
        endpoint.path_and_query.clone()
    };

    let transport = dial(
        addresses,
        &endpoint.host,
        trust.as_ref(),
        clock,
        deadline,
        origin,
    )
    .await
    .map_err(ConnectError::Other)?;
    let url_basic_auth = basic_auth_from_url(&cdp_url.url);
    let answer = http_get(
        transport,
        &endpoint.host_header,
        &request_path,
        resolved_headers,
        url_basic_auth.as_ref(),
        clock,
        deadline,
        origin,
    )
    .await
    .map_err(ConnectError::Other)?;

    if answer.status == 401 || answer.status == 403 {
        return Err(ConnectError::Other(unauthorized(
            &original_address,
            layer,
            answer.status,
            &cdp_url.headers,
        )));
    }
    if answer.status == 429 {
        return Err(ConnectError::TooManyRequests(too_many_requests(
            &original_address,
            layer,
        )));
    }
    if answer.status != 200 || !requested_version {
        let observed = format_http_observed(answer.status, answer.content_type.as_deref());
        let browser_url = if requested_version {
            None
        } else {
            let mut probe_headers = resolved_headers.to_vec();
            if !has_authorization_header(&probe_headers)
                && let Some(basic) = url_basic_auth
            {
                probe_headers.push(("Authorization".to_owned(), basic));
            }
            let probe = VersionProbeTarget {
                addresses: addresses.to_vec(),
                host: endpoint.host.clone(),
                host_header: endpoint.host_header.clone(),
                resolved_headers: probe_headers,
                trust,
                deadline_at: deadline.deadline_at,
            };
            probe_browser_url(&probe, clock).await
        };
        return Err(ConnectError::Other(not_browser(
            &original_address,
            layer,
            observed,
            browser_url,
        )));
    }

    resolve_discovered_ws(run, cdp_url, endpoint, &answer).await
}

fn check_discovered_ws_origin(
    endpoint: &ParsedEndpoint,
    ws_ep: &ParsedEndpoint,
    has_headers: bool,
) -> Result<(), &'static str> {
    if endpoint.tls && !ws_ep.tls {
        return Err("refused TLS downgrade from https:// to ws:// in `/json/version`");
    }
    if has_headers
        && (!ws_ep.host.eq_ignore_ascii_case(&endpoint.host) || ws_ep.port != endpoint.port)
    {
        return Err(
            "refused cross-origin `webSocketDebuggerUrl` in `/json/version` while `headers` are set",
        );
    }
    Ok(())
}

async fn resolve_discovered_ws(
    run: &BrowserRun,
    cdp_url: &CdpUrl,
    endpoint: &ParsedEndpoint,
    answer: &HttpAnswer,
) -> Result<(String, ParsedEndpoint, Vec<SocketAddr>), ConnectError> {
    let original_address = cdp_url.address();
    let layer = cdp_url.origin.layer;
    let version = parse_version_json(&answer.body).map_err(|why| {
        let base = format_http_observed(answer.status, answer.content_type.as_deref());
        let observed = if answer
            .content_type
            .as_deref()
            .is_some_and(|ct| !ct.to_ascii_lowercase().contains("json"))
        {
            base
        } else {
            format!("{base} ({why})")
        };
        ConnectError::Other(not_browser(&original_address, layer, observed, None))
    })?;
    if !is_supported_browser_product(&version.browser) {
        return Err(ConnectError::Other(not_browser(
            &original_address,
            layer,
            format!("unsupported product `{}`", version.browser),
            None,
        )));
    }
    let Some(ws_ep) = parse_endpoint(&version.ws_url).filter(|ep| !ep.is_http) else {
        return Err(ConnectError::Other(not_browser(
            &original_address,
            layer,
            format!(
                "invalid `webSocketDebuggerUrl` `{}` in `/json/version`",
                cdp_url_address(&version.ws_url)
            ),
            None,
        )));
    };
    if let Err(reason) = check_discovered_ws_origin(endpoint, &ws_ep, !cdp_url.headers.is_empty()) {
        return Err(ConnectError::Other(not_browser(
            &original_address,
            layer,
            reason.to_owned(),
            None,
        )));
    }
    let ws_addrs = validate_endpoint(run, &version.ws_url, cdp_url.origin, &ws_ep)
        .await
        .map_err(ConnectError::Other)?;
    Ok((version.ws_url, ws_ep, ws_addrs))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal WebSocket upgrade step sharing validated endpoints and probe target"
)]
async fn upgrade_websocket(
    cdp_url: &CdpUrl,
    ws_url: &str,
    ws_endpoint: &ParsedEndpoint,
    ws_addresses: &[SocketAddr],
    resolved_headers: &[(String, SecretString)],
    ws_trust: Option<&Trust>,
    probe_target: &VersionProbeTarget,
    clock: &Clock,
    deadline: ProbeDeadline<'_>,
) -> Result<WebSocketStream<Transport>, ConnectError> {
    let original_address = cdp_url.address();
    let layer = cdp_url.origin.layer;
    let origin = ProbeOrigin {
        original_address: &original_address,
        layer,
    };
    let transport = dial(
        ws_addresses,
        &ws_endpoint.host,
        ws_trust,
        clock,
        deadline,
        origin,
    )
    .await
    .map_err(ConnectError::Other)?;

    let request =
        build_ws_request(ws_url, resolved_headers, cdp_url).map_err(ConnectError::Other)?;
    let upgrade = tokio::select! {
        biased;
        result = tokio_tungstenite::client_async_with_config(
            request,
            transport,
            Some(websocket_config()),
        ) => result,
        () = clock.sleep_until(deadline.deadline_at) => {
            return Err(ConnectError::Other(cdp_deadline_exceeded(
                deadline.deadline,
                clock.now() - deadline.started,
                &original_address,
            )));
        }
    };

    match upgrade {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => {
            let status = response.status().as_u16();
            if status == 401 || status == 403 {
                return Err(ConnectError::Other(unauthorized(
                    &original_address,
                    layer,
                    status,
                    &cdp_url.headers,
                )));
            }
            if status == 429 {
                return Err(ConnectError::TooManyRequests(too_many_requests(
                    &original_address,
                    layer,
                )));
            }
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok());
            let observed = format_http_observed(status, content_type);
            let browser_url = probe_browser_url(probe_target, clock).await;
            Err(ConnectError::Other(not_browser(
                &original_address,
                layer,
                observed,
                browser_url,
            )))
        }
        Err(WsError::Io(io_err)) => Err(ConnectError::Other(unreachable(
            &original_address,
            layer,
            CdpUrlConnectFailure::ConnectionReset,
            &io_err.to_string(),
        ))),
        Err(other) => {
            let browser_url = probe_browser_url(probe_target, clock).await;
            Err(ConnectError::Other(not_browser(
                &original_address,
                layer,
                format!("WebSocket upgrade refused ({other})"),
                browser_url,
            )))
        }
    }
}

async fn get_or_load_trust(
    cache: &mut Option<Trust>,
    run: &BrowserRun,
    settings: Option<&Resolved>,
) -> Trust {
    if let Some(trust) = cache {
        return trust.clone();
    }
    let loaded = match settings {
        Some(resolved) => Trust::of(resolved, run.identity.owner()).await,
        None => Trust::default_roots(),
    };
    *cache = Some(loaded.clone());
    loaded
}

async fn resolve_headers(
    run: &BrowserRun,
    cdp_url: &CdpUrl,
    host: &str,
) -> Result<Vec<(String, SecretString)>, CallError> {
    let mut resolved = Vec::with_capacity(cdp_url.headers.len());
    for (name, reference_str) in &cdp_url.headers {
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
            CallError::new(
                &SETTING_INVALID,
                format!(
                    "`{}` header name `{name}` is not a valid HTTP header name",
                    SESSION_SOURCE.name
                ),
                &SettingInvalidDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: Some(cdp_url.origin.layer),
                    reason: format!("`{name}` is not a valid HTTP header name"),
                    limit: None,
                    fix: Some("give a valid HTTP header name".to_owned()),
                },
            )
        })?;
        let parsed = SecretReference::parse(reference_str).map_err(|error| {
            CallError::new(
                &SETTING_INVALID,
                format!(
                    "`{}` header `{name}` holds an invalid Secret reference: {error}",
                    SESSION_SOURCE.name
                ),
                &SettingInvalidDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: Some(cdp_url.origin.layer),
                    reason: format!("invalid Secret reference for header `{name}`: {error}"),
                    limit: None,
                    fix: Some("use a valid Secret reference such as `env:NAME`".to_owned()),
                },
            )
        })?;
        let purpose = Purpose {
            placeholder: name,
            domain: Some(host),
            domains: &[],
            layer: Some(cdp_url.origin.layer),
            run_id: Some(run.identity.id()),
        };
        let secret = run
            .keys
            .secrets()
            .resolve(&parsed, &purpose)
            .await
            .map_err(|error| secret_error(&error))?;
        HeaderValue::from_str(secret.expose_secret()).map_err(|_| {
            CallError::new(
                &SETTING_INVALID,
                format!(
                    "`{}` header `{name}` resolved to a value that is not a valid HTTP header value",
                    SESSION_SOURCE.name
                ),
                &SettingInvalidDetails {
                    key: SESSION_SOURCE.name.to_owned(),
                    layer: Some(cdp_url.origin.layer),
                    reason: format!("resolved value for header `{name}` is not a valid HTTP header value"),
                    limit: None,
                    fix: Some("remove control characters or newlines from the Secret value".to_owned()),
                },
            )
        })?;
        resolved.push((name.clone(), secret));
    }
    Ok(resolved)
}

fn percent_decode_into(raw: &str, out: &mut Vec<u8>) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Builds a `Basic <base64>` `Authorization` value from credentials embedded in
/// `raw_url` (`http(s)://user:pass@…` or `ws(s)://user:pass@…`), percent-decoding
/// username and password and zeroizing intermediate buffers.
fn basic_auth_from_url(raw_url: &str) -> Option<SecretString> {
    let parsed = Url::parse(raw_url).ok()?;
    if parsed.username().is_empty() && parsed.password().is_none() {
        return None;
    }
    let mut raw = Zeroizing::new(Vec::new());
    percent_decode_into(parsed.username(), &mut raw);
    raw.push(b':');
    if let Some(password) = parsed.password() {
        percent_decode_into(password, &mut raw);
    }
    let encoded = Zeroizing::new(BASE64.encode(&raw));
    let mut value = Zeroizing::new(String::with_capacity(6 + encoded.len()));
    value.push_str("Basic ");
    value.push_str(&encoded);
    Some(SecretString::from(value.as_str()))
}

fn has_authorization_header(headers: &[(String, SecretString)]) -> bool {
    headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
}

fn build_ws_request(
    ws_url: &str,
    headers: &[(String, SecretString)],
    cdp_url: &CdpUrl,
) -> Result<tokio_tungstenite::tungstenite::http::Request<()>, CallError> {
    let mut request = ws_url
        .into_client_request()
        .map_err(|_| invalid_cdp_url(cdp_url))?;
    if !has_authorization_header(headers)
        && let Some(basic) = basic_auth_from_url(ws_url)
    {
        let header_value = HeaderValue::from_str(basic.expose_secret())
            .expect("invariant: base64 Basic authorization value is valid ASCII");
        request
            .headers_mut()
            .append(HeaderName::from_static("authorization"), header_value);
    }
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .expect("invariant: header name validated in resolve_headers");
        let header_value = HeaderValue::from_str(value.expose_secret())
            .expect("invariant: header value validated in resolve_headers");
        request.headers_mut().append(header_name, header_value);
    }
    Ok(request)
}

#[expect(
    clippy::disallowed_types,
    reason = "dials judged `cdp_url` addresses for a Borrowed browser (ADRs 0056 and 0060)"
)]
async fn dial(
    addresses: &[SocketAddr],
    host: &str,
    trust: Option<&Trust>,
    clock: &Clock,
    deadline: ProbeDeadline<'_>,
    origin: ProbeOrigin<'_>,
) -> Result<Transport, CallError> {
    let ProbeDeadline {
        deadline,
        started,
        deadline_at,
    } = deadline;
    let ProbeOrigin {
        original_address,
        layer,
    } = origin;
    let tcp = tokio::select! {
        biased;
        connected = tokio::net::TcpStream::connect(addresses) => {
            connected.map_err(|error| {
                let failure = match error.kind() {
                    std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof => CdpUrlConnectFailure::ConnectionReset,
                    _ => CdpUrlConnectFailure::ConnectionRefused,
                };
                unreachable(original_address, layer, failure, &error.to_string())
            })?
        }
        () = clock.sleep_until(deadline_at) => {
            return Err(cdp_deadline_exceeded(
                deadline,
                clock.now() - started,
                original_address,
            ));
        }
    };
    // Disable Nagle's algorithm so pipelined CDP commands never wait on the
    // peer's delayed-ACK timer.
    let _ = tcp.set_nodelay(true);
    let Some(trust) = trust else {
        return Ok(Transport::Plain(tcp));
    };
    let mut config = trust.client_config(*clock, None);
    // CDP HTTP discovery and WebSocket upgrade require HTTP/1.1.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let server_name =
        rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|error| {
            unreachable(
                original_address,
                layer,
                CdpUrlConnectFailure::TlsFailed,
                &format!("invalid TLS server name: {error}"),
            )
        })?;
    let tls = tokio::select! {
        biased;
        handshook = connector.connect(server_name, tcp) => {
            handshook.map_err(|error| {
                unreachable(
                    original_address,
                    layer,
                    CdpUrlConnectFailure::TlsFailed,
                    &error.to_string(),
                )
            })?
        }
        () = clock.sleep_until(deadline_at) => {
            return Err(cdp_deadline_exceeded(
                deadline,
                clock.now() - started,
                original_address,
            ));
        }
    };
    Ok(Transport::Tls(Box::new(tls)))
}

/// Parsed HTTP/1.1 response returned by [`http_get`].
#[derive(Debug)]
pub(crate) struct HttpAnswer {
    pub(crate) status: u16,
    pub(crate) content_type: Option<String>,
    pub(crate) body: Vec<u8>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal HTTP/1.1 probe request sharing transport, headers, Basic Auth, and deadline"
)]
async fn http_get<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    host_header: &str,
    path_and_query: &str,
    headers: &[(String, SecretString)],
    url_basic_auth: Option<&SecretString>,
    clock: &Clock,
    deadline: ProbeDeadline<'_>,
    origin: ProbeOrigin<'_>,
) -> Result<HttpAnswer, CallError> {
    let ProbeDeadline {
        deadline,
        started,
        deadline_at,
    } = deadline;
    let ProbeOrigin {
        original_address,
        layer,
    } = origin;
    let mut head = Zeroizing::new(format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n"
    ));
    if !has_authorization_header(headers)
        && let Some(basic) = url_basic_auth
    {
        head.push_str("Authorization: ");
        head.push_str(basic.expose_secret());
        head.push_str("\r\n");
    }
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value.expose_secret());
        head.push_str("\r\n");
    }
    head.push_str("\r\n");

    let write_res = tokio::select! {
        biased;
        res = async {
            stream.write_all(head.as_bytes()).await?;
            stream.flush().await
        } => res,
        () = clock.sleep_until(deadline_at) => {
            return Err(cdp_deadline_exceeded(
                deadline,
                clock.now() - started,
                original_address,
            ));
        }
    };
    if let Err(error) = write_res {
        return Err(unreachable(
            original_address,
            layer,
            CdpUrlConnectFailure::ConnectionReset,
            &error.to_string(),
        ));
    }

    tokio::select! {
        biased;
        res = read_http_response(&mut stream) => {
            res.map_err(|kind| match kind {
                HttpReadError::Reset(why) => unreachable(
                    original_address,
                    layer,
                    CdpUrlConnectFailure::ConnectionReset,
                    &why,
                ),
                HttpReadError::Malformed(why) => not_browser(
                    original_address,
                    layer,
                    why,
                    None,
                ),
            })
        }
        () = clock.sleep_until(deadline_at) => {
            Err(cdp_deadline_exceeded(
                deadline,
                clock.now() - started,
                original_address,
            ))
        }
    }
}

#[derive(Debug)]
pub(crate) enum HttpReadError {
    Reset(String),
    Malformed(String),
}

struct HttpHead {
    status: u16,
    content_type: Option<String>,
    content_length: Option<usize>,
    chunked: bool,
    body_offset: usize,
}

pub(crate) async fn read_http_response<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<HttpAnswer, HttpReadError> {
    let (raw, head) = read_http_head(stream).await?;
    let body = read_http_body(stream, raw[head.body_offset..].to_vec(), &head).await?;
    Ok(HttpAnswer {
        status: head.status,
        content_type: head.content_type,
        body,
    })
}

async fn read_http_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(Vec<u8>, HttpHead), HttpReadError> {
    let mut raw = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let head_len = loop {
        if let Some(pos) = find_header_end(&raw) {
            break pos;
        }
        if raw.len() >= MAX_HTTP_RESPONSE {
            return Err(HttpReadError::Malformed(
                "response header exceeded limit".to_owned(),
            ));
        }
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| HttpReadError::Reset(e.to_string()))?;
        if n == 0 {
            return if raw.is_empty() {
                Err(HttpReadError::Reset(
                    "connection closed before any response".to_owned(),
                ))
            } else {
                Err(HttpReadError::Malformed("non-HTTP response".to_owned()))
            };
        }
        raw.extend_from_slice(&chunk[..n]);
    };

    let mut parsed_headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut parsed_headers);
    let status_res = response
        .parse(&raw[..head_len])
        .map_err(|e| HttpReadError::Malformed(format!("malformed HTTP response: {e}")))?;
    let httparse::Status::Complete(body_offset) = status_res else {
        return Err(HttpReadError::Malformed(
            "incomplete HTTP response headers".to_owned(),
        ));
    };
    let status = response
        .code
        .ok_or_else(|| HttpReadError::Malformed("missing HTTP status code".to_owned()))?;
    let mut content_type: Option<String> = None;
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    for header in response.headers {
        if header.name.eq_ignore_ascii_case("content-type") {
            if let Ok(val) = std::str::from_utf8(header.value) {
                content_type = Some(val.trim().to_owned());
            }
        } else if header.name.eq_ignore_ascii_case("content-length") {
            if let Ok(val) = std::str::from_utf8(header.value)
                && let Ok(len) = val.trim().parse::<usize>()
            {
                content_length = Some(len);
            }
        } else if header.name.eq_ignore_ascii_case("transfer-encoding")
            && let Ok(val) = std::str::from_utf8(header.value)
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    Ok((
        raw,
        HttpHead {
            status,
            content_type,
            content_length,
            chunked,
            body_offset,
        },
    ))
}

async fn read_http_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    mut body: Vec<u8>,
    head: &HttpHead,
) -> Result<Vec<u8>, HttpReadError> {
    let mut chunk = [0u8; 4096];
    if let Some(expected) = head.content_length {
        let target = expected.min(MAX_HTTP_RESPONSE);
        while body.len() < target {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| HttpReadError::Reset(e.to_string()))?;
            if n == 0 {
                break;
            }
            let take = (target - body.len()).min(n);
            body.extend_from_slice(&chunk[..take]);
        }
    } else if head.chunked {
        loop {
            match decode_chunked(&body) {
                Ok(Some(decoded)) => {
                    body = decoded;
                    break;
                }
                Ok(None) => {}
                Err(why) => return Err(HttpReadError::Malformed(why.to_owned())),
            }
            if body.len() >= MAX_HTTP_RESPONSE {
                return Err(HttpReadError::Malformed(
                    "incomplete chunked HTTP body".to_owned(),
                ));
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| HttpReadError::Reset(e.to_string()))?;
            if n == 0 {
                return Err(HttpReadError::Malformed(
                    "incomplete chunked HTTP body".to_owned(),
                ));
            }
            let take = (MAX_HTTP_RESPONSE - body.len()).min(n);
            body.extend_from_slice(&chunk[..take]);
        }
    } else {
        while body.len() < MAX_HTTP_RESPONSE {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|e| HttpReadError::Reset(e.to_string()))?;
            if n == 0 {
                break;
            }
            let take = (MAX_HTTP_RESPONSE - body.len()).min(n);
            body.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(body)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn decode_chunked(mut input: &[u8]) -> Result<Option<Vec<u8>>, &'static str> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_line =
            std::str::from_utf8(&input[..crlf]).map_err(|_| "non-UTF-8 chunk size line")?;
        let size_hex = size_line
            .split(';')
            .next()
            .ok_or("empty chunk size line")?
            .trim();
        let size = usize::from_str_radix(size_hex, 16).map_err(|_| "invalid chunk size")?;
        let Some(total) = size.checked_add(2) else {
            return Err("chunk size overflow");
        };
        if size > MAX_HTTP_RESPONSE {
            return Err("chunk size exceeds response limit");
        }
        let Some(after_line) = input.get(crlf + 2..) else {
            return Ok(None);
        };
        input = after_line;
        if size == 0 {
            return Ok(Some(out));
        }
        if input.len() < total {
            return Ok(None);
        }
        if input.get(size..total) != Some(b"\r\n") {
            return Err("missing CRLF after chunk body");
        }
        let Some(data) = input.get(..size) else {
            return Err("chunk slice out of bounds");
        };
        if out.len().saturating_add(size) > MAX_HTTP_RESPONSE {
            return Err("decoded chunked body exceeds response limit");
        }
        out.extend_from_slice(data);
        input = input.get(total..).ok_or("chunk slice out of bounds")?;
    }
}

/// Best-effort bounded probe of `GET /json/version` on the same validated
/// addresses to populate `CdpUrlNotBrowserDetails.browser_url` (ADR 0115).
pub(crate) async fn probe_browser_url(
    target: &VersionProbeTarget,
    clock: &Clock,
) -> Option<String> {
    if clock.now() >= target.deadline_at {
        return None;
    }
    let dummy_deadline = Deadline::declared(&TIMEOUT_LAUNCH);
    let started = clock.now();
    let deadline = ProbeDeadline {
        deadline: &dummy_deadline,
        started,
        deadline_at: target.deadline_at,
    };
    let origin = ProbeOrigin {
        original_address: "",
        layer: SettingsLayer::Run,
    };
    let transport = dial(
        &target.addresses,
        &target.host,
        target.trust.as_ref(),
        clock,
        deadline,
        origin,
    )
    .await
    .ok()?;
    let answer = http_get(
        transport,
        &target.host_header,
        "/json/version",
        &target.resolved_headers,
        None,
        clock,
        deadline,
        origin,
    )
    .await
    .ok()?;
    if answer.status != 200 {
        return None;
    }
    let version = parse_version_json(&answer.body).ok()?;
    if !is_supported_browser_product(&version.browser) {
        return None;
    }
    Some(cdp_url_address(&version.ws_url))
}

/// Parsed fields of Chromium's `GET /json/version` JSON payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VersionJson {
    pub(crate) browser: String,
    pub(crate) ws_url: String,
}

/// Parses Chromium's `/json/version` response, requiring both a non-empty
/// `"Browser"` product string and a `ws(s)://` `"webSocketDebuggerUrl"`.
pub(crate) fn parse_version_json(body: &[u8]) -> Result<VersionJson, String> {
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| "not JSON".to_owned())?;
    let object = value
        .as_object()
        .ok_or_else(|| "not a JSON object".to_owned())?;
    let browser = object
        .get("Browser")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `Browser` field".to_owned())?;
    let ws_url = object
        .get("webSocketDebuggerUrl")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing `webSocketDebuggerUrl` field".to_owned())?;
    if parse_endpoint(ws_url).is_none_or(|ep| ep.is_http) {
        return Err("`webSocketDebuggerUrl` is not a ws:// or wss:// address".to_owned());
    }
    Ok(VersionJson {
        browser: browser.to_owned(),
        ws_url: ws_url.to_owned(),
    })
}

/// Whether `product` (from `/json/version`'s `Browser` or `Browser.getVersion`'s
/// `product`) names a Chromium-family or CDP browser this engine drives.
pub(crate) fn is_supported_browser_product(product: &str) -> bool {
    let family = product
        .trim()
        .split('/')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        family.as_str(),
        "chrome"
            | "headlesschrome"
            | "chromium"
            | "chrome-headless-shell"
            | "edg"
            | "edge"
            | "msedge"
            | "brave"
            | "opera"
            | "vivaldi"
            | "lightpanda"
    )
}

/// Formats an HTTP status and optional `Content-Type` header for
/// `CdpUrlNotBrowserDetails.observed`.
pub(crate) fn format_http_observed(status: u16, content_type: Option<&str>) -> String {
    match content_type
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .filter(|ct| !ct.is_empty())
    {
        Some(media_type) => format!("HTTP {status} ({media_type})"),
        None => format!("HTTP {status}"),
    }
}

/// Validates that `ws_url` is a loopback `ws://` address (`127.0.0.1` or
/// `::1`) and returns its socket address.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address.
pub(crate) fn validate_loopback_ws(ws_url: &str) -> Result<(std::net::IpAddr, u16), CallError> {
    let parsed = Url::parse(ws_url)
        .ok()
        .filter(|parsed| parsed.scheme() == WEBSOCKET)
        .ok_or_else(|| local_unreachable(ws_url, "not a local ws:// address"))?;
    let ip: std::net::IpAddr = match parsed.host() {
        Some(Host::Ipv4(ip)) if ip.is_loopback() => std::net::IpAddr::V4(ip),
        Some(Host::Ipv6(ip)) if ip.is_loopback() => std::net::IpAddr::V6(ip),
        _ => return Err(local_unreachable(ws_url, "not a loopback address")),
    };
    let port = parsed.port_or_known_default().unwrap_or(80);
    Ok((ip, port))
}

/// Connects and upgrades a loopback `ws://` CDP WebSocket using the engine's
/// canonical WebSocket configuration.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address or
/// the endpoint refuses the TCP / WebSocket handshake.
#[expect(
    clippy::disallowed_types,
    reason = "opens a loopback WebSocket TCP connection to a local CDP endpoint (ADR 0060)"
)]
pub(crate) async fn open_local_ws(
    ws_url: &str,
) -> Result<WebSocketStream<tokio::net::TcpStream>, CallError> {
    let (ip, port) = validate_loopback_ws(ws_url)?;
    let stream = tokio::net::TcpStream::connect((ip, port))
        .await
        .map_err(|error| local_unreachable(ws_url, &error.to_string()))?;
    // Disable Nagle's algorithm so pipelined CDP commands never wait on the
    // peer's delayed-ACK timer.
    let _ = stream.set_nodelay(true);
    let (socket, _) =
        tokio_tungstenite::client_async_with_config(ws_url, stream, Some(websocket_config()))
            .await
            .map_err(|error| local_unreachable(ws_url, &error.to_string()))?;
    Ok(socket)
}

/// Bridges an upgraded loopback WebSocket onto a [`goodfetch_cdp::Connection`]
/// without spawning tasks, returning the connection, stoppable driver future,
/// and stoppable WebSocket bridge future for supervised shutdown (issue 2594).
#[expect(
    clippy::disallowed_types,
    reason = "bridges a loopback WebSocket TCP stream onto a CDP connection (ADR 0060)"
)]
pub(crate) fn bridge_local_ws(
    socket: WebSocketStream<tokio::net::TcpStream>,
    work: CountedWork,
    log: Option<CommandLog>,
    hook: goodfetch_cdp::OwnerHook,
    stop: CancellationToken,
) -> (
    Connection,
    super::Driving,
    Pin<Box<dyn Future<Output = ()> + Send>>,
) {
    let (engine, bridge_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let (connection, driver) = Connection::new_owned(reader, writer, work, log, hook);
    let driving = Box::pin(driver.run_until(stop.clone().cancelled_owned()));
    let bridging = Box::pin(bridge(socket, bridge_end, stop));
    (connection, driving, bridging)
}

/// Opens a CDP connection over WebSocket to an engine-managed loopback
/// server (`ws://127.0.0.1:<port>/`, such as `lightpanda serve`, issue 1653),
/// reusing `goodfetch-cdp`'s `Connection` and the WebSocket bridge without
/// launching a second CDP client.
///
/// # Errors
///
/// `browser_launch_failed` when `ws_url` is not a loopback `ws://` address,
/// the server refuses the connection or the Run trace's CDP log cannot start.
pub(crate) async fn connect_local(
    (run, on): (&BrowserRun, &RunIdentity),
    ws_url: &str,
    stopping: CancellationToken,
) -> Result<Connection, CallError> {
    let socket = open_local_ws(ws_url).await?;
    connect_ws((run, on), ws_url, socket, stopping).await
}

fn local_unreachable(address: &str, why: &str) -> CallError {
    CallError::new(
        &BROWSER_LAUNCH_FAILED,
        format!("the local browser at {address} cannot be reached: {why}"),
        &BrowserLaunchFailedDetails {
            executable: address.to_owned(),
            exit: None,
        },
    )
}

/// Bridges an already-upgraded CDP WebSocket `socket` onto a
/// [`goodfetch_cdp::Connection`] owned by `on`.
async fn connect_ws<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    (run, on): (&BrowserRun, &RunIdentity),
    address: &str,
    socket: WebSocketStream<S>,
    stopping: CancellationToken,
) -> Result<Connection, CallError> {
    let log = super::command_log::command_log(run)
        .await
        .map_err(|error| {
            CallError::new(
                &BROWSER_LAUNCH_FAILED,
                format!("the Run trace's CDP log cannot start: {error}"),
                &BrowserLaunchFailedDetails {
                    executable: address.to_owned(),
                    exit: None,
                },
            )
        })?;
    let (engine, bridge_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let owner = on.owner().state_owner();
    let hook: goodfetch_cdp::OwnerHook = Arc::new(move || owner.interrupted());
    let (connection, driver) = Connection::new_owned(
        reader,
        writer,
        run.identity.metrics().counted_work().clone(),
        log,
        hook,
    );
    on.spawn(async move {
        let ended = driver.run().await;
        tracing::debug!(?ended, "a WebSocket CDP browser connection ended");
    });
    on.spawn(bridge(socket, bridge_end, stopping));
    Ok(connection)
}

/// The WebSocket's limits: a frame and a message as long as the debugging
/// pipe's ([`MAX_FRAME`]), since Chromium sends each CDP message as one
/// frame, and tungstenite's own 16 MiB frame cap ended the connection on a
/// body of about 12 MiB (finding 563-3).
fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
}

fn invalid_cdp_url(cdp_url: &CdpUrl) -> CallError {
    let address = cdp_url.address();
    CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` `cdp_url` `{address}` must use an `http://`, `https://`, `ws://`, or `wss://` address",
            SESSION_SOURCE.name
        ),
        &SettingInvalidDetails {
            key: SESSION_SOURCE.name.to_owned(),
            layer: Some(cdp_url.origin.layer),
            reason: "expected an http://, https://, ws://, or wss:// address".to_owned(),
            limit: None,
            fix: Some(
                "give an `http://host:port`, `https://host:port`, `ws://…`, or `wss://…` address"
                    .to_owned(),
            ),
        },
    )
}

/// The failure of reaching the browser at `address` while opening a Borrowed
/// Session (`cdp_url_unreachable`, ADR 0115; tickets #742 and #743).
pub(crate) fn unreachable(
    address: &str,
    layer: SettingsLayer,
    failure: CdpUrlConnectFailure,
    why: &str,
) -> CallError {
    CallError::new(
        &CDP_URL_UNREACHABLE,
        format!("the browser at {address} cannot be reached: {why}"),
        &CdpUrlUnreachableDetails {
            url: address.to_owned(),
            layer,
            failure,
            fix: "start the browser with remote debugging on that port, or correct the address"
                .to_owned(),
        },
    )
}

fn too_many_requests(address: &str, layer: SettingsLayer) -> CallError {
    CallError::new(
        &CDP_URL_UNREACHABLE,
        format!(
            "the browser provider at {address} refused the Session with HTTP 429 (plan limit reached)"
        ),
        &CdpUrlUnreachableDetails {
            url: address.to_owned(),
            layer,
            failure: CdpUrlConnectFailure::ConnectionRefused,
            fix: "retry once room frees on the browser provider, or raise your provider plan limit"
                .to_owned(),
        },
    )
}

/// Something answered at `address`, but no browser speaks CDP there
/// (`cdp_url_not_browser`, ADR 0115).
pub(crate) fn not_browser(
    address: &str,
    layer: SettingsLayer,
    observed: String,
    browser_url: Option<String>,
) -> CallError {
    let fix = match &browser_url {
        Some(found) => format!(
            "give the browser's endpoint (`{found}`), `http://host:port` or `ws://…/devtools/browser/<id>`"
        ),
        None => "give the browser's endpoint, `http://host:port` or `ws://…/devtools/browser/<id>`"
            .to_owned(),
    };
    CallError::new(
        &CDP_URL_NOT_BROWSER,
        format!("no browser speaking CDP answered at {address} (observed: {observed})"),
        &CdpUrlNotBrowserDetails {
            url: address.to_owned(),
            layer,
            observed,
            browser_url,
            fix,
        },
    )
}

/// The browser service at `address` answered 401 or 403
/// (`cdp_url_unauthorized`, ADR 0115).
pub(crate) fn unauthorized(
    address: &str,
    layer: SettingsLayer,
    status: u16,
    headers: &BTreeMap<String, String>,
) -> CallError {
    CallError::new(
        &CDP_URL_UNAUTHORIZED,
        format!("the browser service at {address} refused credentials with HTTP {status}"),
        &CdpUrlUnauthorizedDetails {
            url: address.to_owned(),
            layer,
            status,
            headers: headers.clone(),
            fix: "check the Secret references in `headers`".to_owned(),
        },
    )
}

/// Opening a `cdp_url` Session exceeded `timeout.launch`, naming the
/// sanitized address without query or credentials (ADRs 0080 and 0115).
pub(crate) fn cdp_deadline_exceeded(
    deadline: &Deadline,
    elapsed: Duration,
    address: &str,
) -> CallError {
    let limit = deadline.limit().clone();
    CallError::new(
        &DEADLINE_EXCEEDED,
        format!(
            "`{}` ({} ms) passed before `{address}` answered; raise it, or check the address.",
            limit.key, limit.value,
        ),
        &DeadlineExceededDetails {
            limit,
            elapsed: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            waited_for: WaitedFor::BROWSER_ANSWER,
            ended_by: None,
            observed: Some(address.to_owned()),
        },
    )
}

/// Carries the driver's messages between `end`, the engine's side, where
/// each is NUL-terminated, and the browser's WebSocket `socket`, where each
/// is a message, until either side ends or `stopping`; then the engine's
/// own connection closes, and the browser stays. Each way is carried apart
/// and waits only on its own writes, so a large command the engine writes
/// and a large message the browser sends cross without either waiting on
/// the other (finding 563-2), and either way stops at `stopping` whatever
/// it was writing.
///
/// # Cancel safety
///
/// Dropping the future drops the connection; the browser stays.
async fn bridge<S: AsyncRead + AsyncWrite + Unpin>(
    socket: WebSocketStream<S>,
    end: DuplexStream,
    stopping: CancellationToken,
) {
    let (from_engine, to_engine) = tokio::io::split(end);
    let (mut to_browser, from_browser) = socket.split();
    // Either way's end ends the other.
    let ended = stopping.child_token();
    tokio::join!(
        async {
            carry_to_browser(from_engine, &mut to_browser, &ended).await;
            ended.cancel();
        },
        async {
            carry_to_engine(from_browser, to_engine, &ended).await;
            ended.cancel();
        },
    );
    if let Err(error) = to_browser.close().await {
        tracing::debug!(%error, "a Borrowed browser's connection was gone already");
    }
}

/// Carries each message the engine writes to `from_engine`, NUL-terminated,
/// to the browser as one WebSocket message, until either side ends or
/// `ended`.
async fn carry_to_browser<S: Sink<Message> + Unpin>(
    mut from_engine: impl AsyncRead + Unpin,
    to_browser: &mut S,
    ended: &CancellationToken,
) {
    let mut framer = Framer::with_limit(MAX_FRAME);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = tokio::select! {
            () = ended.cancelled() => return,
            read = from_engine.read(&mut buffer) => read,
        };
        let Ok(read @ 1..) = read else { return };
        framer.push(&buffer[..read]);
        let sent = tokio::select! {
            () = ended.cancelled() => return,
            sent = send_frames(to_browser, &mut framer) => sent,
        };
        if !sent {
            return;
        }
    }
}

/// Carries each WebSocket message the browser sends on `from_browser` to
/// the engine, NUL-terminated, until either side ends or `ended`.
async fn carry_to_engine(
    mut from_browser: impl Stream<Item = Result<Message, WsError>> + Unpin,
    mut to_engine: impl AsyncWrite + Unpin,
    ended: &CancellationToken,
) {
    loop {
        let message = tokio::select! {
            () = ended.cancelled() => return,
            message = from_browser.next() => message,
        };
        let text = match message {
            Some(Ok(Message::Text(text))) => Bytes::from(text),
            Some(Ok(Message::Binary(bytes))) => bytes,
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return,
        };
        let written = tokio::select! {
            () = ended.cancelled() => return,
            written = async {
                to_engine.write_all(&text).await?;
                to_engine.write_all(&[0]).await
            } => written,
        };
        if written.is_err() {
            return;
        }
    }
}

/// Sends each whole message `framer` holds, batching back-to-back frames into
/// one socket flush; false once the socket or a message failed.
async fn send_frames<S: Sink<Message> + Unpin>(to_browser: &mut S, framer: &mut Framer) -> bool {
    let mut queued = false;
    loop {
        match framer.next_frame() {
            Ok(Some(frame)) => {
                let Ok(text) = Utf8Bytes::try_from(frame) else {
                    return false;
                };
                if to_browser.feed(Message::Text(text)).await.is_err() {
                    return false;
                }
                queued = true;
            }
            Ok(None) => return !queued || to_browser.flush().await.is_ok(),
            Err(_) => return false,
        }
    }
}

/// The engine -> client half of a `run.borrow()` CDP relay: reads NUL-delimited
/// CDP commands emitted by `goodfetch-cdp::Connection` as raw UTF-8 strings
/// without parsing them into a `Value`.
pub(crate) struct RelayedOutgoing {
    from_engine: tokio::io::ReadHalf<DuplexStream>,
    framer: Framer,
    buffer: Vec<u8>,
}

impl RelayedOutgoing {
    /// Reads the next complete CDP command frame as raw UTF-8 JSON text;
    /// returns `None` once the engine's connection closes or a frame is
    /// invalid.
    pub(crate) async fn next_frame(&mut self) -> Option<String> {
        loop {
            match self.framer.next_frame() {
                Ok(Some(frame)) => return String::from_utf8(frame.to_vec()).ok(),
                Ok(None) => {}
                Err(_) => return None,
            }
            let read = self.from_engine.read(&mut self.buffer).await.ok()?;
            if read == 0 {
                return None;
            }
            self.framer.push(&self.buffer[..read]);
        }
    }
}

/// The client -> engine half of a `run.borrow()` CDP relay: writes raw CDP
/// JSON frames from the client's borrowed browser into `goodfetch-cdp`'s
/// NUL-delimited pipe without parsing them into a `Value`.
pub(crate) struct RelayedIncoming {
    to_engine: tokio::io::WriteHalf<DuplexStream>,
}

impl RelayedIncoming {
    /// Writes one raw CDP JSON frame into the engine's `Connection` pipe.
    pub(crate) async fn write_frame(&mut self, frame: &str) -> std::io::Result<()> {
        self.to_engine.write_all(frame.as_bytes()).await?;
        self.to_engine.write_all(&[0]).await?;
        self.to_engine.flush().await
    }
}

/// Creates a `goodfetch-cdp::Connection` backed by an in-process duplex pipe
/// for a `run.borrow()` relay (ADRs 0056, 0089, 0140): commands cross
/// `Connection::send_raw` once and each frame crosses as raw UTF-8 text.
pub(crate) async fn connect_relayed(
    (run, on): (&BrowserRun, &RunIdentity),
    label: &str,
) -> Result<(Connection, RelayedOutgoing, RelayedIncoming), CallError> {
    let log = super::command_log::command_log(run)
        .await
        .map_err(|error| {
            CallError::new(
                &BROWSER_LAUNCH_FAILED,
                format!("the Run trace's CDP log cannot start: {error}"),
                &BrowserLaunchFailedDetails {
                    executable: label.to_owned(),
                    exit: None,
                },
            )
        })?;
    let (engine, relay_end) = tokio::io::duplex(BUFFER);
    let (reader, writer) = tokio::io::split(engine);
    let (connection, driver) = Connection::new(
        reader,
        writer,
        run.identity.metrics().counted_work().clone(),
        log,
    );
    on.spawn(async move {
        let ended = driver.run().await;
        tracing::debug!(?ended, "a run.borrow() relayed browser connection ended");
    });
    let (from_engine, to_engine) = tokio::io::split(relay_end);
    let outgoing = RelayedOutgoing {
        from_engine,
        framer: Framer::with_limit(MAX_FRAME),
        buffer: vec![0; 64 * 1024],
    };
    let incoming = RelayedIncoming { to_engine };
    Ok((connection, outgoing, incoming))
}

#[cfg(test)]
mod tests;
