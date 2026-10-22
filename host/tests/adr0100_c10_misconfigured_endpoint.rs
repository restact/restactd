//! ADR-0100 D3(iv) — the misconfigured-endpoint control (ADR-0100 C.10).
//!
//! `OTEL_EXPORTER_OTLP_ENDPOINT` points at a port GUARANTEED closed
//! (`c7a_host::free_port()` — reserved-and-dropped, never bound by anything
//! in this test). D3's own text: "the misconfigured-endpoint control:
//! endpoint at a closed port, host boots, `/healthz` and `/readyz` stay 200,
//! no request exceeds its bound, the line says `export=failed(...)`". M-1
//! (ADR-0100 C.10 ruling) found that last clause FALSE as implemented: the
//! post-init `force_flush()` (D3's mechanism paragraph) has nothing queued
//! at boot — no span or log record has been created yet — so it returns
//! trivially successful regardless of whether the endpoint is reachable, and
//! the boot line ALWAYS reads `export=ok`. This file pins the four
//! liveness/bound clauses that ARE true, plus that M-1 fact, rather than a
//! reachability probe this ADR's own C.10 ruling explicitly declines to add.
//!
//! RED before C.10: none of this needed C.10 code — C.7a's exporter/boot
//! line and C.7a's shutdown bound already exist. This file is new coverage
//! of an existing mechanism (the closed-port shape specifically, as opposed
//! to `adr0100_c7a_shutdown.rs`'s live/hung-collector shapes), so it is
//! GREEN against unmodified C.7a–C.9 code.
//!
//! This file's shutdown assertion is NOT sensitive to removing/inflating
//! `telemetry.rs`'s `SHUTDOWN_BOUND`: a closed port refuses the connection
//! instantly (ECONNREFUSED), so shutdown here finishes fast regardless of
//! the bound's value — a closed port is inherently insensitive to a
//! shutdown-flush timeout. The bound itself is pinned by
//! `adr0100_c7a_shutdown.rs::c7a_pin7b_hung_collector_exit_is_bounded`,
//! whose hung-collector endpoint (accepts, never answers) is the shape that
//! actually blocks on the bound; removing/inflating `SHUTDOWN_BOUND` reddens
//! that test, not this one (review-C10.md B-2(a); verified live,
//! state-C10.md §Mutations).
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --features otel
//! --test adr0100_c10_misconfigured_endpoint`.
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;

use std::time::{Duration, Instant};

use c7a_host::{free_port, HostProc};

/// ADR-0100 D12's 2s shutdown bound + 2s slack for everything else between
/// `kill -TERM` and process exit — the same derivation
/// `adr0100_c7a_shutdown.rs` uses for its own `EXIT_BOUND`.
const EXIT_BOUND: Duration = Duration::from_secs(4);

#[test]
fn c10_d3iv_misconfigured_endpoint_boots_healthy_and_shuts_down_bounded() {
    let closed = free_port();
    let endpoint = format!("http://127.0.0.1:{closed}");
    let mut host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint)]);

    // "the host boots" + "/healthz and /readyz stay 200" — `HostProc::start`
    // already polled `/healthz` to 200 before returning, but poll again here
    // (bounded) to make the assertion explicit and independent of the
    // harness's own bring-up check, and check `/readyz` too.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut healthz_ok = false;
    let mut readyz_status = 0u16;
    while Instant::now() < deadline {
        healthz_ok = ureq::get(&format!("{}/healthz", host.base))
            .call()
            .ok()
            .and_then(|r| r.into_body().read_to_string().ok())
            .as_deref()
            == Some("ok\n");
        readyz_status = c7a_host::status_of(ureq::get(&format!("{}/readyz", host.base)).call());
        if healthz_ok && readyz_status == 200 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        healthz_ok,
        "D3(iv): /healthz must answer 200 with a closed-port OTLP endpoint configured; stderr:\n{}",
        host.stderr_text()
    );
    assert_eq!(
        readyz_status,
        200,
        "D3(iv): /readyz must answer 200 with a closed-port OTLP endpoint configured; stderr:\n{}",
        host.stderr_text()
    );

    // "no request exceeds its bound" — a normal data-plane round trip
    // completes promptly; export runs on the SDK's own background thread
    // (D2/D9), so a closed port must never block a foreground request.
    let request_bound = Duration::from_secs(5);
    let started = Instant::now();
    host.drive_traffic("c10d3iv");
    assert!(
        started.elapsed() < request_bound,
        "D3(iv): a normal request must finish within {request_bound:?} even with the OTLP endpoint \
         unreachable; took {:?}",
        started.elapsed()
    );

    // M-1: the boot line ALWAYS reads `export=ok` — nothing was queued at
    // the post-init flush, so it cannot observe the closed port at all. This
    // is the CORRECTED text (D3(iv)'s "export=failed(...)" clause does not
    // hold as implemented); pinned here so a change to the flush's timing
    // (e.g., queuing something before the boot-line flush) is caught in
    // EITHER direction.
    let stderr = host.stderr_text();
    let telemetry_lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("telemetry:")).collect();
    assert_eq!(
        telemetry_lines,
        vec![format!("telemetry: otlp {endpoint} traces,metrics,logs sampler=1.0 enduser=raw export=ok")],
        "D3(iv)/M-1: the boot line must read export=ok even with a closed-port endpoint (nothing is \
         queued yet at the post-init flush); stderr:\n{stderr}"
    );

    // "SIGTERM exits within the bounded shutdown flush" (the C.7a 2s bound
    // plus slack).
    let sigterm_at = Instant::now();
    host.sigterm();
    let exited = host.wait_exit(EXIT_BOUND);
    assert!(
        exited.is_some(),
        "D3(iv): the host must exit within {EXIT_BOUND:?} of SIGTERM even with the OTLP endpoint \
         unreachable; stderr:\n{}",
        host.stderr_text()
    );
    assert!(
        sigterm_at.elapsed() < EXIT_BOUND,
        "D3(iv): SIGTERM-to-exit must stay within {EXIT_BOUND:?}; took {:?}",
        sigterm_at.elapsed()
    );
}
