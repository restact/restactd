//! F-PORT (part B): `lib.rs`'s boot line prints the CONFIGURED `RESTACT_BIND`
//! string, not the address the OS actually bound. That is invisible for a
//! fixed port (the two happen to be the same string) but breaks completely
//! for `RESTACT_BIND=<host>:0` — an OS-chosen ephemeral port — where the
//! line today prints the literal `:0` a caller can never dial.
//!
//! RED today: `f_port_bind_zero_reports_the_real_nonzero_port_and_it_answers_healthz`
//! parses the boot line's own port and expects it non-zero and live; it
//! currently sees `0` and fails to connect. GREEN today (a control, kept
//! green through the fix): `f_port_fixed_bind_boot_line_is_byte_identical_to_today`
//! pins that the existing fixed-port shape never changes byte-for-byte —
//! downstream embedders and the C.7a harness (`support/c7a_host.rs`) parse this exact
//! line.
//!
//! Run: `RESTACT_REQUIRE_JS=1 cargo test -p restactd --test adr0100_otel -- adr0100_hardening_f_port_bound_addr::`.

use crate::bound_port;

use bound_port::{free_port, BoundHost};

/// F-PORT bullet 1+2: `RESTACT_BIND=127.0.0.1:0` boots, the boot line names
/// the REAL (non-zero) port the OS chose, and that port actually answers
/// `/healthz` — not the literal `0` the host is told to bind.
fn f_port_bind_zero_reports_the_real_nonzero_port_and_it_answers_healthz() {
    let host = BoundHost::start("127.0.0.1:0", &[]);
    let port = host.port.unwrap_or_else(|| {
        panic!(
            "boot line carried no parseable port at all: {:?}; stderr:\n{}",
            host.boot_line,
            host.stderr_text()
        )
    });
    assert_ne!(
        port, 0,
        "RESTACT_BIND=127.0.0.1:0 must report the port the OS actually bound, never the \
         literal configured 0; boot line was {:?}",
        host.boot_line
    );
    let resp = ureq::get(&format!("http://127.0.0.1:{port}/healthz")).call();
    assert!(
        matches!(&resp, Ok(r) if r.status().as_u16() == 200),
        "the port named on the boot line ({port}) must itself answer /healthz 200; got {resp:?}; \
         boot line was {:?}; stderr:\n{}",
        host.boot_line,
        host.stderr_text()
    );
}

/// F-PORT bullet 3: a FIXED port's boot line is byte-identical to today's
/// text — the format downstream embedders and `support/c7a_host.rs`'s `HostProc`
/// identity check both parse must never change shape.
fn f_port_fixed_bind_boot_line_is_byte_identical_to_today() {
    let port = free_port();
    let host = BoundHost::start(&format!("127.0.0.1:{port}"), &[]);
    assert_eq!(
        host.boot_line,
        format!("REST:ACT host on http://127.0.0.1:{port}"),
        "a fixed-port boot line must stay byte-identical to today's text"
    );
}

#[test]
fn adr0100_hardening_f_port_bound_addr_batch_01() {
    batch!(
        f_port_bind_zero_reports_the_real_nonzero_port_and_it_answers_healthz,
        f_port_fixed_bind_boot_line_is_byte_identical_to_today,
    );
}
