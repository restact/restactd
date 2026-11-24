//! The claim limiter (ADR-0183): a node-local bound on the blocking hops that claim, release and settle
//! idempotency keys and webhook replay identities, so runtime workers never wait on those store calls.
//!
//! A starting hop (a claim) takes a per-principal share slot, then a permit, within one deadline; the
//! permit moves into the hop, so a hop whose request was dropped keeps it until the store call returns.
//! A finishing hop (a release) waits for a permit with no deadline and is never refused. The limiter lives
//! in the serving parent, so the in-process and process-isolation backends take one path.

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::Response;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::principal_inflight::{PrincipalInflight, Slot};

/// The limiter's size on the in-process stores; PostgreSQL sizes it to its query pool.
pub(crate) const DEFAULT_SIZE: usize = 16;
/// How long a claim waits, for its share slot and then a permit together, before it is refused.
pub(crate) const CLAIM_WAIT: Duration = Duration::from_secs(1);

pub(crate) struct ClaimLimiter {
    permits: Arc<Semaphore>,
    /// One principal's share of the permits, waiting for its own slots (ADR-0183 D3).
    share: Arc<PrincipalInflight>,
}

/// What a starting hop holds: the share slot, if the principal is capped, and a limiter permit. It moves
/// into the hop and drops when the hop returns.
pub(crate) struct ClaimTicket {
    _slot: Option<Slot>,
    _permit: OwnedSemaphorePermit,
}

/// Why a claim was not admitted.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Still waiting for one of the principal's own slots at the deadline: `429` `quota`.
    Share,
    /// Holding its slot but no permit at the deadline: `503` `unavailable`.
    Full,
}

impl Refusal {
    /// The answer, with `Retry-After: 1`. Nothing was claimed.
    pub(crate) fn response(&self, route: &str) -> Response {
        match self {
            Refusal::Share => crate::http_util::problem(
                StatusCode::TOO_MANY_REQUESTS,
                "quota",
                "this caller already has its share of the idempotent requests this node is starting; retry shortly".to_string(),
                route,
            ),
            Refusal::Full => {
                let mut resp = crate::http_util::problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "too many idempotent requests are being started on this node; retry later".to_string(),
                    route,
                );
                resp.headers_mut().insert(axum::http::header::RETRY_AFTER, axum::http::HeaderValue::from_static("1"));
                resp
            }
        }
    }
}

impl ClaimLimiter {
    /// `size` permits; a principal holds `max(1, size/4)` of them, and the anonymous bucket (only under
    /// authentication) `max(1, size/2)`.
    pub(crate) fn new(size: usize) -> Self {
        let size = size.clamp(1, Semaphore::MAX_PERMITS);
        let share = |d: usize| u32::try_from((size / d).max(1)).unwrap_or(u32::MAX);
        Self { permits: Arc::new(Semaphore::new(size)), share: Arc::new(PrincipalInflight::new(Some(share(4)), Some(share(2)))) }
    }

    /// Admit a starting hop of `principal`'s.
    pub(crate) async fn admit(&self, state: &AppState, principal: &Principal) -> Result<ClaimTicket, Refusal> {
        let deadline = tokio::time::Instant::now() + CLAIM_WAIT;
        let slot = self.share.acquire_until(state, principal, deadline).await.map_err(|()| Refusal::Share)?;
        self.permit(slot, deadline).await
    }

    /// [`Self::admit`] for a verified delivery, under the owner's webhook account.
    pub(crate) async fn admit_account(&self, account: &crate::http_verb::webhook::account::CostAccount) -> Result<ClaimTicket, Refusal> {
        let deadline = tokio::time::Instant::now() + CLAIM_WAIT;
        let slot = self.share.acquire_account_until(account, deadline).await.map_err(|()| Refusal::Share)?;
        self.permit(slot, deadline).await
    }

    async fn permit(&self, slot: Option<Slot>, deadline: tokio::time::Instant) -> Result<ClaimTicket, Refusal> {
        match tokio::time::timeout_at(deadline, self.permits.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(ClaimTicket { _slot: slot, _permit: permit }),
            // The semaphore is never closed, so an `Err` is the deadline.
            _ => Err(Refusal::Full),
        }
    }

    /// A permit for a finishing hop: waits as long as it takes and is never refused.
    pub(crate) async fn finish(&self) -> OwnedSemaphorePermit {
        loop {
            if let Ok(p) = self.permits.clone().acquire_owned().await {
                return p;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn available(&self) -> usize {
        self.permits.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::http_tests::fresh_state;

    fn p(sub: &str) -> Principal {
        Principal { subject: Some(sub.to_string()), ..Principal::default() }
    }

    #[tokio::test]
    async fn a_full_limiter_refuses_with_full_after_the_wait() {
        let st = fresh_state();
        let l = ClaimLimiter::new(2);
        let _a = l.admit(&st, &p("a")).await.expect("first");
        let _b = l.admit(&st, &p("b")).await.expect("second");
        let t = std::time::Instant::now();
        assert_eq!(l.admit(&st, &p("c")).await.err(), Some(Refusal::Full));
        assert!(t.elapsed() >= Duration::from_millis(900), "waited {:?}", t.elapsed());
    }

    #[tokio::test]
    async fn a_principal_past_its_share_is_refused_with_share_and_a_free_slot_serves_the_waiter() {
        let st = fresh_state();
        // Size 4: the share is 1.
        let l = ClaimLimiter::new(4);
        let held = l.admit(&st, &p("a")).await.expect("first");
        let t = std::time::Instant::now();
        assert_eq!(l.admit(&st, &p("a")).await.err(), Some(Refusal::Share));
        assert!(t.elapsed() >= Duration::from_millis(900), "waited {:?}", t.elapsed());
        assert!(l.admit(&st, &p("b")).await.is_ok(), "another principal is unaffected");

        let l2 = Arc::new(ClaimLimiter::new(4));
        let st2 = fresh_state();
        let first = l2.admit(&st2, &p("a")).await.expect("first");
        let waiter = {
            let (l2, st2) = (l2.clone(), st2.clone());
            tokio::spawn(async move { l2.admit(&st2, &p("a")).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(first);
        assert!(waiter.await.unwrap(), "the waiter takes the slot that dropped");
        drop(held);
    }

    #[tokio::test]
    async fn a_finishing_hop_waits_for_a_permit_and_is_never_refused() {
        let st = fresh_state();
        let l = Arc::new(ClaimLimiter::new(1));
        let held = l.admit(&st, &p("a")).await.expect("first");
        let waiter = {
            let l = l.clone();
            tokio::spawn(async move { drop(l.finish().await) })
        };
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert!(!waiter.is_finished(), "a finishing hop outlasts the starting deadline");
        drop(held);
        waiter.await.unwrap();
        assert_eq!(l.available(), 1);
    }

    #[test]
    fn the_share_is_a_quarter_and_the_anonymous_bucket_half_with_a_floor_of_one() {
        let l = ClaimLimiter::new(16);
        assert_eq!(l.share.caps(), (Some(4), Some(8)));
        let l = ClaimLimiter::new(1);
        assert_eq!(l.share.caps(), (Some(1), Some(1)));
    }
}
