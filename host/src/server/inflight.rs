//! The in-flight request cap with an anonymous share, and the class a request counts under
//! (ADR-0170 D6).
//!
//! Under authentication an anonymous request takes a slot from the share, without waiting, before it
//! queues for a `RESTACT_MAX_INFLIGHT` permit; an authenticated request queues as before. Both are
//! owned guards held by the request's future, so a disconnect, a panic or the response head returns
//! them.

use crate::edge_auth::Verified;
use axum::extract::Request;
use axum::response::Response;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::Semaphore;

const SLOT_VAR: &str = "RESTACT_MAX_INFLIGHT_ANONYMOUS";

/// The class the slot step decided for a request: `None` is anonymous. The body layer reads it
/// instead of classifying again; no authorization decision does.
#[derive(Clone, Debug)]
pub(crate) struct CallerClass(pub(crate) Option<Verified>);

/// The request cap and its anonymous share.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InflightLimits {
    pub(crate) permits: usize,
    pub(crate) anonymous: Option<usize>,
}

struct Shared {
    permits: Arc<Semaphore>,
    slots: Option<Arc<Semaphore>>,
    state: Arc<crate::AppState>,
    grants_live: bool,
}

/// The concurrency layer.
#[derive(Clone)]
pub(crate) struct InflightLayer {
    shared: Arc<Shared>,
}

impl InflightLayer {
    /// Free permits and free anonymous slots (0 without a share).
    #[cfg(test)]
    pub(crate) fn available(&self) -> (usize, usize) {
        (self.shared.permits.available_permits(), self.shared.slots.as_ref().map_or(0, |s| s.available_permits()))
    }
}

#[derive(Clone)]
pub(crate) struct InflightService<S> {
    inner: S,
    shared: Arc<Shared>,
}

pub(crate) fn layer(state: Arc<crate::AppState>, limits: InflightLimits, grants_live: bool) -> InflightLayer {
    // The share needs authentication: on an open host everyone is anonymous.
    let slots = limits.anonymous.filter(|_| state.auth_configured()).map(|n| Arc::new(Semaphore::new(n)));
    InflightLayer {
        shared: Arc::new(Shared { permits: Arc::new(Semaphore::new(limits.permits)), slots, state, grants_live }),
    }
}

impl<S> tower::Layer<S> for InflightLayer {
    type Service = InflightService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        InflightService { inner, shared: self.shared.clone() }
    }
}

impl<S> tower::Service<Request> for InflightService<S>
where
    S: tower::Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request) -> Self::Future {
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);
        let shared = self.shared.clone();
        Box::pin(async move {
            let _guards = match admit(&shared, &mut req).await {
                Ok(g) => g,
                Err(refused) => return Ok(refused),
            };
            inner.call(req).await
        })
    }
}

/// The permit and the slot a request holds until its response head.
struct Held {
    _slot: Option<tokio::sync::OwnedSemaphorePermit>,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-return response
async fn admit(shared: &Shared, req: &mut Request) -> Result<Held, Response> {
    let Some(slots) = &shared.slots else {
        return Ok(Held { _slot: None, _permit: permit(shared).await? });
    };
    // The probes carry no credential and must answer while a share is full; they take no permit
    // either, so a probe flood cannot hold the authenticated half's.
    if matches!(req.uri().path(), "/healthz" | "/readyz") {
        if *shared.state.draining.borrow() {
            return Err(crate::http_util::draining_problem());
        }
        return Ok(Held { _slot: None, _permit: None });
    }
    let class = crate::with_delegation_recognised(
        shared.grants_live,
        crate::edge_auth::budget_class(&shared.state, req.headers()),
    )
    .await;
    let anonymous = class.is_none();
    req.extensions_mut().insert(CallerClass(class));
    let slot = if anonymous {
        match slots.clone().try_acquire_owned() {
            Ok(s) => Some(s),
            Err(_) => return Err(crate::http_util::anonymous_slots_full_problem()),
        }
    } else {
        None
    };
    Ok(Held { _slot: slot, _permit: permit(shared).await? })
}

/// A permit, or the refusal once the host is stopping: a request that started then could be cut at the drain deadline
/// with its caller unable to tell whether it ran (ADR-0166).
#[allow(clippy::result_large_err)] // the Err is a ready-to-return response
async fn permit(shared: &Shared) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, Response> {
    tokio::select! {
        biased;
        () = super::listen::when_set(shared.state.draining.clone()) => Err(crate::http_util::draining_problem()),
        p = shared.permits.clone().acquire_owned() => Ok(p.ok()),
    }
}

/// The same refusal on a host whose request cap is off.
pub(crate) async fn refuse_while_draining(
    axum::extract::State(draining): axum::extract::State<tokio::sync::watch::Receiver<bool>>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let stopping = *draining.borrow();
    if stopping {
        return crate::http_util::draining_problem();
    }
    next.run(req).await
}

/// `RESTACT_MAX_INFLIGHT_ANONYMOUS`: unset is half the permits (at least 1; none when there are no
/// permits), `off` or `0` is no share, a whole number is that many requests. Anything else refuses
/// to start, even when the share would be inactive.
pub(crate) fn parse_anonymous_slots(raw: Option<&str>, permits: usize) -> Result<Option<usize>, String> {
    let Some(raw) = raw else { return Ok((permits > 0).then(|| (permits / 2).max(1))) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    let digits = !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
    if !digits || v.parse::<u64>().is_err() {
        return Err(format!(
            "{SLOT_VAR}='{}' is not a whole number of requests, `0` or `off`; refusing to start",
            crate::egress::escape_field(raw)
        ));
    }
    let n = crate::boot::parse_count_strict(SLOT_VAR, Some(v), 0)?;
    Ok((n > 0).then_some(n))
}

/// The variable's parsed share for a cap of `permits`.
pub(crate) fn slots_from_env(permits: usize) -> Result<Option<usize>, String> {
    let raw = std::env::var_os(SLOT_VAR).map(|v| v.to_string_lossy().into_owned());
    parse_anonymous_slots(raw.as_deref(), permits)
}
