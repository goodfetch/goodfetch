//! Zero-dependency leaf TLS provider and default Mozilla-roots client
//! configuration for engine transport and downstream sink crates (ADRs 0060
//! and 0126).

use std::io;
use std::path::Path;
use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use rustls::{ClientConfig, RootCertStore};

/// Select the workspace's rustls `ring` provider without changing the process
/// default.
#[must_use]
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
)]
pub fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Builds a rustls [`ClientConfig`] using the workspace `ring` provider, safe
/// default protocol versions, Mozilla `WebPKI` root certificates, optional
/// additional CA PEM certificates from `extra_ca_pem`, and no client auth.
///
/// # Errors
///
/// Returns an [`io::Error`] if `extra_ca_pem` cannot be read or parsed, or if
/// rustls rejects the certificate store or protocol configuration.
pub fn default_client_config(extra_ca_pem: Option<&Path>) -> io::Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = extra_ca_pem {
        let certs = CertificateDer::pem_file_iter(path).map_err(io::Error::other)?;
        for cert in certs {
            let cert = cert.map_err(io::Error::other)?;
            roots.add(cert).map_err(io::Error::other)?;
        }
    }
    let provider = Arc::new(ring_provider());
    ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)
        .map(|builder| builder.with_root_certificates(roots).with_no_client_auth())
}
