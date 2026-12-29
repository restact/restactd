//! A request the host answers without reading its body must leave the connection honest: either it
//! stays usable for the next request, or the response says `Connection: close` (RFC 9112 9.6).
//! The body is sent only after the response head arrives, the interleaving a loaded client produces,
//! so the outcome does not depend on a race. The real router runs behind the owned accept loop.
use crate::server::listen::{serve_with_limits, ConnLimits, ConnStats, MAX_REQUEST_HEAD_BYTES};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(5);

async fn host() -> (SocketAddr, Arc<Notify>) {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    serve(crate::build_router(st, Vec::new()).layer(axum::middleware::from_fn(crate::unread_body::layer))).await
}

/// `app` behind the owned accept loop, and the handle that stops it.
pub(super) async fn serve(app: axum::Router) -> (SocketAddr, Arc<Notify>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(Notify::new());
    let stop2 = stop.clone();
    let limits = ConnLimits {
        max_connections: Some(64),
        max_per_source: None,
        header_read: None,
        send_stall: None,
        head_bytes: MAX_REQUEST_HEAD_BYTES,
        drain: None,
        send_buffer: None,
    };
    tokio::spawn(async move {
        let hurry = std::future::pending();
        serve_with_limits(
            listener,
            app,
            limits,
            Arc::new(ConnStats::default()),
            async move { stop2.notified().await },
            hurry,
        )
        .await;
    });
    (addr, stop)
}

/// Reads until one complete response (head plus its Content-Length body) has arrived; returns it.
pub(super) async fn read_response(s: &mut TcpStream) -> String {
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = timeout(WAIT, s.read(&mut buf)).await.expect("response in time").unwrap_or(0);
        assert!(n > 0, "connection ended before a full response: {:?}", String::from_utf8_lossy(&seen));
        seen.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&seen).to_string();
        let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
        let want = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())
            })
            .unwrap_or(0);
        if body.len() >= want {
            return text;
        }
    }
}

/// The 405/404 for `method path` with a body that follows the response head, then a second request
/// on the same connection. Returns (first response, second response or None when the peer was gone).
async fn answer_then_reuse(method: &str, path: &str, body: &[u8]) -> (String, Option<String>) {
    let (addr, stop) = host().await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let first = read_response(&mut s).await;
    // Give the server time to act on the unread body before the client sends it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _ = s.write_all(body).await;
    let second = match s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").await {
        Ok(()) => {
            let mut buf = [0u8; 4096];
            match timeout(WAIT, s.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => Some(String::from_utf8_lossy(&buf[..n]).to_string()),
                _ => None,
            }
        }
        Err(_) => None,
    };
    stop.notify_one();
    (first, second)
}

pub(super) fn announces_close(resp: &str) -> bool {
    resp.split("\r\n\r\n")
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .lines()
        .any(|l| l.starts_with("connection:") && l.contains("close"))
}

fn assert_honest(what: &str, status: &str, first: &str, second: Option<String>) {
    assert!(first.starts_with(status), "{what}: expected {status}, got {first}");
    let reusable = second.as_deref().is_some_and(|r| r.starts_with("HTTP/1.1 200"));
    assert!(
        reusable || announces_close(first),
        "{what}: the connection was dropped after the response without `Connection: close`; second request: {second:?}; first: {first}"
    );
}

