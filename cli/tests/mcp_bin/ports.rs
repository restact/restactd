//! The ports the listening bridges of this test binary use.

use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::OnceLock;
use tokio::net::TcpSocket;

const FIRST: u16 = 20_000;
const SLOTS: u16 = 30;
const SLOT_SIZE: u16 = 400;

/// A port for a bridge this test starts, each handed out once. The range lies below the one the
/// system draws port 0 binds from, so no mock host can take a port before its bridge binds it.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(1);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(n < SLOT_SIZE, "every port of this process's slot is used");
        let port = slot() + n;
        if claim(port).is_ok() {
            return port;
        }
    }
}

/// Binds the port and does not listen: a process another test is starting holds a copy of this socket until its
/// exec, and a copy that listened would take a connection meant for the bridge.
fn claim(port: u16) -> std::io::Result<TcpSocket> {
    let socket = TcpSocket::new_v4()?;
    socket.set_reuseaddr(true)?;
    socket.bind(([127, 0, 0, 1], port).into())?;
    Ok(socket)
}

/// The first port of this process's slot. A listener on it, held until the process ends, keeps
/// another test process out of the slot.
fn slot() -> u16 {
    static HELD: OnceLock<TcpListener> = OnceLock::new();
    let held = HELD.get_or_init(|| {
        (0..SLOTS)
            .find_map(|i| TcpListener::bind(("127.0.0.1", FIRST + i * SLOT_SIZE)).ok())
            .expect("no free slot of test ports")
    });
    held.local_addr().unwrap().port()
}

#[test]
fn a_port_is_handed_out_once_and_never_by_a_port_0_bind() {
    let ports: Vec<u16> = (0..64).map(|_| free_port()).collect();
    let distinct: std::collections::HashSet<_> = ports.iter().collect();
    assert_eq!(distinct.len(), ports.len(), "a port was handed out twice: {ports:?}");
    assert!(ports.iter().all(|p| *p < 32768), "a port 0 bind can take one of {ports:?}");
    assert!(TcpListener::bind(("127.0.0.1", slot())).is_err(), "another test process can take this slot");
}

#[test]
fn a_leftover_copy_of_the_port_check_takes_no_connection_and_blocks_no_bridge() {
    let port = free_port();
    let _leftover = claim(port).unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err(), "the port check accepts connections");
    // Elsewhere a bridge can fail to bind beside the copy, which its tests retry.
    #[cfg(not(target_os = "linux"))]
    drop(_leftover);
    let _bridge = TcpListener::bind(("127.0.0.1", port)).expect("the port check blocks the bridge");
    assert!(claim(port).is_err(), "a port in use passes the check");
}
