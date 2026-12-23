//! Shared HTTP(S) client configuration.

use std::sync::Arc;

/// The rustls crypto provider used for all Bamdad HTTPS connections.
///
/// ring is pure Rust, so it needs no CMake or native toolchain when
/// cross-compiling for desktop and Android targets.
#[allow(deprecated)] // rustls deprecates ring only for lacking post-quantum support.
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Build a ureq agent configuration using rustls with the ring provider.
///
/// ureq's default `rustls` feature enables `aws-lc-rs`, which needs CMake and a
/// native build on every target. Bamdad uses the pure-Rust ring provider
/// explicitly instead.
pub fn agent_builder() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(crypto_provider())
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        // ureq 3 reads HTTP(S)_PROXY from the environment by default. Bamdad
        // chooses proxies explicitly so direct lookups stay direct.
        .proxy(None)
}
