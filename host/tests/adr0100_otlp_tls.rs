//! ADR-0100 D12 amendment (2026-09-30) -- optional TLS for the OTLP exporter.
//!
//! Chris, 2026-09-30: "If it is an easy change, I'd like to add the ability to
//! have it be encrypted as an option." The scheme IS the option: an
//! `https://` endpoint exports over rustls (ring provider, the system CA
//! store via the platform verifier), an `http://` endpoint is unchanged, and
//! there is NO skip-verify knob anywhere.
//!
//! The trust root under test is the system store as the platform verifier
//! reads it on Linux (`rustls-native-certs`): `SSL_CERT_FILE` replaces the
//! store with one PEM file. That is both the operator's private-CA story and
//! the test's injection point.
//!
//! - trusted: a TLS stub whose self-signed certificate is the trust root ->
//!   spans arrive over https, on the generic AND the per-signal variable.
//! - untrusted: the same stub, but the host trusts a DIFFERENT certificate ->
//!   the handshake fails, NOTHING is recorded, the host stays up (export
//!   failures never take the host down, D3). This is the "verification is
//!   on" proof; a skip-verify build would record spans here.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::time::Duration;

use c7a_host::HostProc;
use otlp_stub::{has_span_named, OtlpStub};

const EXPORT_WAIT: Duration = Duration::from_secs(20);

#[test]
fn https_generic_endpoint_exports_spans_when_the_certificate_is_trusted() {
    let stub = OtlpStub::start_tls();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("SSL_CERT_FILE", stub.ca_file().to_str().unwrap()),
    ]);
    host.drive_traffic("tlsgen");
    assert!(
        stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")),
        "an https:// OTLP endpoint with a trusted certificate must export spans; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    assert!(stub.requests().iter().all(|r| r.path.starts_with("/v1/")), "{}", stub.summary());
}

#[test]
fn https_per_signal_traces_endpoint_exports_spans_when_trusted() {
    let stub = OtlpStub::start_tls();
    let ep = format!("{}/v1/traces", stub.base_url());
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &ep),
        ("SSL_CERT_FILE", stub.ca_file().to_str().unwrap()),
    ]);
    host.drive_traffic("tlssig");
    assert!(
        stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")),
        "a per-signal https:// traces endpoint must export; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

#[test]
fn https_endpoint_with_an_untrusted_certificate_is_rejected_and_the_host_stays_up() {
    let stub = OtlpStub::start_tls();
    // A DIFFERENT self-signed certificate is the only trust root.
    let other = OtlpStub::start_tls();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("SSL_CERT_FILE", other.ca_file().to_str().unwrap()),
    ]);
    host.drive_traffic("tlsbad");
    // The exporter DID try: wait for a TCP connection to the collector.
    let deadline = std::time::Instant::now() + EXPORT_WAIT;
    while stub.connection_count() == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(stub.connection_count() > 0, "the exporter never connected (control); stderr:\n{}", host.stderr_text());
    // Give a full batch-schedule cycle for a (wrongly) accepted export to land.
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(
        stub.request_count(),
        0,
        "certificate verification is ON: an untrusted certificate must never receive an export; saw:\n{}",
        stub.summary()
    );
    assert_eq!(host.get("/healthz"), 200, "a failing exporter never takes the host down");
}
