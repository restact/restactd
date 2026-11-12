//! The in-flight request cap and the class a request counts under (ADR-0170).

#![allow(dead_code)] // the slot step is wired in separately

use crate::edge_auth::Verified;
use std::sync::Arc;
use tokio::sync::Semaphore;

/// The class the slot step decided for a request: `None` is anonymous. The body layer reads it
/// instead of classifying again.
#[derive(Clone, Debug)]
pub(crate) struct CallerClass(pub(crate) Option<Verified>);

/// The request cap and its anonymous share.
#[derive(Clone, Copy, Debug)]
pub(crate) struct InflightLimits {
    pub(crate) permits: usize,
    pub(crate) anonymous: Option<usize>,
    pub(crate) cors: bool,
}

/// The concurrency layer.
#[derive(Clone)]
pub(crate) struct InflightLayer {
    permits: Arc<Semaphore>,
}

impl InflightLayer {
    /// Free permits and free anonymous slots.
    pub(crate) fn available(&self) -> (usize, usize) {
        (self.permits.available_permits(), 0)
    }
}

impl<S> tower::Layer<S> for InflightLayer {
    type Service = <tower::limit::GlobalConcurrencyLimitLayer as tower::Layer<S>>::Service;

    fn layer(&self, inner: S) -> Self::Service {
        tower::limit::GlobalConcurrencyLimitLayer::with_semaphore(self.permits.clone()).layer(inner)
    }
}

pub(crate) fn layer(_state: Arc<crate::AppState>, limits: InflightLimits, _grants_live: bool) -> InflightLayer {
    InflightLayer { permits: Arc::new(Semaphore::new(limits.permits)) }
}

/// `RESTACT_MAX_INFLIGHT_ANONYMOUS`.
pub(crate) fn parse_anonymous_slots(_raw: Option<&str>, _permits: usize) -> Result<Option<usize>, String> {
    Ok(None)
}
