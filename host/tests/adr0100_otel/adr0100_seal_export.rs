//! No `seal` request, accepted or refused, puts the value in an exported span, log or metric (ADR-0087, ADR-0100).
//!
//! Run: `cargo test -p restactd --features otel --test adr0100_otel -- adr0100_seal_export::`.

#![cfg(feature = "otel")]
use std::time::Duration;

use crate::c7a_host::{status_of, HostProc};
use crate::otlp_stub::{needle_hits, OtlpStub};

const HEADER: &str = "X-Seal-Subject";
/// The subject is exported as `enduser.id`, so it shows the export is being captured.
const PLANT: &str = "sealplantsubject7q";
const CANARY: &str = "sealcanary4f27b3e6c1a9";

#[test]
fn a_sealed_value_is_in_no_export() {
    let stub = OtlpStub::start();
    let secrets = crate::private_tempdir::private_tempdir();
    let url = format!("file:{}", secrets.path().join("secrets.json").display());
    let mut host = HostProc::start(&[
        ("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url()),
        ("RESTACT_SECRETS_URL", &url),
        ("RESTACT_SECRETS_MOUNT", "ws/{ws}/secrets/{name}"),
        ("RESTACT_TRUSTED_IDENTITY_HEADER", HEADER),
        ("RESTACT_LOG", "trace"),
        ("RESTACT_ACCESS_LOG", "1"),
        ("RESTACT_ACCESS_LOG_INVOCATIONS", "1"),
    ]);
    let seal = |body: String| {
        status_of(
            ureq::post(&format!("{}/act/ws/w1/secrets/stripe-key:seal", host.base))
                .header("Content-Type", "application/json")
                .header(HEADER, PLANT)
                .send(&body),
        )
    };
    assert_eq!(seal(format!(r#"{{"value":"{CANARY}"}}"#)), 200, "accepted");
    assert_eq!(seal(format!(r#"{{"value":"{CANARY}","ifVersion":"9"}}"#)), 412, "refused on ifVersion");
    assert_eq!(seal(format!(r#"{{"value":"{CANARY}""#)), 400, "malformed");
    assert_eq!(seal(format!(r#"{{"value":"v","{CANARY}":1}}"#)), 400, "a member named as the value");
    let read = ureq::get(&format!("{}/act/ws/w1/secrets/stripe-key", host.base)).header(HEADER, PLANT).call();
    assert_eq!(status_of(read), 200);
    // A clean shutdown flushes every batch.
    host.sigterm();
    assert!(host.wait_exit(Duration::from_secs(30)).is_some(), "the host did not stop");
    let requests = stub.requests();
    assert!(!needle_hits(&requests, PLANT).is_empty(), "the planted subject was never exported");
    assert_eq!(needle_hits(&requests, CANARY), Vec::<String>::new(), "the value left in an export");
    assert!(!host.stderr_text().contains(CANARY), "the value reached stderr");
}
