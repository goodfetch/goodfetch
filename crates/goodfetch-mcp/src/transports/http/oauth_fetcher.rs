//! Built-in HTTP/1.1 + rustls JSON fetcher for OAuth 2.1 authorization server
//! metadata and JWKS endpoints (no redirects, bounded size and timeout).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use url::Url;

use crate::oauth::OAuthMetadataFetcher;

/// Timeout for fetching OAuth 2.1 authorization server metadata or JWKS JSON.
const OAUTH_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum response body size accepted from an OAuth metadata or JWKS endpoint.
const MAX_OAUTH_METADATA_BYTES: usize = 256 * 1024;

/// Built-in HTTP/1.1 + rustls JSON fetcher for OAuth 2.1 authorization server
/// metadata and JWKS endpoints (no redirects, bounded size and timeout).
#[derive(Clone)]
pub struct HttpOAuthFetcher {
    tls: Arc<ClientConfig>,
}

impl HttpOAuthFetcher {
    /// Creates a fetcher trusting Mozilla's root certificates plus any
    /// `extra_roots` (for Operator-trusted CAs or test authorization server stubs).
    #[must_use]
    pub fn new(extra_roots: &[CertificateDer<'static>]) -> Self {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in extra_roots {
            let _ = roots.add(cert.clone());
        }
        let tls = ClientConfig::builder_with_provider(Arc::new(crate::oauth::ring_provider()))
            .with_safe_default_protocol_versions()
            .expect("invariant: ring provider supports safe TLS protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self { tls: Arc::new(tls) }
    }

    async fn get_json_inner(&self, raw_url: &str) -> Result<serde_json::Value, String> {
        let parsed =
            Url::parse(raw_url).map_err(|err| format!("invalid URL `{raw_url}`: {err}"))?;
        let use_tls = match parsed.scheme() {
            "https" => true,
            "http" => false,
            other => return Err(format!("unsupported URL scheme `{other}`")),
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("URL `{raw_url}` has no host"))?
            .to_owned();
        let port = parsed
            .port_or_known_default()
            .ok_or_else(|| format!("URL `{raw_url}` has no port"))?;
        let path_and_query = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_owned(),
        };
        let host_header = match parsed.port() {
            Some(explicit) => format!("{host}:{explicit}"),
            None => host.clone(),
        };

        #[expect(
            clippy::disallowed_types,
            reason = "the MCP transports module opens outbound TCP sockets to fetch OAuth 2.1 discovery/JWKS JSON (ADR 0060)"
        )]
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|err| format!("connect {host}:{port}: {err}"))?;

        let (status, collected) = if use_tls {
            let server_name = ServerName::try_from(host.clone())
                .map_err(|err| format!("invalid TLS server name `{host}`: {err}"))?;
            let connector = TlsConnector::from(Arc::clone(&self.tls));
            let tls_stream = connector
                .connect(server_name, tcp)
                .await
                .map_err(|err| format!("TLS handshake with {host}:{port}: {err}"))?;
            fetch_http1_body(tls_stream, &host_header, &path_and_query, raw_url).await?
        } else {
            fetch_http1_body(tcp, &host_header, &path_and_query, raw_url).await?
        };

        if status != StatusCode::OK {
            return Err(format!("HTTP {status} from `{raw_url}`"));
        }
        serde_json::from_slice(&collected)
            .map_err(|err| format!("parsing JSON from `{raw_url}`: {err}"))
    }
}

impl OAuthMetadataFetcher for HttpOAuthFetcher {
    fn fetch_json(
        &self,
        url: String,
    ) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, String>> + Send + '_>> {
        Box::pin(async move {
            tokio::time::timeout(OAUTH_FETCH_TIMEOUT, self.get_json_inner(&url))
                .await
                .map_err(|_| format!("timed out fetching `{url}`"))?
        })
    }
}

async fn fetch_http1_body<S>(
    stream: S,
    host_header: &str,
    path_and_query: &str,
    raw_url: &str,
) -> Result<(StatusCode, Bytes), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|err| format!("HTTP/1.1 handshake failed: {err}"))?;
    let request = Request::builder()
        .method(Method::GET)
        .uri(path_and_query)
        .header(header::HOST, host_header)
        .header(header::ACCEPT, "application/json")
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::new()))
        .map_err(|err| format!("building GET request: {err}"))?;
    let fetch = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|err| format!("HTTP GET failed: {err}"))?;
        let status = response.status();
        let body = Limited::new(response.into_body(), MAX_OAUTH_METADATA_BYTES)
            .collect()
            .await
            .map_err(|err| format!("reading body from `{raw_url}`: {err}"))?
            .to_bytes();
        Ok((status, body))
    };
    let mut conn = std::pin::pin!(conn);
    let mut fetch = std::pin::pin!(fetch);
    let mut conn_done = false;
    std::future::poll_fn(|cx| {
        if !conn_done && let std::task::Poll::Ready(conn_res) = conn.as_mut().poll(cx) {
            conn_done = true;
            if let Err(err) = conn_res {
                tracing::debug!(%err, "OAuth discovery HTTP connection closed");
            }
        }
        fetch.as_mut().poll(cx)
    })
    .await
}
