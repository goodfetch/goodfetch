//! Direct `hyper-util` HTTP client and connector for the standard/identified
//! HTTP fetch tier (issue #5018).
//!
//! Eliminates `reqwest`'s per-request `Url -> Uri -> Url` round-trips,
//! redundant `HeaderMap` clones, and redirect/retry Tower middleware while
//! preserving Happy Eyeballs TCP connection racing ([`connect::Connect`]),
//! per-host rustls verification, HTTP/HTTPS proxy forwarding and `CONNECT`
//! tunneling, HTTP/2 ALPN negotiation, and post-TLS decrypted byte observation
//! ([`OriginPoolState`]).
//!
//! **Seam for `#2535` (HTTP/1.1 mixed-case header casing):** HTTP/1.1 client
//! builder configuration and wire request construction live solely in this
//! module so browser-matched HTTP/1.1 header casing can be added here without
//! maintaining a separate `reqwest` fork.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use data_encoding::BASE64;
use goodfetch_page::ProxyRoute;
use http::header::{ACCEPT, AUTHORIZATION, HeaderName, HeaderValue, PROXY_AUTHORIZATION};
use http::uri::{Authority, Parts as UriParts, PathAndQuery, Scheme};
use http::{HeaderMap, Request, Response, Uri, Version};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::rt::{Read as HyperRead, ReadBufCursor, Write as HyperWrite};
use hyper_util::client::legacy::connect::proxy::Tunnel;
use hyper_util::client::legacy::connect::{Connected, Connection};
use hyper_util::client::legacy::{Client as LegacyClient, Error as LegacyError};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tower_service::Service;
use url::{Position, Url};

use super::{OriginPoolState, TransportUnavailable, connect};
use crate::driver::{Hop, TransportFailure};
use crate::sync::StaticAtomicU64;

/// What a connector failure returns.
type BoxError = Box<dyn Error + Send + Sync>;

/// Idle connection keep-alive timeout, matching `reqwest`'s 90 s default.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Parsed forward-proxy endpoint and optional Basic authentication header.
#[derive(Clone)]
pub(super) struct ProxyEndpoint {
    uri: Uri,
    basic_auth: Option<HeaderValue>,
}

impl fmt::Debug for ProxyEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyEndpoint")
            .field("uri", &self.uri)
            .field("has_auth", &self.basic_auth.is_some())
            .finish()
    }
}

impl ProxyEndpoint {
    /// Parses a [`ProxyRoute`] into an HTTP/HTTPS proxy URI and sensitive Basic
    /// `Proxy-Authorization` value, refusing unsupported schemes or hostless
    /// URLs.
    pub(super) fn parse(route: &ProxyRoute) -> Result<Self, TransportUnavailable> {
        let url = match Url::parse(&route.url) {
            Ok(url) if !url.cannot_be_a_base() => url,
            Ok(_) | Err(url::ParseError::RelativeUrlWithoutBase) => {
                Url::parse(&format!("http://{}", route.url))
                    .map_err(|error| TransportUnavailable::Client(error.to_string()))?
            }
            Err(error) => return Err(TransportUnavailable::Client(error.to_string())),
        };
        let scheme = match url.scheme() {
            "http" => Scheme::HTTP,
            "https" => Scheme::HTTPS,
            other => {
                return Err(TransportUnavailable::Client(format!(
                    "unsupported proxy scheme `{other}`"
                )));
            }
        };
        if url.host_str().is_none() {
            return Err(TransportUnavailable::Client(
                "proxy URL has no host".to_owned(),
            ));
        }
        let authority_str = &url[Position::BeforeHost..Position::BeforePath];
        let authority = Authority::from_str(authority_str)
            .map_err(|error| TransportUnavailable::Client(error.to_string()))?;
        let mut parts = UriParts::default();
        parts.scheme = Some(scheme);
        parts.authority = Some(authority);
        parts.path_and_query = Some(PathAndQuery::from_static("/"));
        let uri = Uri::from_parts(parts)
            .map_err(|error| TransportUnavailable::Client(error.to_string()))?;
        let basic_auth = match &route.credentials {
            Some((username, password)) => {
                Some(basic_auth_header(username, Some(password.expose_secret())))
            }
            None => url_basic_auth(&url),
        };
        Ok(Self { uri, basic_auth })
    }

