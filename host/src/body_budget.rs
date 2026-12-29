//! A per-node byte budget for buffered request bodies (ADR-0165).
//!
//! Every data frame of a body is charged when it arrives, so the bound never depends on a
//! client-declared length. Nothing waits on the budget: a frame that does not fit fails the read and
//! the request is answered `503 unavailable`, or `429 quota` when the anonymous share refused it. The charge is one shared handle, returned when the last
//! holder drops it: the layer until the response head, the body until it is dropped, and an async
//! operation's continuation until the verb ends.
//!
//! Under authentication, bytes of requests the classifier does not tie to a verified subject also
//! count against an anonymous share of the budget, so unauthenticated callers cannot fill the node
//! (ADR-0170).
use crate::*;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::task::{Context, Poll};

const VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES";
const SHARE_VAR: &str = "RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS";

/// 256 MiB: 21 maximum-size bodies at once, and 256 in-flight slots at 1 MiB each.
pub(crate) const DEFAULT_BYTES: usize = 268_435_456;

/// Which limit refused a take, so the layer can answer `429` for the share and `503` for the node.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    Share,
    Node,
}

pub(crate) struct BodyBudget {
    cap: usize,
    used: AtomicUsize,
    share_cap: Option<usize>,
    share_used: AtomicUsize,
}

impl BodyBudget {
    /// Any cap: the floor is enforced by [`parse`], not here.
    #[cfg(test)]
    pub(crate) fn new(cap: usize) -> Self {
        Self::with_anonymous_share(cap, None)
    }

    pub(crate) fn with_anonymous_share(cap: usize, share: Option<usize>) -> Self {
        Self { cap, used: AtomicUsize::new(0), share_cap: share, share_used: AtomicUsize::new(0) }
    }

    pub(crate) fn anonymous_used(&self) -> usize {
        self.share_used.load(Ordering::SeqCst)
    }

    pub(crate) fn share_cap(&self) -> Option<usize> {
        self.share_cap
    }

    pub(crate) fn has_share(&self) -> bool {
        self.share_cap.is_some()
    }

    fn share_free(&self) -> Option<usize> {
        self.share_cap.map(|c| c.saturating_sub(self.anonymous_used()))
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

    /// A charge that counts against the node only.
    pub(crate) fn charge(self: &Arc<Self>) -> Arc<Charge> {
        Arc::new(Charge { budget: self.clone(), held: AtomicUsize::new(0), anonymous: false })
    }

    /// A charge for a request whose verified subject is `subject`; `None` is anonymous and also
    /// counts against the share when one is set.
    pub(crate) fn charge_for(self: &Arc<Self>, subject: Option<&str>) -> Arc<Charge> {
        Arc::new(Charge {
            budget: self.clone(),
            held: AtomicUsize::new(0),
            anonymous: subject.is_none() && self.has_share(),
        })
    }

    /// Checked and all-or-nothing; a plain `fetch_add` would let the counter pass the cap or wrap.
    fn take_from(counter: &AtomicUsize, cap: usize, n: usize) -> bool {
        let mut cur = counter.load(Ordering::SeqCst);
        loop {
            match cur.checked_add(n) {
                Some(next) if next <= cap => {
                    match counter.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                        Ok(_) => return true,
                        Err(seen) => cur = seen,
                    }
                }
                _ => return false,
            }
        }
    }

    /// The share first, then the node; a node refusal gives the share's bytes back.
    fn try_take(&self, n: usize, anonymous: bool) -> Result<(), Refusal> {
        if anonymous {
            if let Some(cap) = self.share_cap {
                if !Self::take_from(&self.share_used, cap, n) {
                    return Err(Refusal::Share);
                }
                if !Self::take_from(&self.used, self.cap, n) {
                    self.share_used.fetch_sub(n, Ordering::SeqCst);
                    return Err(Refusal::Node);
                }
                return Ok(());
            }
        }
        if Self::take_from(&self.used, self.cap, n) {
            Ok(())
        } else {
            Err(Refusal::Node)
        }
    }
}

/// The bytes one request holds; they go back to the budget when the last `Arc` drops.
pub(crate) struct Charge {
    budget: Arc<BodyBudget>,
    held: AtomicUsize,
    anonymous: bool,
}

