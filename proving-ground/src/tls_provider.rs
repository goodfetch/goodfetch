//! Zero-dependency leaf TLS provider helper for the Proving ground.

/// The workspace's rustls `ring` crypto provider.
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
)]
pub(crate) fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