    /// The proxy endpoint URI without credentials.
    pub(super) fn uri(&self) -> &Uri {
        &self.uri
    }

    /// The sensitive `Basic ...` header value for this proxy, if configured.
    pub(super) fn basic_auth(&self) -> Option<&HeaderValue> {
        self.basic_auth.as_ref()
    }
}

/// Plain or TLS-wrapped Tokio stream, shared by both proxy-hop and origin-hop
/// connections.
enum MaybeTls<S> {
    Plain(S),
    Tls(Box<TlsStream<S>>),
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for MaybeTls<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for MaybeTls<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Self::Plain(stream) => Pin::new(stream).poll_write_vectored(cx, bufs),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            Self::Plain(stream) => stream.is_write_vectored(),
            Self::Tls(stream) => stream.is_write_vectored(),
        }
    }
}

/// Underlying stream to the peer or forward proxy (before any tunneled TLS).
#[expect(
    clippy::disallowed_types,
    reason = "direct hyper transport wraps TCP streams opened by `connect::Connect` (ADR 0060)"
)]
type BaseStream = MaybeTls<tokio::net::TcpStream>;

/// Decrypted transport stream: plain HTTP (direct or proxied) or TLS to the
/// destination origin (direct or over a `CONNECT` tunnel).
type TransportStream = MaybeTls<BaseStream>;

/// Forwards `hyper::rt::{Read, Write}` through a `TokioIo` wrapper field.
macro_rules! impl_hyper_io {
    ($ty:ty, $field:tt) => {
        impl HyperRead for $ty {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: ReadBufCursor<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.$field).poll_read(cx, buf)
            }
        }

        impl HyperWrite for $ty {
            fn poll_write(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &[u8],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.$field).poll_write(cx, buf)
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.$field).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.$field).poll_shutdown(cx)
            }

            fn is_write_vectored(&self) -> bool {
                self.$field.is_write_vectored()
            }

            fn poll_write_vectored(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bufs: &[io::IoSlice<'_>],
            ) -> Poll<io::Result<usize>> {
                Pin::new(&mut self.$field).poll_write_vectored(cx, bufs)
            }
        }
    };
}

/// Connection handed to `hyper_util::client::legacy::connect::proxy::Tunnel`.
struct ProxyConn(TokioIo<BaseStream>);

impl ProxyConn {
    fn into_inner(self) -> BaseStream {
        self.0.into_inner()
    }
}

impl Connection for ProxyConn {
    fn connected(&self) -> Connected {
        Connected::new()
    }
}

impl_hyper_io!(ProxyConn, 0);

/// Connects to an HTTP or HTTPS forward proxy without ALPN h2 negotiation.
#[derive(Clone)]
struct ProxyConnect {
    connect: connect::Connect,
    tls_proxy: Arc<ClientConfig>,
}

impl ProxyConnect {
    async fn open(self, uri: Uri) -> Result<ProxyConn, BoxError> {
        let mut connect = self.connect;
        let tcp = connect.call(uri.clone()).await?;
        tcp.set_nodelay(true)?;
        if uri.scheme() == Some(&Scheme::HTTPS) {
            let name = server_name(&uri)?;
            let tls = TlsConnector::from(self.tls_proxy)
                .connect(name, tcp)
                .await?;
            Ok(ProxyConn(TokioIo::new(MaybeTls::Tls(Box::new(tls)))))
        } else {
            Ok(ProxyConn(TokioIo::new(MaybeTls::Plain(tcp))))
        }
    }
}

impl Service<Uri> for ProxyConnect {
    type Response = ProxyConn;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<ProxyConn, BoxError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        Box::pin(self.clone().open(uri))
    }
}

/// Safe `AsyncRead`/`AsyncWrite` adapter counting post-TLS decrypted bytes read
/// into an origin's [`StaticAtomicU64`] counter (ADR 0118).
pub(super) struct ObservedStream<S> {
    inner: S,
    read_bytes: Option<Arc<StaticAtomicU64>>,
}

