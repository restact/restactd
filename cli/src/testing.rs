//! A hand-rolled, request-capturing mock HTTP server (no wiremock), for the client core's
//! tests and for tests of crates built on it. Behind the `testing` feature and
//! `#[doc(hidden)]`: it is test support, not API.
//!
//! The helpers panic on a broken socket or a hung future, which is what a test wants; the
//! crate's `unwrap`/`expect` lints are lifted for this module only.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Debug)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl CapturedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// One-shot mock HTTP server. Accepts exactly one connection, captures the request
/// head + body, then replies with the given canned status/extra-headers/body.
/// Returns the base URL to point a `HostClient` at, plus a join handle yielding the
/// captured request once the response has been written.
pub async fn mock_once(
    status: u16,
    extra_headers: &str,
    body: &'static [u8],
) -> (String, tokio::task::JoinHandle<CapturedRequest>) {
    let (url, handle) = mock_sequence(vec![(status, extra_headers.to_string(), body)]).await;
    (
        url,
        tokio::spawn(async move { handle.await.unwrap().remove(0) }),
    )
}

/// Serves `responses` in order over that many sequential connections (each still
/// sent with `connection: close`, so `reqwest` opens a fresh connection per request
/// rather than reusing a keep-alive socket) — for tests exercising a
/// discover-then-call sequence, e.g. a listing or a read, which fetches
/// discovery before ever making its data-plane call.
pub async fn mock_sequence(
    responses: Vec<(u16, String, &'static [u8])>,
) -> (String, tokio::task::JoinHandle<Vec<CapturedRequest>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut captured = Vec::with_capacity(responses.len());
        for (status, extra_headers, body) in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            captured.push(read_request(&mut socket).await);

            let response = format!(
                "HTTP/1.1 {status} status\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
            socket.flush().await.unwrap();
        }
        captured
    });
    (format!("http://{addr}"), handle)
}

/// A canned reply: status, extra header lines (each ending `\r\n`), body.
pub type Reply = (u16, String, Vec<u8>);

/// A JSON reply with `content-type: application/json`.
pub fn json_reply(status: u16, body: &serde_json::Value) -> Reply {
    (
        status,
        "content-type: application/json\r\n".to_string(),
        body.to_string().into_bytes(),
    )
}

/// A reply that closes the connection without answering: a transport error for the client.
pub fn drop_reply() -> Reply {
    (0, String::new(), Vec::new())
}

/// A `problem+json` reply.
pub fn problem_reply(status: u16, detail: &str) -> Reply {
    (
        status,
        "content-type: application/problem+json\r\n".to_string(),
        serde_json::json!({"status": status, "detail": detail})
            .to_string()
            .into_bytes(),
    )
}

/// A mock host that answers by ROUTE (a handler sees every request and decides), not
/// by arrival order, and keeps serving until dropped. A regression that sends more,
/// fewer or different requests than expected therefore fails an assertion on
/// `requests()` instead of leaving a `JoinHandle` awaited forever.
pub struct MockHost {
    pub url: String,
    captured: std::sync::Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockHost {
    pub fn requests(&self) -> Vec<CapturedRequest> {
        self.captured
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for MockHost {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn mock_router(
    mut handler: impl FnMut(&CapturedRequest) -> Reply + Send + 'static,
) -> MockHost {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = captured.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let request = read_request(&mut socket).await;
            let (status, extra_headers, body) = handler(&request);
            if let Ok(mut guard) = sink.lock() {
                guard.push(request);
            }
            if status == 0 {
                continue;
            }
            let head = format!(
                "HTTP/1.1 {status} status\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.flush().await;
        }
    });
    MockHost {
        url: format!("http://{addr}"),
        captured,
        task,
    }
}

/// Await `fut`, failing the test (rather than hanging it) after 15 s. Tests that
/// await a mock go through this, so a regression is a clear failure.
pub async fn bounded<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(15), fut)
        .await
        .expect("test future did not finish within 15 s (a hang is a failure)")
}

/// Read a request head (method/path/headers) off `socket`, then the declared
/// `Content-Length` bytes of body, if any.
async fn read_request(socket: &mut TcpStream) -> CapturedRequest {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    let head_end = loop {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before request head completed");
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_double_crlf(&buf) {
            break pos;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();

    let content_length: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);

    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut chunk).await.unwrap();
        assert!(n > 0, "connection closed before body completed");
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);

    CapturedRequest {
        method,
        path,
        headers,
        body,
    }
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
