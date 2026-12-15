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
use crate::c7a_host;
use crate::otlp_stub;

use crate::private_tempdir;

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
    let dir = private_tempdir::private_tempdir();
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
fn empty_otlp_certificate_variable_does_not_refuse() {
    let stub = OtlpStub::start();
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("OTEL_EXPORTER_OTLP_CERTIFICATE", ""),
    ]);
    host.drive_traffic("emptycert");
    assert!(stub.wait_for(EXPORT_WAIT, |r| has_span_named(r, "http.server")), "{}", stub.summary());
}

// ---------------------------------------------------------------------------
// Residuals R1-R3 (restact#161 re-review).
// ---------------------------------------------------------------------------

/// R1: the trust-store fatal is for an EMPTY STORE only. A malformed `https://`
/// URL fails the exporter build for a different reason, and telling the
/// operator to "install ca-certificates" for a typo'd URL is confidently
/// wrong. The system store is left intact here (default `SSL_CERT_*`), so any
/// build failure is the URL's. Whatever the refusal says, it must NOT blame the
/// trust store and it must still refuse (never boot with a dead exporter).
fn malformed_https_endpoint_is_not_blamed_on_the_trust_store() {
    let mut failures = Vec::new();
    // Each is `https://` followed by something no HTTP client can parse as an
    // authority. (The refusal gates earlier in boot -- userinfo, `?`/`#`, scheme
    // -- do not catch these; they reach the exporter build.)
    for bad in [
        "https://exa mple.com",
        "https://[::1",
        "https://:notaport",
        "https://",
    ] {
        let (stderr, status) =
            spawn_expect_exit(&[("OTEL_EXPORTER_OTLP_ENDPOINT", bad)], REFUSAL_WAIT);
        let fatals = fatal_lines(&stderr).join("\n");
        match status {
            // A value the builder accepts lazily (it only fails at send time) is
            // out of R1's scope; the case is skipped, but at least one must bite
            // (asserted below) so the test is never wholly vacuous.
            None => continue,
            Some(st) if st.success() => continue,
            Some(_) => {}
        }
        // Positive pin: the refusal must be the plain Exporter text, not merely
        // "not the trust store" (an `EndpointScheme` mapping also avoids the blame).
        if !fatals.contains("could not build the OTLP") || fatals.contains("must be an http://") {
            failures.push(format!(
                "{bad:?}: fatal is not the Exporter refusal (`could not build the OTLP ... exporter from ...`):\n{fatals}"
            ));
        }
        for blame in ["trust store", "ca-certificates", "SSL_CERT_FILE"] {
            if fatals.contains(blame) {
                failures.push(format!(
                    "{bad:?}: fatal blames the trust store ({blame:?}):\n{fatals}"
                ));
            }
        }
        failures.push(String::new()); // marks "this case refused" -- see the filter below
    }
    let refused = failures.iter().filter(|f| f.is_empty()).count();
    let blamed: Vec<_> = failures.into_iter().filter(|f| !f.is_empty()).collect();
    assert!(blamed.is_empty(), "{}", blamed.join("\n---\n"));
    assert!(
        refused > 0,
        "no malformed https:// value was refused at boot -- the exporter build accepts them all lazily, \
         so R1's premise cannot be exercised; pick values that fail the build"
    );
}

/// R2: the plaintext (`http://`) signal's own client carries `EXPORT_TIMEOUT`
/// (10 s). A collector that accepts the connection and never answers must be
/// cut off by that timeout. Dropping `.timeout(EXPORT_TIMEOUT)` from
/// `with_scheme_client` leaves reqwest's blocking default (30 s), so the
/// connection would still be open at the 25 s deadline below.
fn http_client_gives_up_on_a_black_hole_collector_within_the_export_timeout() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::time::Instant;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let endpoint = format!("http://127.0.0.1:{port}/v1/traces");
    let host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", endpoint.as_str()),
        // Flush spans promptly so the first export lands early in the window.
        ("OTEL_BSP_SCHEDULE_DELAY", "200"),
    ]);
    let (waiter_tx, waiter_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let accepted = Instant::now();
        conn.set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut buf = [0u8; 4096];
        let deadline = accepted + Duration::from_secs(25);
        loop {
            match conn.read(&mut buf) {
                Ok(0) => {
                    let _ = waiter_tx.send(Some(accepted.elapsed()));
                    return;
                }
                Ok(_) => {} // the request itself; never answer it
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => {
                    let _ = waiter_tx.send(Some(accepted.elapsed()));
                    return;
                }
            }
            if Instant::now() > deadline {
                let _ = waiter_tx.send(None);
                return;
            }
        }
    });
    host.drive_traffic("blackhole");
    let closed_after = waiter_rx
        .recv_timeout(Duration::from_secs(60))
        .expect("the black-hole collector never saw an export connection")
        .unwrap_or_else(|| {
            panic!(
                "the exporter held a connection to an unresponsive collector for 25 s -- \
                 the http:// client has no 10 s timeout; stderr:\n{}",
                host.stderr_text()
            )
        });
    assert!(
        closed_after >= Duration::from_secs(5) && closed_after <= Duration::from_secs(20),
        "the client must give up near EXPORT_TIMEOUT (10 s), gave up after {closed_after:?}"
    );
}

/// R3: control for N2's refusal. The certificate variables are refused only
/// where an exporter is being built; with NO endpoint configured the host
/// never builds one, so a stray certificate variable (inherited from a shared
/// environment) must not stop the host booting.
fn certificate_variables_do_not_refuse_when_no_exporter_is_built() {
    for var in [
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_KEY",
        "OTEL_EXPORTER_OTLP_TRACES_CERTIFICATE",
    ] {
        // `HostProc::start` panics if the host does not come up.
        let host = HostProc::start(&[(var, "/nonexistent/NOEXPORTER.pem")]);
        assert_eq!(host.get("/healthz"), 200, "{var}: host must boot and serve");
    }
}

#[test]
fn adr0100_otlp_tls_batch_01() {
    batch!(
        https_generic_endpoint_exports_spans_when_the_certificate_is_trusted,
        https_per_signal_traces_endpoint_exports_spans_when_trusted,
        https_endpoint_with_an_untrusted_certificate_is_rejected_and_the_host_stays_up,
        http_endpoint_boots_and_exports_with_an_empty_trust_store,
    );
}

#[test]
fn adr0100_otlp_tls_batch_02() {
    batch!(
        https_endpoint_with_an_empty_trust_store_is_refused_naming_the_store,
        mixed_http_and_https_signals_each_get_the_right_client,
        unsupported_otlp_certificate_variables_are_refused_naming_the_variable,
        empty_otlp_certificate_variable_does_not_refuse,
    );
}

#[test]
fn adr0100_otlp_tls_batch_03() {
    batch!(
        malformed_https_endpoint_is_not_blamed_on_the_trust_store,
        http_client_gives_up_on_a_black_hole_collector_within_the_export_timeout,
        certificate_variables_do_not_refuse_when_no_exporter_is_built,
    );
}
