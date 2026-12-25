//! A request body that breaks off or is badly framed is refused with the problem document every other
//! bad input gets. Raw sockets, since no HTTP client library sends such a body.
use super::unread_body_keepalive_tests::{announces_close, read_response, serve};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// Every route whose handler takes the whole body, with the operator reown and the grants API switched on.
const ROUTES: [(&str, &str); 12] = [
    ("PUT", "/act/ctl"),
    ("PATCH", "/act/ctl"),
    ("POST", "/act/ctl:act"),
    ("PUT", "/act/ctl:act/code"),
    ("POST", "/act/modules"),
    ("POST", "/act/schedules"),
    ("POST", "/act/schedules/:act"),
    ("POST", "/act/subscriptions"),
    ("POST", "/act/tokens/sub"),
    ("POST", "/act/tokens/grants"),
    ("PATCH", "/act/tokens/grants/abc"),
    ("POST", "/admin/reown"),
];

fn app() -> axum::Router {
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let st = crate::tests::http_tests::with_reown_policy(st, &["sub:op"]);
    crate::server::router::build_router_assembled(st, Vec::new(), true)
        .layer(axum::middleware::from_fn(crate::unread_body::layer))
}

fn assert_problem(what: &str, resp: &str) {
    let (head, body) = resp.split_once("\r\n\r\n").expect("a head");
    assert!(head.starts_with("HTTP/1.1 400"), "{what}: {resp}");
    assert!(head.to_ascii_lowercase().contains("content-type: application/problem+json"), "{what}: {resp}");
    let v: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|e| panic!("{what}: {e}: {resp}"));
    assert_eq!(v["restact_code"], "invalid-input", "{what}: {resp}");
    assert_eq!(v["status"], 400, "{what}: {resp}");
    assert_eq!(v["detail"], "the request body could not be read", "{what}: {resp}");
}

#[tokio::test]
async fn a_badly_framed_chunked_body_is_a_problem_document_on_every_route() {
    let (addr, stop) = serve(app()).await;
    for (method, path) in ROUTES {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{{}}\r\n0\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let resp = read_response(&mut s).await;
        assert_problem(&format!("{method} {path}"), &resp);
        assert!(announces_close(&resp), "{method} {path}: the rest of the body was never read: {resp}");
    }
    stop.notify_one();
}

/// The two token routes read the body themselves and add their own `error` member and detail.
#[tokio::test]
async fn the_token_routes_answer_a_badly_framed_body_with_the_same_status_and_code() {
    let (addr, stop) = serve(app()).await;
    for path in ["/act/tokens/exchange", "/act/tokens/grants/redeem"] {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/x-www-form-urlencoded\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\na=b\r\n0\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let resp = read_response(&mut s).await;
        assert!(resp.starts_with("HTTP/1.1 400"), "{path}: {resp}");
        assert!(resp.to_ascii_lowercase().contains("content-type: application/problem+json"), "{path}: {resp}");
        assert!(resp.contains(r#""restact_code":"invalid-input""#), "{path}: {resp}");
    }
    stop.notify_one();
}

/// The client closes its sending side before the declared length has arrived, and still reads the answer.
#[tokio::test]
async fn a_body_that_breaks_off_is_a_problem_document_and_stores_nothing() {
    let (addr, stop) = serve(app()).await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"PUT /act/ctl HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{\"a\":1}")
        .await
        .unwrap();
    s.shutdown().await.unwrap();
    assert_problem("PUT /act/ctl", &read_response(&mut s).await);

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"GET /act/ctl HTTP/1.1\r\nHost: localhost\r\n\r\n").await.unwrap();
    let after = read_response(&mut s).await;
    assert!(after.starts_with("HTTP/1.1 404"), "{after}");
    stop.notify_one();
}

/// An embedder's route reads its body through the host: only a body over the bound is a size refusal, and the handler
/// runs for neither.
#[tokio::test]
async fn an_embedder_route_answers_an_unreadable_body_as_bad_input() {
    let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ran2 = ran.clone();
    let mut builder = crate::HostBuilder::new().register_route(
        "POST",
        "/probe/sink",
        Arc::new(move |_: crate::RouteContext| {
            ran2.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::RouteResponse::status(200, "ran"))
        }),
    );
    let exec = crate::wasm_exec::WasmtimeExecutor::new(Arc::new(crate::store::MemStore::new())).expect("exec");
    let st = crate::tests::http_tests::mk_state(Arc::new(exec), None, Default::default());
    let (addr, stop) = serve(crate::build_router(st, builder.take_routes())).await;

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(
        b"POST /probe/sink HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nab\r\n0\r\n\r\n",
    )
    .await
    .unwrap();
    let framed = read_response(&mut s).await;

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(b"POST /probe/sink HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\n\r\nab").await.unwrap();
    s.shutdown().await.unwrap();
    let cut = read_response(&mut s).await;
    stop.notify_one();

    assert_problem("badly framed", &framed);
    assert_problem("broken off", &cut);
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "the handler ran on a body that was not read");
}

/// The size refusal is a different failure of the same read, and keeps its own status and code.
#[tokio::test]
async fn an_oversized_body_is_still_payload_too_large() {
    let (addr, stop) = serve(app()).await;
    let mut s = TcpStream::connect(addr).await.unwrap();
    let body = vec![b' '; crate::admin_reown::MAX_BODY_BYTES + 1];
    let head = format!(
        "POST /admin/reown HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let _ = s.write_all(&body).await;
    let resp = read_response(&mut s).await;
    assert!(resp.starts_with("HTTP/1.1 413"), "{resp}");
    assert!(resp.contains("payload-too-large"), "{resp}");
    stop.notify_one();
}

/// The grants routes mark every answer `no-store`, and the size refusal is one of them.
#[tokio::test]
async fn an_oversized_grants_body_is_refused_with_no_store() {
    use tower::ServiceExt;
    for (method, path) in [("POST", "/act/tokens/grants"), ("PATCH", "/act/tokens/grants/abc")] {
        let req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(vec![b' '; crate::MAX_REQUEST_BODY_BYTES + 1]))
            .unwrap();
        let resp = app().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 413, "{method} {path}");
        let header = |name: &str| resp.headers().get(name).map(|v| v.to_str().unwrap().to_string());
        assert_eq!(header("content-type").as_deref(), Some("application/problem+json"), "{method} {path}");
        assert_eq!(header("cache-control").as_deref(), Some("no-store"), "{method} {path}");
    }
}

/// `/mcp` has read no JSON-RPC message yet, so the refusal is the problem document of every other route.
#[tokio::test]
async fn the_mcp_endpoint_answers_an_unreadable_body_as_bad_input() {
    let st = crate::tests::http_tests::with_mcp_enabled(crate::tests::http_tests::fresh_state());
    let (addr, stop) = serve(crate::build_router(st, Vec::new())).await;
    let head = "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n";

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("{head}Transfer-Encoding: chunked\r\n\r\nzz\r\n{{}}\r\n0\r\n\r\n").as_bytes()).await.unwrap();
    let framed = read_response(&mut s).await;

    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(format!("{head}Content-Length: 100\r\n\r\n{{}}").as_bytes()).await.unwrap();
    s.shutdown().await.unwrap();
    let cut = read_response(&mut s).await;
    stop.notify_one();

    assert_problem("badly framed", &framed);
    assert_problem("broken off", &cut);
}
