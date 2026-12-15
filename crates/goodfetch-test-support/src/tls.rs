//! Shared rustls `ring` crypto provider helper for workspace tests and test
//! fixtures (CH-09): centralizes the single `deprecated` waiver needed while
//! `rustls` 0.23.48+ deprecates `ring::default_provider` in favor of
//! `aws-lc-rs`.

/// Returns the workspace's `rustls` `ring` crypto provider.
#[must_use]
#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecated ring::default_provider for lacking post-quantum algorithms; workspace uses ring rather than aws-lc-rs"
)]
pub fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Installs the workspace's `rustls` `ring` crypto provider as the process
/// default if none has been installed yet.
pub fn install_ring_provider() {
    let _ = ring_provider().install_default();
}

#[cfg(test)]
mod tests {
    use super::{install_ring_provider, ring_provider};

    #[test]
    fn ring_provider_is_usable_and_install_is_idempotent() {
        assert_ne!(
            ring_provider().cipher_suites,
            [] as [rustls::SupportedCipherSuite; 0]
        );
        install_ring_provider();
        install_ring_provider();
    }
}
