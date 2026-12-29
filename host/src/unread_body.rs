//! A response that goes out before its request body was read to the end announces the close (ADR-0165).
//!
//! hyper makes one drain read after such a response and, if the body has not arrived yet, closes the
//! connection without telling the client. `Connection: close` makes the close part of the response
//! (RFC 9112 9.6). The host reads no body bytes after refusing, so nothing here holds a connection.
use crate::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

struct TrackedBody {
    inner: axum::body::Body,
    ended: Arc<AtomicBool>,
}

impl TrackedBody {
    fn note(&self) {
        use http_body::Body as _;
        if self.inner.is_end_stream() {
            self.ended.store(true, Ordering::SeqCst);
        }
    }
}

impl http_body::Body for TrackedBody {
    type Data = axum::body::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let polled = std::pin::Pin::new(&mut this.inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(None)) {
            this.ended.store(true, Ordering::SeqCst);
        } else {
            this.note();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.note();
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Router-wide. HTTP/2 has no `Connection` header and no drain, so it is left alone, as is a
/// request that carries no body.
pub(crate) async fn layer(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    use http_body::Body as _;
    let (parts, body) = req.into_parts();
    let http1 = matches!(
        parts.version,
        axum::http::Version::HTTP_09 | axum::http::Version::HTTP_10 | axum::http::Version::HTTP_11
    );
    if !http1 || body.is_end_stream() {
        return next.run(axum::extract::Request::from_parts(parts, body)).await;
    }
    let ended = Arc::new(AtomicBool::new(false));
    let body = axum::body::Body::new(TrackedBody { inner: body, ended: ended.clone() });
    let mut resp = next.run(axum::extract::Request::from_parts(parts, body)).await;
    if !ended.load(Ordering::SeqCst) {
        resp.headers_mut().insert(axum::http::header::CONNECTION, axum::http::HeaderValue::from_static("close"));
    }
    resp
}