#[tokio::test]
async fn put_to_a_405_schedule_item_leaves_the_connection_reusable_or_announces_close() {
    let (first, second) = answer_then_reuse("PUT", "/act/schedules/abc", br#"{"intervalSeconds":10}"#).await;
    assert_honest("PUT /act/schedules/{id}", "HTTP/1.1 405", &first, second);
}

#[tokio::test]
async fn patch_to_a_405_subscription_item_leaves_the_connection_reusable_or_announces_close() {
    let (first, second) = answer_then_reuse("PATCH", "/act/subscriptions/abc", br#"{"event":"onChange"}"#).await;
    assert_honest("PATCH /act/subscriptions/{id}", "HTTP/1.1 405", &first, second);
}

#[tokio::test]
async fn post_to_a_405_static_route_leaves_the_connection_reusable_or_announces_close() {
    let (first, second) = answer_then_reuse("POST", "/healthz", br#"{"a":1}"#).await;
    assert_honest("POST /healthz", "HTTP/1.1 405", &first, second);
}

#[tokio::test]
async fn post_to_an_unrouted_path_leaves_the_connection_reusable_or_announces_close() {
    let (first, second) = answer_then_reuse("POST", "/nonexistent/x", br#"{"a":1}"#).await;
    assert_honest("POST /nonexistent/x", "HTTP/1.1 404", &first, second);
}

/// A declared but unsent body is answered at once, and the connection ends and says so.
#[tokio::test]
async fn a_declared_but_unsent_large_body_is_answered_at_once_and_the_connection_is_not_held_open() {
    let (addr, stop) = host().await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"PUT /act/schedules/abc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 1073741824\r\n\r\n")
        .await
        .unwrap();
    let first = read_response(&mut s).await;
    assert!(first.starts_with("HTTP/1.1 405"), "{first}");
    let mut buf = [0u8; 64];
    let ended = timeout(WAIT, s.read(&mut buf)).await;
    assert!(matches!(ended, Ok(Ok(0)) | Ok(Err(_))), "the server kept waiting on a body that never comes: {ended:?}");
    assert!(announces_close(&first), "a connection the server will close must say so: {first}");
    stop.notify_one();
}

/// A body the handler read to the end keeps its connection, with no `Connection: close`.
#[tokio::test]
async fn an_accepted_put_whose_body_was_read_keeps_the_connection_and_does_not_announce_close() {
    let (addr, stop) = host().await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = br#"{"a":1}"#;
    let head = format!(
        "PUT /act/ctl HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let first = read_response(&mut s).await;
    assert!(first.starts_with("HTTP/1.1 2"), "the write was not accepted: {first}");
    assert!(!announces_close(&first), "a fully read body must not close the connection: {first}");
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let second = read_response(&mut s).await;
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    stop.notify_one();
}

/// Sends `head`, then `after_head` once the response head has arrived; returns the first response.
async fn answer_with(addr: SocketAddr, head: &str, after_head: &[u8]) -> (TcpStream, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(head.as_bytes()).await.unwrap();
    let first = read_response(&mut s).await;
    let _ = s.write_all(after_head).await;
    (s, first)
}

/// The Host guard refuses before any body is read, so its 403 must announce the close; the layer
/// has to sit outside the guards for this to hold.
#[tokio::test]
async fn a_forged_host_with_a_body_is_refused_and_announces_close() {
    let (addr, stop) = host().await;
    let head = "POST /act/ctl:act HTTP/1.1\r\nHost: evil.example\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n";
    let (_s, first) = answer_with(addr, head, br#"{"a":1}"#).await;
    assert!(first.starts_with("HTTP/1.1 403"), "{first}");
    assert!(announces_close(&first), "{first}");
    stop.notify_one();
}

/// A chunked body read to the end ends at `Poll::Ready(None)`, not at a declared length.
#[tokio::test]
async fn a_chunked_put_whose_body_was_read_keeps_the_connection() {
    let (addr, stop) = host().await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"PUT /act/ctl HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n0\r\n\r\n")
        .await
        .unwrap();
    let first = read_response(&mut s).await;
    assert!(first.starts_with("HTTP/1.1 2"), "{first}");
    assert!(!announces_close(&first), "{first}");
    s.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let second = read_response(&mut s).await;
    assert!(second.starts_with("HTTP/1.1 200"), "{second}");
    stop.notify_one();
}

/// A refusal that never sends `100 Continue` leaves a body the client may still send, so it ends the connection.
#[tokio::test]
async fn a_405_to_an_expect_continue_request_announces_close() {
    let (addr, stop) = host().await;
    let head = "PUT /act/schedules/abc HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nExpect: 100-continue\r\nContent-Length: 7\r\n\r\n";
    let (_s, first) = answer_with(addr, head, b"").await;
    assert!(first.starts_with("HTTP/1.1 405"), "{first}");
    assert!(announces_close(&first), "{first}");
    stop.notify_one();
}

/// The probe listener's router has its own handlers, so it carries the layer itself.
#[tokio::test]
async fn a_post_with_a_body_to_the_probe_router_announces_close() {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let app = crate::server::router::build_probe_router(st, Duration::from_secs(5));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(Notify::new());
    let stop2 = stop.clone();
    let limits = ConnLimits {
        max_connections: Some(64),
        max_per_source: None,
        header_read: None,
        send_stall: None,
        head_bytes: MAX_REQUEST_HEAD_BYTES,
        drain: None,
        send_buffer: None,
    };
    tokio::spawn(async move {
        let hurry = std::future::pending();
        serve_with_limits(
            listener,
            app,
            limits,
            Arc::new(ConnStats::default()),
            async move { stop2.notified().await },
            hurry,
        )
        .await;
    });
    let head = "POST /healthz HTTP/1.1\r\nHost: localhost\r\nContent-Length: 7\r\n\r\n";
    let (_s, first) = answer_with(addr, head, br#"{"a":1}"#).await;
    assert!(first.starts_with("HTTP/1.1 405"), "{first}");
    assert!(announces_close(&first), "{first}");
    stop.notify_one();
}
