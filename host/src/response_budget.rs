//! A per-node byte budget for response bodies the node holds while a client reads slowly (ADR-0169).
//!
//! A body over [`EXEMPT_BYTES`] is charged whole at the response head. Each data frame takes its share into the
//! frame's own `Bytes`, so the share returns only when hyper drops the written buffer, not when the body is
//! handed over. A safe request that does not fit is refused at once; any other waits its turn, because its
//! effect has already happened.
use crate::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const VAR: &str = "RESTACT_MAX_INFLIGHT_RESPONSE_BYTES";
pub(crate) const SEND_BUFFER_VAR: &str = "RESTACT_SEND_BUFFER_BYTES";
const KIB: usize = 1024;

/// 256 MiB, the same as the request-body budget.
pub(crate) const DEFAULT_BYTES: usize = 268_435_456;
/// The smallest budget: every object and every value one request can store fits an empty budget.
const FLOOR_BYTES: usize = MAX_REQUEST_BODY_BYTES;
/// `u32::MAX` KiB, so a charge of the whole budget always fits `acquire_many`.
const CEIL_BYTES: usize = u32::MAX as usize * KIB;
/// A body at most this big is never charged, so refusals, health and small JSON flow at a full budget.
pub(crate) const EXEMPT_BYTES: usize = 65_536;

pub(crate) const DEFAULT_SEND_BUFFER: usize = 65_536;
const SEND_BUFFER_MIN: usize = 4096;
const SEND_BUFFER_MAX: usize = 1_073_741_824;

/// A semaphore of KiB units: tokio's waiters are served first in first out, which a counter cannot do.
pub(crate) struct ResponseBudget {
    sem: Arc<Semaphore>,
    cap: usize,
    cap_units: u32,
}

impl ResponseBudget {
    /// Any cap: the floor is enforced by [`parse`], not here.
    pub(crate) fn new(cap: usize) -> Self {
        let cap_units = u32::try_from(cap / KIB).unwrap_or(u32::MAX).max(1);
        Self { sem: Arc::new(Semaphore::new(cap_units as usize)), cap, cap_units }
    }

    pub(crate) fn cap_bytes(&self) -> usize {
        self.cap
    }

    #[cfg(test)]
    pub(crate) fn used_bytes(&self) -> usize {
        (self.cap_units as usize).saturating_sub(self.sem.available_permits()) * KIB
    }

    /// Rounded up to a KiB; a charge above the whole budget takes the whole budget and so runs alone.
    fn units(&self, bytes: usize) -> u32 {
        u32::try_from(bytes.div_ceil(KIB)).unwrap_or(u32::MAX).clamp(1, self.cap_units)
    }

    pub(crate) fn try_charge(&self, bytes: usize) -> Option<Charge> {
        self.sem.clone().try_acquire_many_owned(self.units(bytes)).ok().map(|p| Charge(Some(p)))
    }

    /// Waits first in first out; dropping the future gives back anything it was already assigned.
    pub(crate) async fn charge(&self, bytes: usize) -> Charge {
        Charge(self.sem.clone().acquire_many_owned(self.units(bytes)).await.ok())
    }
}

/// Budget units held; they go back when this drops.
pub(crate) struct Charge(Option<OwnedSemaphorePermit>);

impl Charge {
    /// Moves `bytes` (rounded up to a KiB, at most what remains) out into a charge of its own. `None` for zero
    /// bytes or when nothing remains.
    pub(crate) fn take(&mut self, bytes: usize) -> Option<Charge> {
        let permit = self.0.as_mut()?;
        let left = permit.num_permits();
        if bytes == 0 || left == 0 {
            return None;
        }
        permit.split(bytes.div_ceil(KIB).min(left)).map(|p| Charge(Some(p)))
    }
}

struct Held {
    bytes: Bytes,
    _charge: Charge,
}

