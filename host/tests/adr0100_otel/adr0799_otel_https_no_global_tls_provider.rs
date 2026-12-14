//! restact#799 (ADR-0133): telemetry init with an `https://` OTLP endpoint must not install a
//! process-wide rustls provider. The default stays unset and an embedder's own
//! `install_default()` succeeds afterwards. ONE test per file (process-global state, and `init`
//! installs the exporters only once per process).

#![cfg(feature = "otel")]
use restactd::telemetry::{init, TelemetryConfig};

#[test]
fn https_endpoint_telemetry_init_leaves_the_process_default_provider_unset() {
    crate::run_in_fresh_process("adr0799_otel_https_no_global_tls_provider::https_endpoint_telemetry_init_leaves_the_process_default_provider_unset", || {
        https_endpoint_telemetry_init_leaves_the_process_default_provider_unset_inner();
    });
}

fn https_endpoint_telemetry_init_leaves_the_process_default_provider_unset_inner() {
    // Only test in this binary, so nothing else touches the environment.
    for k in [
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_SDK_DISABLED",
        "RESTACT_WORKER",
        "RESTACT_LOG",
        "RESTACT_LOG_FORMAT",
    ] {
        std::env::remove_var(k);
    }
    // A closed local port: exporter construction never connects.
    std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "https://127.0.0.1:1");
    let config = TelemetryConfig::from_env();
    assert!(config.endpoint.is_some(), "harness: the endpoint must be admitted");
    let guard = init(config).expect("telemetry::init with a https endpoint must succeed");

    assert!(
        rustls::crypto::CryptoProvider::get_default().is_none(),
        "telemetry init installed a process-wide rustls provider (restact#799)"
    );
    // ring stays the provider (ADR-0133 decision 3); rustls 0.23.48 deprecates it for lacking post-quantum key exchange (restactd#1993).
    #[allow(deprecated)]
    rustls::crypto::ring::default_provider()
        .install_default()
        .expect("an embedder's own install_default() must succeed after telemetry init");
    drop(guard);
}
