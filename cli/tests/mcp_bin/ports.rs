//! The ports the listening bridges of this test binary use.

use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};

const FIRST: u16 = 20_000;
const COUNT: u16 = 12_000;

/// A port for a bridge this test starts, each handed out once. The range lies below the one the
/// system draws port 0 binds from, so no mock host can take a port before its bridge binds it.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // Test processes that run side by side start at different places.
    let start = (std::process::id() % 120) as u16 * 100;
    for _ in 0..COUNT {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(n < COUNT, "every test port is used");
        let port = FIRST + (start + n) % COUNT;
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free test port");
}

#[test]
fn a_port_is_handed_out_once_and_never_by_a_port_0_bind() {
    let ports: Vec<u16> = (0..64).map(|_| free_port()).collect();
    let distinct: std::collections::HashSet<_> = ports.iter().collect();
    assert_eq!(distinct.len(), ports.len(), "a port was handed out twice: {ports:?}");
    assert!(ports.iter().all(|p| *p < 32768), "a port 0 bind can take one of {ports:?}");
}
