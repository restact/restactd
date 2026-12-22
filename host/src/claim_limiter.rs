//! The claim limiter (ADR-0183): a node-local bound on the store hops of key claims, replay claims
//! and async starts, so runtime workers never wait on those store calls. The hops claim, release and
//! settle keys and replay identities, and carry an asynchronous start's bookkeeping (the quota check, the
//! operation create, the continuation's spawn and the key's commit).
//!
//! A request takes a per-principal share slot, and each of its starting hops (a claim, an asynchronous
//! start) then takes a permit, all within one deadline; the permit moves into the hop, so a hop whose
//! request was dropped keeps it until the store call returns. A finishing hop (a release, a settle) waits
//! for a permit with no deadline and is never refused. The limiter lives in the serving parent, so the
//! in-process and process-isolation backends take one path.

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

/// A request's place in the limiter: its share slot and the deadline it must be admitted by. It hands out
/// one permit per starting hop, so no hop holds two, and the slot stays held across the starting hops and
/// drops with the admission.
pub(crate) struct Admission {
    slot: Option<Slot>,
    deadline: tokio::time::Instant,
    permits: Arc<Semaphore>,
}

impl Admission {
    /// A permit for the next starting hop, waiting until the request's deadline. The slot is held, so a
    /// refusal here is `Full`.
    pub(crate) async fn permit(&self) -> Result<OwnedSemaphorePermit, Refusal> {
        match tokio::time::timeout_at(self.deadline, self.permits.clone().acquire_owned()).await {
            Ok(Ok(permit)) => Ok(permit),
            // The semaphore is never closed, so an `Err` is the deadline.
            _ => Err(Refusal::Full),
        }
    }

    /// One permit and the slot, for a single hop.
    async fn ticket(self) -> Result<ClaimTicket, Refusal> {
        let permit = self.permit().await?;
        Ok(ClaimTicket { _slot: self.slot, _permit: permit })
    }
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
                "this caller already has its share of the idempotent or asynchronous requests this node is starting; retry shortly".to_string(),
                route,
            ),
            Refusal::Full => {
                let mut resp = crate::http_util::problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "too many idempotent or asynchronous requests are being started on this node; retry later".to_string(),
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
        Self {
            permits: Arc::new(Semaphore::new(size)),
            share: Arc::new(PrincipalInflight::new(Some(share(4)), Some(share(2)))),
        }
    }

    /// Take `principal`'s share slot, waiting for one of its own until the request's deadline.
    pub(crate) async fn begin(&self, state: &AppState, principal: &Principal) -> Result<Admission, Refusal> {
        let deadline = tokio::time::Instant::now() + CLAIM_WAIT;
        let slot = self.share.acquire_until(state, principal, deadline).await.map_err(|()| Refusal::Share)?;
        Ok(Admission { slot, deadline, permits: self.permits.clone() })
    }

    /// [`Self::begin`] for a verified delivery, under the owner's webhook account.
    async fn begin_account(
        &self,
        account: &crate::http_verb::webhook::account::CostAccount,
    ) -> Result<Admission, Refusal> {
        let deadline = tokio::time::Instant::now() + CLAIM_WAIT;
        let slot = self.share.acquire_account_until(account, deadline).await.map_err(|()| Refusal::Share)?;
        Ok(Admission { slot, deadline, permits: self.permits.clone() })
    }

    /// The slot and one permit, as a ticket.
    #[cfg(test)]
    pub(crate) async fn admit(&self, state: &AppState, principal: &Principal) -> Result<ClaimTicket, Refusal> {
        self.begin(state, principal).await?.ticket().await
    }

    /// [`Self::admit`] for a verified delivery, under the owner's webhook account.
    pub(crate) async fn admit_account(
        &self,
        account: &crate::http_verb::webhook::account::CostAccount,
    ) -> Result<ClaimTicket, Refusal> {
        self.begin_account(account).await?.ticket().await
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
    async fn the_hops_of_one_admission_share_one_deadline_and_each_takes_one_permit() {
        let st = fresh_state();
        // Size 2: the share is 1.
        let l = ClaimLimiter::new(2);
        let prior = l.begin(&st, &p("a")).await.expect("a's only slot");
        let _other = l.admit(&st, &p("b")).await.expect("another principal's permit");
        // `begin` waits about 600 ms for the slot, so the admission has spent part of its deadline.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            drop(prior);
        });
        let t = std::time::Instant::now();
        let adm = l.begin(&st, &p("a")).await.expect("admitted once the slot drops");
        assert!(t.elapsed() >= Duration::from_millis(500), "begin waited for the slot: {:?}", t.elapsed());
        let first = adm.permit().await.expect("first hop");
        assert_eq!(l.available(), 0, "a hop holds one permit");
        drop(first);
        assert_eq!(l.available(), 1);
        let second = adm.permit().await.expect("second hop");
        // The limiter is full again: the next hop waits out what is left of the admission's one deadline.
        assert_eq!(adm.permit().await.err(), Some(Refusal::Full));
        let total = t.elapsed();
        assert!(
            total >= Duration::from_millis(900) && total < Duration::from_millis(1300),
            "the deadline is the admission's, not per hop: the refusal came {total:?} after `begin` started"
        );
        drop(second);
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
