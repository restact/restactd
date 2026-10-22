//! ADR-0100 C.7a pin 7 — shutdown: a real `TelemetryGuard` flushes and
//! shuts the providers down on SIGTERM, bounded at 2 s (ADR-0100 D12). (`run()`
//! drops it after `rt.block_on(serve(..))` returns; that placement is not
//! load-bearing — see "What this file guards" below.)
//!
//! Two process-level tests, each driven by a real `kill -TERM <pid>`:
//! - (a) a live collector: spans ended just before SIGTERM, still sitting in
//!   the batch processor (whose default schedule is 5 s), reach the stub
//!   BEFORE the process exits;
//! - (b) a HUNG collector (accepts, reads, never answers): the host still
//!   exits within the bound, not after the 10 s export timeout (ADR-0100 D12).
//!   Its positive control — the hung stub DID receive an export request — is
//!   what makes the bound meaningful (a host that never exports would exit
//!   fast for the wrong reason).
//!
//! **The bound, derived.** 2 s (D12's flush+shutdown ceiling) + 2 s of
//! slack for everything else between SIGTERM and exit: axum's graceful drain
//! with no request in flight (milliseconds), runtime teardown, and process
//! exit, measured from the test's own `kill` call, scheduling included. 4 s
//! is still well under the 10 s export timeout, so a shutdown that waits out
//! the exporter's own timeout instead of the 2 s bound is caught. The TIMING
//! assertions run only at 1-minute load < 6 (the house gate for timing pins);
//! above it they print `SKIP(timing)` and the arrival/exit assertions still
//! run, with a 30 s hard ceiling.
//!
//! RED before C.7a: no exporter exists, so (a) never sees a span and (b)'s
//! control never sees a request.
//!
//! What this file guards is the 2 s CAP, not the shutdown's placement. The
//! mutation "shut down inside `block_on`" SURVIVED (C.7a implementer run and
//! review-C7a §1) and is an EQUIVALENT mutant: export runs on the SDK's own
//! threads (no tokio feature of the otlp/sdk crates is compiled in) and the
//! shutdown is thread-isolated behind a 2 s `recv_timeout`, so running it
//! inside `block_on` behaves identically. A shutdown that waited out the
//! exporter's 10 s timeout, or never returned, is what reddens (b).
#![cfg(feature = "otel")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "common/private_tempdir.rs"]
mod private_tempdir;
#[path = "support/c7a_host.rs"]
mod c7a_host;
#[path = "support/otlp_stub.rs"]
mod otlp_stub;

use std::time::{Duration, Instant};

use c7a_host::{loadavg1, HostProc};
use otlp_stub::{has_span_named, OtlpStub};

const EXIT_BOUND: Duration = Duration::from_secs(4);
const HARD_CEILING: Duration = Duration::from_secs(30);

fn timing_gate() -> bool {
    match loadavg1() {
        Some(l) if l < 6.0 => true,
        other => {
            eprintln!("SKIP(timing): 1-minute load {other:?} is not < 6; timing assertions skipped");
            false
        }
    }
}

/// Pin 7 (a): the pending spans are flushed on SIGTERM, before exit.
#[test]
fn c7a_pin7a_sigterm_flushes_pending_spans_before_exit() {
    let stub = OtlpStub::start();
    let mut host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic("pin7a");
    let before = stub.request_count();
    let t0 = Instant::now();
    host.sigterm();
    let status = host.wait_exit(HARD_CEILING);
    let took = t0.elapsed();
    assert!(
        status.is_some(),
        "pin 7: the host must exit after SIGTERM (still running after {HARD_CEILING:?}); stderr:\n{}",
        host.stderr_text()
    );
    // The process has exited: whatever it sent is already on the wire. Give
    // the stub's reader threads a moment to record it.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        has_span_named(&stub.requests(), "http.server"),
        "pin 7 (a): the `http.server` spans ended just before SIGTERM must reach the stub before \
         the process exits (shutdown flush). Requests before SIGTERM: {before}; stub saw:\n{}\n\
         stderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    if before > 0 {
        eprintln!(
            "NOTE: {before} request(s) had already reached the stub before SIGTERM (a scheduled \
             export ran early); the arrival half above then does not isolate the shutdown flush"
        );
    }
    if timing_gate() {
        assert!(
            took <= EXIT_BOUND,
            "pin 7 (a): exit took {took:?} after SIGTERM; the bound is {EXIT_BOUND:?} (2 s flush \
             ceiling + 2 s slack, see the header)"
        );
    }
}

/// Pin 7 (b): a hung collector cannot hold the exit past the bound.
#[test]
fn c7a_pin7b_hung_collector_exit_is_bounded() {
    let stub = OtlpStub::start_hanging();
    let mut host = HostProc::start(&[("OTEL_EXPORTER_OTLP_ENDPOINT", &stub.base_url())]);
    host.drive_traffic("pin7b");
    let t0 = Instant::now();
    host.sigterm();
    let status = host.wait_exit(HARD_CEILING);
    let took = t0.elapsed();
    assert!(
        status.is_some(),
        "pin 7 (b): with a hung collector the host must still exit after SIGTERM (still running \
         after {HARD_CEILING:?}); stderr:\n{}",
        host.stderr_text()
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        stub.request_count() > 0,
        "pin 7 (b) control: the hung collector must have RECEIVED an export request (else a fast \
         exit proves nothing about the bound); stub saw:\n{}\nstderr:\n{}",
        stub.summary(),
        host.stderr_text()
    );
    if timing_gate() {
        assert!(
            took <= EXIT_BOUND,
            "pin 7 (b): exit took {took:?} after SIGTERM against a hung collector; the flush is \
             bounded at 2 s (ADR-0100 D12), so the bound is {EXIT_BOUND:?} — never the 10 s export \
             timeout"
        );
    }
}