impl Charge {
    pub(crate) fn try_take(&self, n: usize) -> Result<(), Refusal> {
        self.budget.try_take(n, self.anonymous)?;
        self.held.fetch_add(n, Ordering::SeqCst);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn try_add(&self, n: usize) -> bool {
        self.try_take(n).is_ok()
    }

    pub(crate) fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }

    /// Could `n` more bytes fit beside the ones already held if nothing else were in flight? A take that could
    /// not is refused for good, so its answer must not tell the caller to retry.
    pub(crate) fn could_ever_take(&self, n: usize) -> bool {
        let total = self.held().saturating_add(n);
        total <= self.budget.cap && (!self.anonymous || self.budget.share_cap.is_none_or(|c| total <= c))
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let held = *self.held.get_mut();
        self.budget.used.fetch_sub(held, Ordering::SeqCst);
        if self.anonymous {
            self.budget.share_used.fetch_sub(held, Ordering::SeqCst);
        }
    }
}

/// `RESTACT_MAX_INFLIGHT_BODY_BYTES`: unset is the default, `off` or `0` is no budget, a whole number
/// of bytes at or above the largest request body is the budget, anything else refuses to start.
pub(crate) fn parse(raw: Option<&str>) -> Result<Option<usize>, String> {
    raw.map_or(Ok(Some(DEFAULT_BYTES)), |r| parse_bytes(VAR, r))
}

/// The grammar both byte variables share; `None` is `off`. An `/mcp` request whose estimated charge exceeds the budget (or the
/// share) is refused `413`, so a small budget also limits the size of an `/mcp` request.
fn parse_bytes(var: &str, raw: &str) -> Result<Option<usize>, String> {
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
                    "{var}={n} is below {MAX_REQUEST_BODY_BYTES}, the largest request body the host accepts; refusing to start"
                ));
            }
            return Ok(Some(n));
        }
    }
    Err(format!(
        "{var}='{}' is not a whole number of bytes, `0` or `off`; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

/// `RESTACT_MAX_INFLIGHT_BODY_BYTES_ANONYMOUS`: unset is half the budget, clamped to the floor and at
/// most the budget; otherwise the same grammar as the budget. A budget that is off has no share to
/// set; the value is still checked so a typo refuses boot.
pub(crate) fn parse_anonymous_share(raw: Option<&str>, budget: Option<usize>) -> Result<Option<usize>, String> {
    let explicit = raw.map(|r| parse_bytes(SHARE_VAR, r)).transpose()?;
    let Some(budget) = budget else { return Ok(None) };
    Ok(match explicit {
        Some(share) => share,
        None => Some((budget / 2).clamp(MAX_REQUEST_BODY_BYTES.min(budget), budget)),
    })
}

/// The budget and its anonymous share. The share applies only when authentication is configured
/// (checked at the layer), so the cap parses the same either way.
pub(crate) fn from_env() -> Result<Option<Arc<BodyBudget>>, String> {
    let env = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    let budget = parse(env(VAR).as_deref())?;
    let share = parse_anonymous_share(env(SHARE_VAR).as_deref(), budget)?;
    Ok(budget.map(|cap| Arc::new(BodyBudget::with_anonymous_share(cap, share))))
}

tokio::task_local! {
    static CHARGE: Arc<Charge>;
}

/// The charge of the request being served, for an async continuation that outlives it.
pub(crate) fn current_charge() -> Option<Arc<Charge>> {
    CHARGE.try_with(Arc::clone).ok()
}

const NOT_REFUSED: u8 = 0;
const REFUSED_SHARE: u8 = 1;
const REFUSED_NODE: u8 = 2;

#[derive(Debug)]
struct BudgetFull;

impl std::fmt::Display for BudgetFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request-body budget full")
    }
}

impl std::error::Error for BudgetFull {}

/// Who to name if the body ends early: the verified caller and the request it sent. The layer leaves it in the
/// request's extensions for a handler that refuses after the body is read.
pub(crate) struct Holder {
    who: crate::edge_auth::Verified,
    method: String,
    path: String,
}

struct CountingBody {
    inner: axum::body::Body,
    charge: Arc<Charge>,
    refused: Arc<AtomicU8>,
    holder: Option<Arc<Holder>>,
    polled: bool,
    ended: bool,
}

