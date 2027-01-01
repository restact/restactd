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
use std::net::TcpListener;

/// F-PORT bullet 1+2: `RESTACT_BIND=127.0.0.1:0` boots, the boot line names
/// the REAL (non-zero) port the OS chose, and that port actually answers
/// `/healthz` — not the literal `0` the host is told to bind.
fn f_port_bind_zero_reports_the_real_nonzero_port_and_it_answers_healthz() {
    let host = BoundHost::start("127.0.0.1:0", &[]);
    let port = host.port.unwrap_or_else(|| {
        panic!("boot line carried no parseable port at all: {:?}; stderr:\n{}", host.boot_line, host.stderr_text())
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
    fixed_bind_boot_line(free_port);
}

/// The check above holds when another process has the first port it picks.
fn f_port_fixed_bind_moves_on_from_a_taken_port() {
    let taken = TcpListener::bind("127.0.0.1:0").expect("hold a port");
    let taken = (taken.local_addr().expect("local_addr").port(), taken);
    let mut picks = 0;
    let port = fixed_bind_boot_line(|| {
        picks += 1;
        if picks == 1 {
            taken.0
        } else {
            free_port()
        }
    });
    assert!(picks > 1 && port != taken.0, "the host came up on a taken port: {picks} picks, bound {port}");
}

/// Boots on a fixed port from `pick` and checks the boot line; returns the port. Only an exit because the address is
/// in use picks again.
fn fixed_bind_boot_line(mut pick: impl FnMut() -> u16) -> u16 {
    const TRIES: usize = 5;
    let mut last = String::new();
    let (port, host) = (0..TRIES)
        .find_map(|_| {
            let port = pick();
            match BoundHost::try_start(&format!("127.0.0.1:{port}"), &[]) {
                Ok(host) => Some((port, host)),
                Err(exit) => {
                    assert!(exit.contains("Address already in use"), "{exit}");
                    last = exit;
                    None
                }
            }
        })
        .unwrap_or_else(|| panic!("every port was taken, {TRIES} times: {last}"));
    assert_eq!(
        host.boot_line,
        format!("REST:ACT host on http://127.0.0.1:{port}"),
        "a fixed-port boot line must stay byte-identical to today's text"
    );
    port
}

#[test]
fn adr0100_hardening_f_port_bound_addr_batch_01() {
    batch!(
        f_port_bind_zero_reports_the_real_nonzero_port_and_it_answers_healthz,
        f_port_fixed_bind_boot_line_is_byte_identical_to_today,
        f_port_fixed_bind_moves_on_from_a_taken_port,
    );
}
