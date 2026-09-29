//! A tiny loopback KV-v2-shaped HTTP/1.1 stub for the F-A (OpenBao
//! plaintext-warning / redaction) pins — never a real OpenBao. Same
//! wire-level shape as `adr0100_b6_c7a_secrets_bootstrap.rs`'s own
//! `OpenBaoStub` (duplicated rather than shared: separate test binaries
//! can't share a non-`common`/`support` module, and this one additionally
//! needs to bind the box's own discovered LAN IP (`local_nonloopback_ipv4`,
//! never the blanket `0.0.0.0` — hardening fix round 1, m-5, 2026-09-28)
//! so a LAN-IP dial reaches it — that file's stub only ever needs
//! `127.0.0.1`).
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct OpenBaoStub {
    pub port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OpenBaoStub {
    /// Bind on `bind_addr` (e.g. `"127.0.0.1:0"` or a discovered LAN IP
    /// like `"192.168.1.5:0"` — the latter so a dial to the box's own LAN
    /// IP also reaches this stub, for the "plaintext to a non-loopback
    /// host" positive-warn pin, WITHOUT exposing this stub on every
    /// interface via a blanket `0.0.0.0` bind) and answer
    /// every OpenBao KV v2 shape this suite's boot checks need: `200` to
    /// `/v1/auth/token/lookup-self` (the `ping()` call every boot makes),
    /// `200 {}` to anything else.
    pub fn start(bind_addr: &str) -> Self {
        let listener = TcpListener::bind(bind_addr).expect("bind openbao stub");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("stub addr").port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let handle = std::thread::spawn(move || {
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((conn, _)) => {
                        std::thread::spawn(move || serve_one(conn));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            drop(listener);
        });
        Self { port, stop, handle: Some(handle) }
    }

    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for OpenBaoStub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_one(mut conn: TcpStream) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let content_length = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
        })
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        match conn.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let path = head.lines().next().unwrap_or("").split(' ').nth(1).unwrap_or("").to_string();
    let (code, body) = if path.starts_with("/v1/auth/token/lookup-self") {
        (200, r#"{"data":{"id":"hardening-dummy"}}"#.to_string())
    } else {
        (200, "{}".to_string())
    };
    let resp = format!(
        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = conn.write_all(resp.as_bytes());
}

/// The box's own non-loopback IPv4 address, discovered via a UDP socket
/// `connect()` (a routing-table lookup only — no packet is ever sent, so
/// this needs no actual network egress or internet access, just a default
/// route existing). Used so the "plaintext http to a non-loopback host"
/// pin dials a REAL reachable address that is nonetheless textually
/// non-loopback, without touching `/etc/hosts` or real DNS.
pub fn local_nonloopback_ipv4() -> std::net::Ipv4Addr {
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").expect("bind udp probe socket");
    sock.connect("8.8.8.8:80").expect("connect udp probe socket (routing lookup only, no traffic)");
    match sock.local_addr().expect("local_addr").ip() {
        std::net::IpAddr::V4(v4) => v4,
        std::net::IpAddr::V6(_) => panic!("expected an IPv4 local address"),
    }
}
