//! A per-node byte budget for buffered request bodies (ADR-0165).
//!
//! Every data frame of a body is charged when it arrives, so the bound never depends on a
//! client-declared length. Nothing waits on the budget: a frame that does not fit fails the read and
//! the request is answered `503 unavailable`. The charge is one shared handle, returned when the last
//! holder drops it: the layer until the response head, the body until it is dropped, and an async
//! operation's continuation until the verb ends.
use crate::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};

const VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES";

/// 256 MiB: 21 maximum-size bodies at once, and 256 in-flight slots at 1 MiB each.
pub(crate) const DEFAULT_BYTES: usize = 268_435_456;

pub(crate) struct BodyBudget {
    cap: usize,
    used: AtomicUsize,
}

impl BodyBudget {
    /// Any cap: the floor is enforced by [`parse`], not here.
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap, used: AtomicUsize::new(0) }
    }

    pub(crate) fn used(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }

    pub(crate) fn cap(&self) -> usize {
        self.cap
    }

    fn free(&self) -> usize {
        self.cap.saturating_sub(self.used())
    }

    pub(crate) fn charge(self: &Arc<Self>) -> Arc<Charge> {
        Arc::new(Charge { budget: self.clone(), held: AtomicUsize::new(0) })
    }

    /// Checked and all-or-nothing; a plain `fetch_add` would let `used` pass the cap or wrap.
    fn try_take(&self, n: usize) -> bool {
        let mut cur = self.used.load(Ordering::SeqCst);
        loop {
            match cur.checked_add(n) {
                Some(next) if next <= self.cap => {
                    match self.used.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                        Ok(_) => return true,
                        Err(seen) => cur = seen,
                    }
                }
                _ => return false,
            }
        }
    }
}

/// The bytes one request holds; they go back to the budget when the last `Arc` drops.
pub(crate) struct Charge {
    budget: Arc<BodyBudget>,
    held: AtomicUsize,
}

impl Charge {
    pub(crate) fn try_add(&self, n: usize) -> bool {
        if !self.budget.try_take(n) {
            return false;
        }
        self.held.fetch_add(n, Ordering::SeqCst);
        true
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(*self.held.get_mut(), Ordering::SeqCst);
    }
}

/// `RESTACT_MAX_INFLIGHT_BODY_BYTES`: unset is the default, `off` or `0` is no budget, a whole number
/// of bytes at or above the largest request body is the budget, anything else refuses to start.
pub(crate) fn parse(raw: Option<&str>) -> Result<Option<usize>, String> {
    let Some(raw) = raw else { return Ok(Some(DEFAULT_BYTES)) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<usize>() {
            if n == 0 {
                return Ok(None);
            }
            // Below the ceiling a body the host accepts could never fit, so 503 would mean "never".
            if n < MAX_REQUEST_BODY_BYTES {
                return Err(format!(
                    "{VAR}={n} is below {MAX_REQUEST_BODY_BYTES}, the largest request body the host accepts; refusing to start"
                ));
            }
            return Ok(Some(n));
        }
    }
    Err(format!(
        "{VAR}='{}' is not a whole number of bytes, `0` or `off`; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

pub(crate) fn from_env() -> Result<Option<Arc<BodyBudget>>, String> {
    let raw = std::env::var_os(VAR).map(|v| v.to_string_lossy().into_owned());
    Ok(parse(raw.as_deref())?.map(|cap| Arc::new(BodyBudget::new(cap))))
}

tokio::task_local! {
    static CHARGE: Arc<Charge>;
}

/// The charge of the request being served, for an async continuation that outlives it.
pub(crate) fn current_charge() -> Option<Arc<Charge>> {
    CHARGE.try_with(Arc::clone).ok()
}

#[derive(Debug)]
struct BudgetFull;

impl std::fmt::Display for BudgetFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request-body budget full")
    }
}

impl std::error::Error for BudgetFull {}

struct CountingBody {
    inner: axum::body::Body,
    charge: Arc<Charge>,
    refused: Arc<AtomicBool>,
}

impl http_body::Body for CountingBody {
    type Data = axum::body::Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.refused.load(Ordering::SeqCst) {
            return Poll::Ready(Some(Err(Box::new(BudgetFull))));
        }
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    if !this.charge.try_add(data.len()) {
                        this.refused.store(true, Ordering::SeqCst);
                        return Poll::Ready(Some(Err(Box::new(BudgetFull))));
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(Box::new(e)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The router-wide layer (ADR-0165 D8). A bodiless request bypasses it; a declared length that
/// cannot fit is refused before the body is polled, so no `100 Continue` is sent.
pub(crate) async fn layer(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(budget) = state.body_budget.clone() else { return next.run(req).await };
    use http_body::Body as _;
    let (parts, body) = req.into_parts();
    if body.is_end_stream() || body.size_hint().exact() == Some(0) {
        return next.run(axum::extract::Request::from_parts(parts, body)).await;
    }
    let declared = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| body.size_hint().exact());
    if let Some(len) = declared {
        if len <= MAX_REQUEST_BODY_BYTES as u64 && len > budget.free() as u64 {
            return crate::http_util::body_budget_full_problem();
        }
    }
    let charge = budget.charge();
    let refused = Arc::new(AtomicBool::new(false));
    let body = axum::body::Body::new(CountingBody { inner: body, charge: charge.clone(), refused: refused.clone() });
    let req = axum::extract::Request::from_parts(parts, body);
    let resp = CHARGE.scope(charge, next.run(req)).await;
    // Every body reader refuses on a read error before it acts, with a 4xx; a reader that
    // swallowed the error and answered otherwise keeps its own answer.
    if refused.load(Ordering::SeqCst) && resp.status().is_client_error() {
        return crate::http_util::body_budget_full_problem();
    }
    resp
}
