//! A stub HTTP upstream for a host that dials `localhost`.
//!
//! The host under test resolves the name itself, so the stub answers on both loopback addresses: a test that binds
//! only the first one fails when the host's lookup lists `::1` and `127.0.0.1` in the other order.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::sync::{Arc, Mutex};

/// Answers every request with one reply until the test process ends, and records each raw head and body.
pub struct LocalhostUpstream {
    pub port: u16,
    seen: Arc<Mutex<Vec<String>>>,
}

impl LocalhostUpstream {
    pub fn start(reply: String) -> Self {
        let listeners = bind_loopback();
        let port = listeners[0].local_addr().expect("addr").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for listener in listeners {
            let (reply, seen) = (reply.clone(), seen.clone());
            std::thread::spawn(move || serve(&listener, &reply, &seen));
        }
        Self { port, seen }
    }

    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

/// Whether this machine has an IPv6 loopback address to listen on.
pub fn has_ipv6_loopback() -> bool {
    TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).is_ok()
}

/// One listener per loopback address, all on one port. Another socket may hold the IPv6 half of the port the kernel
/// chose for IPv4, so it tries a few ports.
fn bind_loopback() -> Vec<TcpListener> {
    let v6 = has_ipv6_loopback();
    for _ in 0..20 {
        let v4 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind the upstream stub");
        if !v6 {
            return vec![v4];
        }
        let port = v4.local_addr().expect("addr").port();
        match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
            Ok(v6) => return vec![v4, v6],
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(e) => panic!("bind the upstream stub on [::1]:{port}: {e}"),
        }
    }
    panic!("no port was free on both loopback addresses in 20 tries");
}

fn serve(listener: &TcpListener, reply: &str, seen: &Mutex<Vec<String>>) {
    for conn in listener.incoming() {
        let Ok(mut sock) = conn else { continue };
        let mut data = Vec::new();
        let mut buf = [0u8; 16384];
        loop {
            let text = String::from_utf8_lossy(&data).to_string();
            if let Some(end) = text.find("\r\n\r\n") {
                let len: usize = text[..end]
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim().eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                if data.len() >= end + 4 + len {
                    break;
                }
            }
            match sock.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => data.extend_from_slice(&buf[..n]),
            }
        }
        if data.is_empty() {
            continue;
        }
        seen.lock().unwrap().push(String::from_utf8_lossy(&data).into_owned());
        let _ = sock.write_all(reply.as_bytes());
        let _ = sock.flush();
    }
}