impl<S> ObservedStream<S> {
    pub(super) fn new(inner: S, read_bytes: Option<Arc<StaticAtomicU64>>) -> Self {
        Self { inner, read_bytes }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ObservedStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result
            && let Some(counter) = &self.read_bytes
        {
            let read = buf.filled().len().saturating_sub(before);
            if read > 0 {
                counter.fetch_add(read as u64, Ordering::Release);
            }
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ObservedStream<S> {
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }

    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Established HTTP/HTTPS connection handed to `hyper_util::client::legacy::Client`.
struct HyperConn {
    io: TokioIo<ObservedStream<TransportStream>>,
    is_proxy: bool,
    negotiated_h2: bool,
}

impl HyperConn {
    fn new(
        stream: TransportStream,
        read_bytes: Option<Arc<StaticAtomicU64>>,
        is_proxy: bool,
        negotiated_h2: bool,
    ) -> Self {
        Self {
            io: TokioIo::new(ObservedStream::new(stream, read_bytes)),
            is_proxy,
            negotiated_h2,
        }
    }
}

impl Connection for HyperConn {
    fn connected(&self) -> Connected {
        let connected = Connected::new().proxy(self.is_proxy);
        if self.negotiated_h2 {
            connected.negotiated_h2()
        } else {
            connected
        }
    }
}

impl_hyper_io!(HyperConn, io);

/// Connector supporting direct HTTP/HTTPS and proxied HTTP/`CONNECT` HTTPS.
#[derive(Clone)]
struct HyperConnector {
    connect: connect::Connect,
    tls: Arc<ClientConfig>,
    tls_proxy: Arc<ClientConfig>,
    proxy: Option<ProxyEndpoint>,
    pool: Option<OriginPoolState>,
}

impl fmt::Debug for HyperConnector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HyperConnector")
            .field("proxy", &self.proxy)
            .field("pooled", &self.pool.is_some())
            .finish_non_exhaustive()
    }
}

impl HyperConnector {
    async fn connect_dst(
        self,
        dst: Uri,
        read_bytes: Option<Arc<StaticAtomicU64>>,
    ) -> Result<HyperConn, BoxError> {
        let is_https = dst.scheme() == Some(&Scheme::HTTPS);
        if let Some(proxy) = self.proxy {
            let proxy_connect = ProxyConnect {
                connect: self.connect,
                tls_proxy: self.tls_proxy,
            };
            if is_https {
                let mut tunnel = Tunnel::new(proxy.uri().clone(), proxy_connect);
                if let Some(auth) = proxy.basic_auth().cloned() {
                    tunnel = tunnel.with_auth(auth);
                }
                let tunneled = tunnel.call(dst.clone()).await?;
                let name = server_name(&dst)?;
                let tls = TlsConnector::from(self.tls)
                    .connect(name, tunneled.into_inner())
                    .await?;
                let negotiated_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
                return Ok(HyperConn::new(
                    MaybeTls::Tls(Box::new(tls)),
                    read_bytes,
                    false,
                    negotiated_h2,
                ));
            }
            let conn = proxy_connect.open(proxy.uri().clone()).await?;
            return Ok(HyperConn::new(
                MaybeTls::Plain(conn.into_inner()),
                read_bytes,
                true,
                false,
            ));
        }

        let mut connect = self.connect;
        let tcp = connect.call(dst.clone()).await?;
        tcp.set_nodelay(true)?;
        if is_https {
            let name = server_name(&dst)?;
            let tls = TlsConnector::from(self.tls)
                .connect(name, MaybeTls::Plain(tcp))
                .await?;
            let negotiated_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
            Ok(HyperConn::new(
                MaybeTls::Tls(Box::new(tls)),
                read_bytes,
                false,
                negotiated_h2,
            ))
        } else {
            Ok(HyperConn::new(
                MaybeTls::Plain(MaybeTls::Plain(tcp)),
                read_bytes,
                false,
                false,
            ))
        }
    }
}

impl Service<Uri> for HyperConnector {
    type Response = HyperConn;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<HyperConn, BoxError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, dst: Uri) -> Self::Future {
        let read_bytes = self.pool.as_ref().map(|pool| {
            pool.note_connect();
            pool.read_counter_for_uri(&dst)
        });
        Box::pin(self.clone().connect_dst(dst, read_bytes))
    }
}

