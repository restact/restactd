//! The response budget through a real connection: the charge is released when hyper has written the last
//! byte, not when the body is handed over.
//!
//! The listener is served by the production accept loop. Its 16 KiB send buffer, set on each accepted socket,
//! and a 4 KiB receive buffer on the client keep the kernel's share of a response near 40 KiB, so hyper holds
//! the rest of the body; without the accept loop's call the socket autotunes to megabytes and the charge
//! returns early.
use crate::app_state::AppState;
use crate::response_budget::ResponseBudget;
use crate::server::listen::{serve_with_limits, ConnLimits, ConnStats, MAX_REQUEST_HEAD_BYTES};
use socket2::{Domain, Socket, Type};
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower::ServiceExt as _;

const KIB: usize = 1024;
const BODY: usize = 1024 * KIB;

fn state() -> Arc<AppState> {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let mut st = Arc::try_unwrap(st).unwrap_or_else(|_| panic!("state already shared"));
    st.response_budget = Some(Arc::new(ResponseBudget::new(16 * 1024 * KIB)));
    Arc::new(st)
}

/// Serve `st` through the accept loop with `send_buf` as its configured send buffer; returns its address.
async fn serve(st: &Arc<AppState>, send_buf: usize) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let app = crate::build_router(st.clone(), Vec::new());
    let limits = ConnLimits {
        max_connections: None,
        max_per_source: None,
        header_read: None,
        send_stall: Some(Duration::from_secs(60)),
        head_bytes: MAX_REQUEST_HEAD_BYTES,
        drain: None,
        send_buffer: Some(send_buf),
    };
    let (stop, hurry) = (std::future::pending(), std::future::pending());
    tokio::spawn(serve_with_limits(listener, app, limits, Arc::new(ConnStats::default()), stop, hurry));
    addr
}

async fn seed_blob(st: &Arc<AppState>) {
    let rq = axum::http::Request::builder()
        .method("PUT")
        .uri("/act/sock-blob")
        .header("content-type", "application/octet-stream")
        .body(axum::body::Body::from(vec![b'k'; BODY]))
        .expect("request");
    let r = crate::build_router(st.clone(), Vec::new()).oneshot(rq).await.expect("router");
    assert!(r.status().is_success(), "seed: {}", r.status());
}

/// Connect with a 4 KiB receive buffer, send a GET and read only the head.
fn stalled_client(addr: std::net::SocketAddr) -> std::net::TcpStream {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, None).expect("socket");
    sock.set_recv_buffer_size(4 * KIB).expect("SO_RCVBUF");
    sock.connect(&addr.into()).expect("connect");
    let mut s: std::net::TcpStream = sock.into();
    s.set_read_timeout(Some(Duration::from_secs(5))).expect("timeout");
    write!(s, "GET /act/sock-blob HTTP/1.1\r\nHost: localhost\r\n\r\n").expect("send");
    let mut head = Vec::new();
    let mut one = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        s.read_exact(&mut one).expect("head byte");
        head.push(one[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&head));
    s
}

async fn used_for(b: &Arc<ResponseBudget>, secs: u64, want: usize) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        assert_eq!(b.used_bytes(), want, "the charge must stay while the client has not read the body");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn returns_to_zero(b: &Arc<ResponseBudget>) {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end && b.used_bytes() != 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(b.used_bytes(), 0, "the charge returns once the connection is done with the bytes");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_charge_stays_until_the_client_has_read_the_whole_body() {
    let st = state();
    seed_blob(&st).await;
    let b = st.response_budget.clone().expect("budget");
    let addr = serve(&st, 16 * KIB).await;
    let mut client = tokio::task::spawn_blocking(move || stalled_client(addr)).await.expect("client");
    used_for(&b, 2, BODY).await;
    let reader = tokio::task::spawn_blocking(move || {
        let mut sink = Vec::new();
        client.set_read_timeout(Some(Duration::from_secs(10))).expect("timeout");
        client.read_to_end(&mut sink).ok();
        sink.len()
    });
    let got = reader.await.expect("reader");
    assert!(got >= BODY - 64 * KIB, "the client read the body (got {got})");
    returns_to_zero(&b).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_charge_returns_when_the_client_closes_mid_body() {
    let st = state();
    seed_blob(&st).await;
    let b = st.response_budget.clone().expect("budget");
    let addr = serve(&st, 16 * KIB).await;
    let client = tokio::task::spawn_blocking(move || stalled_client(addr)).await.expect("client");
    used_for(&b, 1, BODY).await;
    drop(client);
    returns_to_zero(&b).await;
}

/// The accepted socket carries the configured send buffer. The seam is the accept loop's own helper.
#[tokio::test(flavor = "multi_thread")]
async fn an_accepted_socket_reads_back_the_configured_send_buffer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let _client = std::net::TcpStream::connect(addr).expect("connect");
    let (stream, _) = listener.accept().await.expect("accept");
    crate::server::serve::apply_send_buffer(&stream, Some(65_536)).expect("set SO_SNDBUF");
    let got = socket2::SockRef::from(&stream).send_buffer_size().expect("read back");
    // Exact, not a floor: loopback autotunes an accepted socket far above 64 KiB before accept returns, so a
    // lower bound passes with the call removed.
    let want = if cfg!(target_os = "linux") { 2 * 65_536 } else { 65_536 };
    assert_eq!(got, want, "the kernel's value for the configured request (Linux doubles it)");
}
