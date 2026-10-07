//! Delegation grants API (ADR-0109 D1/D2): `/v1/tokens/grants`.
//!
//! STUB (U1 test-first dispatch). The handlers, routing and `AppState` wiring
//! do not exist yet; the implementer owns all of it. Until U2 advertises
//! `delegated-tokens`, the ordinary router answers every grants route `404`.
//!
//! The only item here is the test-only constructor the host tests reach the
//! grants routes through (PR 1 state: the routes are unreachable on the
//! ordinary router). It currently returns the ORDINARY router, so the tests
//! fail with `404` where the behaviour should be. The implementer changes its
//! body to a router with the grants routes mounted over `state.store`, and
//! keeps its signature.

#[cfg(test)]
pub(crate) fn test_router(state: &std::sync::Arc<crate::app_state::AppState>) -> axum::Router {
    crate::build_router(state.clone(), Vec::new())
}