/// Failure returned by [`HyperClient::send`].
pub(super) enum SendError {
    /// Invalid URI scheme/parts or header name/value before dispatch.
    InvalidRequest(TransportFailure),
    /// Transport/HTTP error returned by `hyper_util::client::legacy::Client`.
    Client(LegacyError),
}

/// Direct `hyper-util` HTTP client without `reqwest`'s redirect/retry Tower
/// middleware (issue #5018; `#2535` HTTP/1.1 header-casing seam).
#[derive(Clone, Debug)]
pub(super) struct HyperClient {
    inner: LegacyClient<HyperConnector, Full<Bytes>>,
    proxy_http_auth: Option<HeaderValue>,
}

impl HyperClient {
    /// Builds a direct `hyper-util` client backed by `connect` and `tls`.
    pub(super) fn new(
        connect: connect::Connect,
        tls: ClientConfig,
        proxy: Option<ProxyEndpoint>,
        pool: Option<OriginPoolState>,
    ) -> Self {
        let proxy_http_auth = proxy
            .as_ref()
            .and_then(|endpoint| endpoint.basic_auth().cloned());
        let mut tls_proxy = tls.clone();
        tls_proxy.alpn_protocols.clear();
        let pooled = pool.is_some();
        let connector = HyperConnector {
            connect,
            tls: Arc::new(tls),
            tls_proxy: Arc::new(tls_proxy),
            proxy,
            pool,
        };
        let mut builder = LegacyClient::builder(TokioExecutor::new());
        builder
            .timer(TokioTimer::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            .pool_max_idle_per_host(if pooled { usize::MAX } else { 0 })
            // A folded header line is read as a space, as Chrome reads it.
            .http1_allow_obsolete_multiline_headers_in_responses(true)
            .http2_only(false);
        let inner = builder.build(connector);
        Self {
            inner,
            proxy_http_auth,
        }
    }

    /// Dispatches `hop` once with zero `Url -> Uri -> Url` round-trips and zero
    /// `HeaderMap` clones.
    pub(super) async fn send(
        &self,
        hop: &Hop,
        http2_priority: Option<&str>,
    ) -> Result<Response<Incoming>, SendError> {
        let request = build_request(hop, http2_priority, self.proxy_http_auth.as_ref())
            .map_err(SendError::InvalidRequest)?;
        self.inner.request(request).await.map_err(SendError::Client)
    }
}

/// Builds an [`http::Uri`] directly from `url`'s parsed slices without calling
/// `Uri::from_shared` or re-parsing `url::Url`.
pub(super) fn build_uri(url: &Url) -> Result<Uri, TransportFailure> {
    let scheme = match url.scheme() {
        "http" => Scheme::HTTP,
        "https" => Scheme::HTTPS,
        _ => return Err(TransportFailure::Other),
    };
    let authority_str = &url[Position::BeforeHost..Position::BeforePath];
    let authority = Authority::from_str(authority_str).map_err(|_| TransportFailure::Other)?;
    let path_and_query_str = &url[Position::BeforePath..Position::AfterQuery];
    let path_and_query = if path_and_query_str == "/" {
        PathAndQuery::from_static("/")
    } else {
        PathAndQuery::from_str(path_and_query_str).map_err(|_| TransportFailure::Other)?
    };
    let mut parts = UriParts::default();
    parts.scheme = Some(scheme);
    parts.authority = Some(authority);
    parts.path_and_query = Some(path_and_query);
    Uri::from_parts(parts).map_err(|_| TransportFailure::Other)
}

/// Builds the outbound `http::Request` once and moves its `HeaderMap` directly
/// into the request (zero `HeaderMap::clone`).
pub(super) fn build_request(
    hop: &Hop,
    http2_priority: Option<&str>,
    proxy_http_auth: Option<&HeaderValue>,
) -> Result<Request<Full<Bytes>>, TransportFailure> {
    let uri = build_uri(&hop.url)?;
    let extra = 2 + usize::from(http2_priority.is_some()) + usize::from(proxy_http_auth.is_some());
    let mut headers = HeaderMap::with_capacity(hop.headers.len() + extra);
    for (name, value) in &hop.headers {
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| TransportFailure::Other)?;
        let value = HeaderValue::from_str(value).map_err(|_| TransportFailure::Other)?;
        headers.append(name, value);
    }
    if !headers.contains_key(AUTHORIZATION)
        && let Some(auth) = url_basic_auth(&hop.url)
    {
        headers.insert(AUTHORIZATION, auth);
    }
    if let Some(priority) = http2_priority {
        let value = HeaderValue::from_str(priority).map_err(|_| TransportFailure::Other)?;
        headers.append(HeaderName::from_static("priority"), value);
    }
    if !headers.contains_key(ACCEPT) {
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
    }
    if uri.scheme() == Some(&Scheme::HTTP)
        && let Some(auth) = proxy_http_auth
        && !headers.contains_key(PROXY_AUTHORIZATION)
    {
        headers.insert(PROXY_AUTHORIZATION, auth.clone());
    }
    let body = match &hop.body {
        Some(bytes) => Full::new(bytes.clone()),
        None => Full::new(Bytes::new()),
    };
    let mut request = Request::new(body);
    *request.method_mut() = hop.method.clone();
    *request.uri_mut() = uri;
    if http2_priority.is_some() {
        *request.version_mut() = Version::HTTP_2;
    }
    *request.headers_mut() = headers;
    Ok(request)
}

