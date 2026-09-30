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
//! the test's injection point. `cargo test` injects `SSL_CERT_DIR` (and
//! `SSL_CERT_FILE`) into every test process, so each test here overrides
//! BOTH (`SSL_CERT_DIR=""`, via `store_env`); otherwise "the only trust root"
//! is false and an empty-store test is vacuous (the review's B1 hid there).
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

use c7a_host::{fatal_lines, spawn_expect_exit, HostProc};
use otlp_stub::{has_span_named, OtlpStub};

const EXPORT_WAIT: Duration = Duration::from_secs(20);
const REFUSAL_WAIT: Duration = Duration::from_secs(15);

/// `SSL_CERT_FILE` = `file`, and `SSL_CERT_DIR` emptied, so `file` is the ONLY
/// trust source the platform verifier can see.
fn store_env(file: &str) -> [(&str, &str); 2] {
    [("SSL_CERT_FILE", file), ("SSL_CERT_DIR", "")]
}

#[test]
fn https_generic_endpoint_exports_spans_when_the_certificate_is_trusted() {
    let stub = OtlpStub::start_tls();
    let [f, d] = store_env(stub.ca_file().to_str().unwrap());
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), f, d]);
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
    let [f, d] = store_env(stub.ca_file().to_str().unwrap());
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &ep), f, d]);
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
    let [f, d] = store_env(other.ca_file().to_str().unwrap());
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), f, d]);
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

/// An empty PEM file: a trust store with no roots at all.
fn empty_store() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("empty.pem");
    std::fs::write(&f, "").unwrap();
    let p = f.to_str().unwrap().to_string();
    (dir, p)
}

/// B1 (review of PR #161): an `http://` endpoint must boot and export on a
/// host with NO CA trust store, exactly as before TLS existed (a slim
/// container image ships no `ca-certificates`). The store is emptied through
/// BOTH `SSL_CERT_FILE` and `SSL_CERT_DIR` -- overriding only the first is
/// vacuous under cargo.
#[test]
fn http_endpoint_boots_and_exports_with_an_empty_trust_store() {
    let stub = OtlpStub::start();
    let (_d, empty) = empty_store();
    let [f, d] = store_env(&empty);
    let host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), f, d]);
    host.drive_traffic("emptyhttp");
    assert!(
        stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")),
        "an http:// endpoint must not need a CA store; saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
}

/// N3: an `https://` endpoint with an empty store fails fast, and the message
/// names the store, `ca-certificates` and `SSL_CERT_FILE` -- not the URL.
#[test]
fn https_endpoint_with_an_empty_trust_store_is_refused_naming_the_store() {
    let stub = OtlpStub::start_tls();
    let (_d, empty) = empty_store();
    let [f, d] = store_env(&empty);
    let (stderr, status) =
        spawn_expect_exit(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), f, d], REFUSAL_WAIT);
    let status = status.unwrap_or_else(|| panic!("the host booted with https:// and an empty store; stderr:\n{stderr}"));
    assert!(!status.success(), "must exit non-zero; stderr:\n{stderr}");
    let fatals = fatal_lines(&stderr).join("\n");
    for want in ["trust store", "ca-certificates", "SSL_CERT_FILE"] {
        assert!(fatals.contains(want), "the fatal must mention {want:?}; fatal lines:\n{fatals}");
    }
    assert!(!fatals.contains("is it an http://"), "must not blame the URL; fatal lines:\n{fatals}");
}

/// Mixed per-signal endpoints: traces over https (trusted via the file), logs
/// over plaintext http. Each signal must get the right client: the https one
/// verifies against the file, the http one needs no store at all.
#[test]
fn mixed_http_and_https_signals_each_get_the_right_client() {
    let tls = OtlpStub::start_tls();
    let plain = OtlpStub::start();
    let traces = format!("{}/v1/traces", tls.base_url());
    let logs = format!("{}/v1/logs", plain.base_url());
    let [f, d] = store_env(tls.ca_file().to_str().unwrap());
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &traces),
        ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", &logs),
        f,
        d,
    ]);
    host.drive_traffic("mixed");
    assert!(
        tls.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")),
        "https traces must export; saw:\n{}\nstderr:\n{}",
        tls.summary(),
        host.stderr_text()
    );
    assert!(
        plain.wait_for(EXPORT_WAIT, |r| !otlp_stub::log_records(r).is_empty()),
        "http logs must export; saw:\n{}\nstderr:\n{}",
        plain.summary(),
        host.stderr_text()
    );
    // The plaintext client must not have been handed the https signal or vice versa.
    assert!(tls.requests().iter().all(|r| r.path == "/v1/traces"), "{}", tls.summary());
    assert!(plain.requests().iter().all(|r| r.path == "/v1/logs"), "{}", plain.summary());
}

/// N2: the client-TLS variables are never read by the exporter, so they are
/// refused at boot -- naming the variable, never echoing the value, pointing
/// at `SSL_CERT_FILE`/`SSL_CERT_DIR`.
#[test]
fn unsupported_otlp_certificate_variables_are_refused_naming_the_variable() {
    let mut failures = Vec::new();
    for sig in ["", "TRACES_", "METRICS_", "LOGS_"] {
        for kind in ["CERTIFICATE", "CLIENT_CERTIFICATE", "CLIENT_KEY"] {
            let var = format!("OTEL_EXPORTER_OTLP_{sig}{kind}");
            let stub = OtlpStub::start();
            let value = "/nonexistent/CERTSENTINELq.pem";
            let (stderr, status) = spawn_expect_exit(
                &[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()), (var.as_str(), value)],
                REFUSAL_WAIT,
            );
            match status {
                None => {
                    failures.push(format!("{var}: the host booted; stderr:\n{stderr}"));
                    continue;
                }
                Some(st) if st.success() => failures.push(format!("{var}: exited 0")),
                Some(_) => {}
            }
            let fatals = fatal_lines(&stderr).join("\n");
            if !fatals.contains(&var) {
                failures.push(format!("{var}: no fatal names it; fatals:\n{fatals}"));
            }
            if !fatals.contains("SSL_CERT_FILE") || !fatals.contains("not supported") {
                failures.push(format!("{var}: fatal must say 'not supported' and point at SSL_CERT_FILE:\n{fatals}"));
            }
            if stderr.contains("CERTSENTINELq") {
                failures.push(format!("{var}: the value was echoed:\n{stderr}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

/// Control for N2: an EMPTY certificate variable is not a configuration.
#[test]
fn empty_otlp_certificate_variable_does_not_refuse() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("OTEL_EXPORTER_OTLP_CERTIFICATE", ""),
    ]);
    host.drive_traffic("emptycert");
    assert!(stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")), "{}", stub.summary());
}
