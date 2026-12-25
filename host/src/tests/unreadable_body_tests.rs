//! A request body that breaks off or is badly framed is refused with the problem document every other
//! bad input gets. Raw sockets, since no HTTP client library sends such a body.
use super::unread_body_keepalive_tests::{read_response, serve};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

/// Every route whose handler takes the whole body, with the operator reown and the grants API switched on.
const ROUTES: [(&str, &str); 11] = [
    ("PUT", "/act/ctl"),
    ("PATCH", "/act/ctl"),
    ("POST", "/act/ctl:act"),
    ("PUT", "/act/ctl:act/code"),
    ("POST", "/act/modules"),
    ("POST", "/act/schedules"),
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
        assert_problem(&format!("{method} {path}"), &read_response(&mut s).await);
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