impl Drop for CountingBody {
    // The one point a refusal, a deadline cut and a disconnect all pass (ADR-0170 D10). A body the
    // handler never read is not a held body, so only one that was polled and not finished counts.
    fn drop(&mut self) {
        if let (Some(h), true, false) = (&self.holder, self.polled, self.ended) {
            crate::server::access_log::body_incomplete(
                &h.method,
                &h.path,
                &h.who.subject,
                h.who.actor.as_deref(),
                self.charge.held(),
            );
        }
    }
}

impl http_body::Body for CountingBody {
    type Data = axum::body::Bytes;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        this.polled = true;
        if this.refused.load(Ordering::SeqCst) != NOT_REFUSED {
            return Poll::Ready(Some(Err(Box::new(BudgetFull))));
        }
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    if let Err(r) = this.charge.try_take(data.len()) {
                        this.refused
                            .store(if r == Refusal::Share { REFUSED_SHARE } else { REFUSED_NODE }, Ordering::SeqCst);
                        return Poll::Ready(Some(Err(Box::new(BudgetFull))));
                    }
                }
                if this.inner.is_end_stream() {
                    this.ended = true;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(Box::new(e)))),
            Poll::Ready(None) => {
                this.ended = true;
                Poll::Ready(None)
            }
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

/// The `body-incomplete` access-log line for a refusal made after the body was read, as the layer logs its own.
pub(crate) fn log_late_refusal(extensions: &axum::http::Extensions, held: usize) {
    if let Some(h) = extensions.get::<Arc<Holder>>() {
        crate::server::access_log::body_incomplete(&h.method, &h.path, &h.who.subject, h.who.actor.as_deref(), held);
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
    let (mut parts, body) = req.into_parts();
    if body.is_end_stream() || body.size_hint().exact() == Some(0) {
        return next.run(axum::extract::Request::from_parts(parts, body)).await;
    }
    // The class the slot step decided wins; without one (no slot step, or a router built without
    // serve.rs) classify here, before the body is polled, when the share or the holder line needs
    // it. Off an authenticated host everyone counts against the node only.
    let verified = if state.auth_configured() {
        match parts.extensions.get::<crate::server::inflight::CallerClass>() {
            Some(class) => Some(class.0.clone()),
            None if budget.has_share() || crate::server::access_log::access_log_enabled() => {
                Some(crate::edge_auth::budget_class(&state, &parts.headers).await)
            }
            None => None,
        }
    } else {
        None
    };
    let anonymous = matches!(verified, Some(None));
    let holder = |who: crate::edge_auth::Verified| Holder {
        who,
        method: parts.method.to_string(),
        path: parts.uri.path().to_string(),
    };
    let holder = verified.flatten().map(holder).map(Arc::new);
    if let Some(h) = &holder {
        parts.extensions.insert(h.clone());
    }
    let declared = parts
        .headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .or_else(|| body.size_hint().exact());
    if let Some(len) = declared {
        if len <= MAX_REQUEST_BODY_BYTES as u64 {
            if anonymous && budget.share_free().is_some_and(|free| len > free as u64) {
                return crate::http_util::anonymous_body_share_full_problem();
            }
            if len > budget.free() as u64 {
                if let Some(h) = &holder {
                    crate::server::access_log::body_incomplete(
                        &h.method,
                        &h.path,
                        &h.who.subject,
                        h.who.actor.as_deref(),
                        0,
                    );
                }
                return crate::http_util::body_budget_full_problem();
            }
        }
    }
    let charge = if anonymous { budget.charge_for(None) } else { budget.charge() };
    let refused = Arc::new(AtomicU8::new(NOT_REFUSED));
    let body = axum::body::Body::new(CountingBody {
        inner: body,
        charge: charge.clone(),
        refused: refused.clone(),
        holder,
        polled: false,
        ended: false,
    });
    let req = axum::extract::Request::from_parts(parts, body);
    let resp = CHARGE.scope(charge, next.run(req)).await;
    // Every body reader refuses on a read error before it acts, with a 4xx; a reader that
    // swallowed the error and answered otherwise keeps its own answer.
    if resp.status().is_client_error() {
        match refused.load(Ordering::SeqCst) {
            REFUSED_SHARE => return crate::http_util::anonymous_body_share_full_problem(),
            REFUSED_NODE => return crate::http_util::body_budget_full_problem(),
            _ => {}
        }
    }
    resp
}