/// Extracts `ServerName` from `uri`, stripping IPv6 brackets when present.
fn server_name(uri: &Uri) -> Result<ServerName<'static>, BoxError> {
    let host = uri.host().ok_or("no host in url")?;
    let host = host
        .strip_prefix('[')
        .and_then(|stripped| stripped.strip_suffix(']'))
        .unwrap_or(host);
    ServerName::try_from(host.to_owned()).map_err(|_| "invalid server name".into())
}

/// Builds a sensitive `Basic <base64>` HTTP header value from UTF-8 strings.
pub(super) fn basic_auth_header(username: &str, password: Option<&str>) -> HeaderValue {
    basic_auth_bytes(username.as_bytes(), password.map(str::as_bytes))
}

/// Builds a sensitive `Basic <base64>` HTTP header value from raw credential
/// octets (RFC 7617).
fn basic_auth_bytes(username: &[u8], password: Option<&[u8]>) -> HeaderValue {
    let password = password.unwrap_or(b"");
    let mut raw = Vec::with_capacity(username.len() + 1 + password.len());
    raw.extend_from_slice(username);
    raw.push(b':');
    raw.extend_from_slice(password);
    let encoded = BASE64.encode(&raw);
    let mut value = String::with_capacity("Basic ".len() + encoded.len());
    value.push_str("Basic ");
    value.push_str(&encoded);
    let mut header = HeaderValue::from_maybe_shared(Bytes::from(value))
        .expect("invariant: base64 ASCII is a valid HTTP header value");
    header.set_sensitive(true);
    header
}

/// Extracts URL embedded userinfo into a sensitive `Authorization: Basic`
/// header, decoding raw percent-encoded octets directly before Base64 encoding.
fn url_basic_auth(url: &Url) -> Option<HeaderValue> {
    let raw_user = url.username();
    let raw_pass = url.password();
    if raw_user.is_empty() && raw_pass.is_none() {
        return None;
    }
    let username = percent_decode_bytes(raw_user);
    let password = raw_pass.map(percent_decode_bytes);
    Some(basic_auth_bytes(&username, password.as_deref()))
}

/// Percent-decodes URL userinfo into raw octets without allocating when no `%`
/// is present.
fn percent_decode_bytes(input: &str) -> Cow<'_, [u8]> {
    let bytes = input.as_bytes();
    if !bytes.contains(&b'%') {
        return Cow::Borrowed(bytes);
    }
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_nibble(bytes[index + 1]), hex_nibble(bytes[index + 2]))
        {
            decoded.push((high << 4) | low);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    Cow::Owned(decoded)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
