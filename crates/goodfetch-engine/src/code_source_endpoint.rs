//! A two-factor `code_sources.<name>` outbound endpoint (ADR 0017, 2026-12-28
//! amendment; ticket #5216): routes all outbound code-source transports
//! (`gmail`, `microsoft_graph`, `endpoint`, `twilio` over HTTP; `imap` over
//! raw TCP or TLS without ALPN) through the engine's own HTTP client with
//! per-entry effective-layer egress classification, cached `Trust`,
//! `network.resolve`, `tls.client_certificates`, and RFC 8305 Happy Eyeballs.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use goodfetch_protocol::secrets::code_sources::CODE_SOURCES;
use goodfetch_protocol::settings::SettingsLayer;
use hyper::body::Bytes;
use hyper::header::{CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::{Method, Request};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::clock::Clock;
use crate::egress::{ConfiguredKind, EgressClass, EndpointPolicy, Gate};
use crate::http_client::{EndpointSettings, TcpStream, WholeFailure};
use crate::secrets::RunSecrets;
use crate::settings::Resolved;
use crate::tasks::BlockingThreads;
use crate::tls::ClientCertificates;

#[cfg(test)]
mod tests;

/// HTTP method supported by [`CodeSourceEndpoint::send`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    /// HTTP `GET`.
    Get,
    /// HTTP `POST`.
    Post,
}

/// An outbound HTTP request sent through [`CodeSourceEndpoint::send`].
#[derive(Clone, Debug)]
pub struct CodeSourceHttpRequest<'a> {
    /// Request method (`GET` or `POST`).
    pub method: HttpMethod,
    /// Absolute HTTP or HTTPS destination URL.
    pub url: &'a str,
    /// Validated request headers.
    pub headers: &'a [(String, String)],
    /// Optional request body as `(content_type, bytes)`.
    pub body: Option<(&'a str, Bytes)>,
}

/// An HTTP response returned by [`CodeSourceEndpoint::send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeSourceHttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response body bytes bounded by the caller limit and
    /// `network.max_body_size`.
    pub body: Bytes,
}

/// A raw TCP or TLS stream opened by [`CodeSourceEndpoint`] (used by IMAP).
#[derive(Debug)]
pub struct CodeSourceStream {
    stream: StreamKind,
}

#[derive(Debug)]
enum StreamKind {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl CodeSourceStream {
    /// Whether this stream is wrapped in TLS.
    pub fn is_secure(&self) -> bool {
        matches!(self.stream, StreamKind::Tls(_))
    }

    /// The negotiated ALPN protocol, if over TLS.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        match &self.stream {
            StreamKind::Plain(_) => None,
            StreamKind::Tls(tls) => tls.get_ref().1.alpn_protocol(),
        }
    }
}

impl AsyncRead for CodeSourceStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            StreamKind::Plain(tcp) => Pin::new(tcp).poll_read(context, buffer),
            StreamKind::Tls(tls) => Pin::new(tls.as_mut()).poll_read(context, buffer),
        }
    }
}

impl AsyncWrite for CodeSourceStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut self.get_mut().stream {
            StreamKind::Plain(tcp) => Pin::new(tcp).poll_write(context, bytes),
            StreamKind::Tls(tls) => Pin::new(tls.as_mut()).poll_write(context, bytes),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            StreamKind::Plain(tcp) => Pin::new(tcp).poll_flush(context),
            StreamKind::Tls(tls) => Pin::new(tls.as_mut()).poll_flush(context),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        match &mut self.get_mut().stream {
            StreamKind::Plain(tcp) => Pin::new(tcp).poll_shutdown(context),
            StreamKind::Tls(tls) => Pin::new(tls.as_mut()).poll_shutdown(context),
        }
    }
}

/// Outbound endpoint facade for one `code_sources.<name>` entry.
#[derive(Clone, Debug)]
pub struct CodeSourceEndpoint {
    endpoint: EndpointSettings,
}

impl CodeSourceEndpoint {
    /// Builds an endpoint facade for `code_sources.<source_name>` classified
    /// by its own effective settings layer and Exposed-Daemon status:
    /// - `OperatorPolicy`, `UserConfiguration`, `GroupMember`, and local
    ///   `ProjectConfiguration` entries obey `egress.no_private_endpoints`;
    /// - `Run`-layer entries and `ProjectConfiguration` entries sent to an
    ///   Exposed Daemon unconditionally enforce `EndpointPolicy::new(true)`
    ///   without applying the Run's page `domain_policy`.
    pub fn of(
        settings: &Resolved,
        source_name: &str,
        clock: Clock,
        blocking: BlockingThreads,
        endpoint_keys: Option<&RunSecrets>,
    ) -> Self {
        let layer = settings
            .entry_layer(&CODE_SOURCES, source_name)
            .or_else(|| {
                settings
                    .effective(&CODE_SOURCES)
                    .map(|effective| effective.layer)
            });
        let policy = effective_policy(
            layer,
            settings.on_an_exposed_daemon(),
            EndpointPolicy::of(settings),
        );
        let endpoint = EndpointSettings::of(settings, clock, blocking).with_policy(policy);
        let endpoint = match endpoint_keys {
            Some(keys) => {
                endpoint.presenting(ClientCertificates::for_endpoints(settings, keys.clone()))
            }
            None => endpoint,
        };
        Self { endpoint }
    }

