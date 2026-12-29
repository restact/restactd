//! TLS for this host's `ureq` agents.

use std::sync::Arc;

/// `ureq::Agent::config_builder()` with the `ring` provider named: ureq is built without a provider
/// (ADR-0133 decision 3, no aws-lc-rs) and panics on `https` without one. Roots and verification stay
/// at ureq's defaults, and no process-wide provider is installed (an embedder owns that).
pub(crate) fn agent_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build();
    ureq::Agent::config_builder().tls_config(tls)
}
