//! hyper's request-target cap, on the wire. The 128 KiB head limit is derived from it: the largest
//! servable head is a request target of at most 65,534 bytes plus the header budget, and a
//! hyper upgrade that moves the cap must fail here so the derivation is revisited.
//! This runs on a plain axum server, so it holds before and after the owned accept loop exists.
use axum::routing::get;
use axum::Router;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

async fn serve_ok() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let app = Router::new().route("/ok", get(|| async { "ok" }));
        let _ = axum::serve(listener, app).await;
    });
    addr
}

/// Sends `head` from its own task (a refused head is answered and reset before it is fully
/// written) and returns the first response bytes.
async fn first_response(addr: std::net::SocketAddr, head: String) -> String {
    let (mut r, mut w) = TcpStream::connect(addr).await.unwrap().into_split();
    let writer = tokio::spawn(async move {
        let _ = w.write_all(head.as_bytes()).await;
        w
    });
    let mut seen = Vec::new();
    let got = timeout(Duration::from_secs(20), async {
        let mut buf = vec![0u8; 4096];
        loop {
            match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    seen.extend_from_slice(&buf[..n]);
                    if seen.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
    })
    .await;
    assert!(got.is_ok(), "no response head");
    drop(writer);
    String::from_utf8_lossy(&seen).to_string()
}

fn target_of(len: usize) -> String {
    let base = "/ok?p=";
    format!("{base}{}", "a".repeat(len - base.len()))
}

#[tokio::test]
async fn l24_a_65534_byte_target_with_the_full_header_budget_is_served_and_one_more_byte_is_a_414() {
    let addr = serve_ok().await;
    let mut served = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n", target_of(65_534));
    for i in 0..9 {
        served.push_str(&format!("X-Pad-{i}: {}\r\n", "a".repeat(4096)));
    }
    served.push_str("\r\n");
    let r = first_response(addr, served).await;
    assert!(r.starts_with("HTTP/1.1 200"), "a 65,534-byte target is served: {:?}", &r[..r.len().min(40)]);

    let refused = format!("GET {} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n", target_of(65_535));
    let r = first_response(addr, refused).await;
    assert!(r.starts_with("HTTP/1.1 414"), "a 65,535-byte target is a 414: {:?}", &r[..r.len().min(40)]);
}