    /// Strict fail-closed endpoint facade when no resolved settings snapshot
    /// is available.
    pub fn strict(clock: Clock, blocking: BlockingThreads) -> Self {
        Self {
            endpoint: EndpointSettings::strict(clock, blocking),
        }
    }

    /// The effective [`EndpointPolicy`] governing this code source.
    pub fn policy(&self) -> EndpointPolicy {
        self.endpoint.policy()
    }

    /// Pre-loads and caches `tls.trusted_cas` once on the blocking threads so
    /// subsequent poll iterations perform zero CA file opens.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting for `tls.trusted_cas` pre-loading
    /// without corrupting cache state; any blocking read already in flight
    /// completes cleanly and subsequent calls reuse or initialize the cached
    /// `Trust`.
    pub async fn preload_trust(&self) {
        self.endpoint.preload_trust().await;
    }

    /// Sends one HTTP or HTTPS request through the engine's HTTP client.
    ///
    /// # Errors
    ///
    /// [`WholeFailure`] when the egress policy refused the destination, its
    /// certificate or client certificate failed, the response exceeded the
    /// body limit, or the network connection failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the connection it opened.
    pub async fn send(
        &self,
        request: CodeSourceHttpRequest<'_>,
        limit: usize,
    ) -> Result<CodeSourceHttpResponse, WholeFailure> {
        let method = match request.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Post => Method::POST,
        };
        let mut builder = Request::builder().method(method).uri("/");
        for (name, value) in request.headers {
            let header_name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| WholeFailure::Network)?;
            let header_value = HeaderValue::from_str(value).map_err(|_| WholeFailure::Network)?;
            builder = builder.header(header_name, header_value);
        }
        let body_bytes = match request.body {
            Some((content_type, bytes)) => {
                let header_value =
                    HeaderValue::from_str(content_type).map_err(|_| WholeFailure::Network)?;
                builder = builder.header(CONTENT_TYPE, header_value);
                bytes
            }
            None => Bytes::new(),
        };
        let built = builder
            .body(body_bytes)
            .map_err(|_| WholeFailure::Network)?;
        let trust = self.endpoint.trust().await;
        let response = self
            .endpoint
            .send_whole_through(
                ConfiguredKind::CodeSource,
                Gate::Endpoint(self.endpoint.policy()),
                trust,
                request.url,
                built,
                limit,
            )
            .await?;
        Ok(CodeSourceHttpResponse {
            status: response.status().as_u16(),
            body: response.into_body(),
        })
    }

    /// Opens a plain TCP stream to `host:port` under this endpoint's egress
    /// policy via RFC 8305 Happy Eyeballs.
    ///
    /// # Errors
    ///
    /// [`WholeFailure::Refused`] when the egress policy refused the host or an
    /// address; [`WholeFailure::Network`] when lookup or dialing failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels any in-flight dial attempts.
    pub async fn open_tcp(
        &self,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<CodeSourceStream, WholeFailure> {
        let tcp = self
            .endpoint
            .connect(ConfiguredKind::CodeSource, named, host, port)
            .await?;
        Ok(CodeSourceStream {
            stream: StreamKind::Plain(tcp),
        })
    }

    /// Opens a TLS stream to `host:port` with `Alpn::Unnamed` (no ALPN
    /// protocol advertised), honoring cached `tls.trusted_cas` and
    /// `tls.client_certificates`.
    ///
    /// # Errors
    ///
    /// [`WholeFailure`] when the egress policy refused the host or an address,
    /// dialing failed, or the TLS handshake / certificate check failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the connection.
    pub async fn open_tls(
        &self,
        named: &str,
        host: &str,
        port: u16,
    ) -> Result<CodeSourceStream, WholeFailure> {
        let tcp = self
            .endpoint
            .connect(ConfiguredKind::CodeSource, named, host, port)
            .await?;
        let tls = self.endpoint.secure(host, tcp).await?;
        Ok(CodeSourceStream {
            stream: StreamKind::Tls(Box::new(tls)),
        })
    }
}

/// Computes the effective [`EndpointPolicy`] for a `code_sources.<name>` entry
/// from its effective layer and Exposed-Daemon state (ADR 0017, 2026-12-28
/// amendment).
fn effective_policy(
    layer: Option<SettingsLayer>,
    on_an_exposed_daemon: bool,
    configured_policy: EndpointPolicy,
) -> EndpointPolicy {
    let operator_configured = layer.is_some_and(|layer| {
        ConfiguredKind::CodeSource.classed().class(layer) == EgressClass::OperatorConfigured
            && !(layer == SettingsLayer::ProjectConfiguration && on_an_exposed_daemon)
    });
    if operator_configured {
        configured_policy
    } else {
        EndpointPolicy::new(true)
    }
}