impl AsRef<[u8]> for Held {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// The charge lives with the bytes and any clone or slice of them, with no copy.
pub(crate) fn hold(bytes: Bytes, charge: Charge) -> Bytes {
    Bytes::from_owner(Held { bytes, _charge: charge })
}

/// Forwards the inner body, moving each data frame's share of the charge into the frame's bytes. The size
/// hint is forwarded exactly, or the response loses its `Content-Length`.
pub(crate) struct ChargedBody {
    inner: Body,
    charge: Option<Charge>,
}

impl ChargedBody {
    pub(crate) fn new(inner: Body, charge: Charge) -> Self {
        Self { inner, charge: Some(charge) }
    }
}

impl http_body::Body for ChargedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                let frame = frame.map_data(|data| match this.charge.as_mut().and_then(|c| c.take(data.len())) {
                    Some(share) => hold(data, share),
                    None => data,
                });
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => {
                this.charge = None;
                Poll::Ready(None)
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Marks a response whose own handler accounts for the bytes it holds, so the layer passes it uncharged.
#[derive(Clone, Copy)]
pub(crate) struct SelfCharged;

/// Directly outside `body_budget::layer`, so the request body's charge is back before a response waits.
pub(crate) async fn layer(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(budget) = state.response_budget.clone() else { return next.run(req).await };
    // Taken before the route runs: axum empties a HEAD body only after the layers have run.
    let method = req.method().clone();
    let resp = next.run(req).await;
    let status = resp.status();
    if method == axum::http::Method::HEAD
        || status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
    {
        return resp;
    }
    use http_body::Body as _;
    let Some(len) = resp.body().size_hint().exact() else {
        if resp.extensions().get::<SelfCharged>().is_none() {
            static LOGGED: AtomicBool = AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                tracing::error!(
                    "a response body of unknown size reached the response budget unclassified; it is not charged"
                );
            }
            debug_assert!(false, "a streamed response body must be classified for the response budget");
        }
        return resp;
    };
    let len = usize::try_from(len).unwrap_or(usize::MAX);
    if len <= EXEMPT_BYTES {
        return resp;
    }
    let charge = if method == axum::http::Method::GET || method == axum::http::Method::OPTIONS {
        match budget.try_charge(len) {
            Some(c) => c,
            None => return crate::http_util::response_budget_full_problem(),
        }
    } else {
        budget.charge(len).await
    };
    resp.map(|body| Body::new(ChargedBody::new(body, charge)))
}

/// `RESTACT_MAX_INFLIGHT_RESPONSE_BYTES`: unset is the default, `off` or `0` is no budget, a whole number
/// of bytes from the floor to the ceiling is the budget, anything else refuses to start.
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
            // Below the floor a value a client can store could never fit, so 503 would mean "never".
            if n < FLOOR_BYTES {
                return Err(format!("{VAR}={n} is below {FLOOR_BYTES}, the largest value a client can store in one request; refusing to start"));
            }
            if n > CEIL_BYTES {
                return Err(format!("{VAR}={n} is above {CEIL_BYTES}; refusing to start"));
            }
            return Ok(Some(n));
        }
    }
    Err(format!(
        "{VAR}='{}' is not a whole number of bytes, `0` or `off`; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

/// `RESTACT_SEND_BUFFER_BYTES`: unset is the default, `off` or `0` leaves the kernel to autotune.
pub(crate) fn parse_send_buffer(raw: Option<&str>) -> Result<Option<usize>, String> {
    let Some(raw) = raw else { return Ok(Some(DEFAULT_SEND_BUFFER)) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<usize>() {
            if n == 0 {
                return Ok(None);
            }
            if (SEND_BUFFER_MIN..=SEND_BUFFER_MAX).contains(&n) {
                return Ok(Some(n));
            }
        }
    }
    Err(format!(
        "{SEND_BUFFER_VAR}='{}' is not `0`, `off` or a whole number of bytes from {SEND_BUFFER_MIN} to {SEND_BUFFER_MAX}; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

pub(crate) fn from_env() -> Result<Option<Arc<ResponseBudget>>, String> {
    let raw = std::env::var_os(VAR).map(|v| v.to_string_lossy().into_owned());
    Ok(parse(raw.as_deref())?.map(|cap| Arc::new(ResponseBudget::new(cap))))
}
