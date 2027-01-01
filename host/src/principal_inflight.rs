//! restact#1026: a per-principal cap on concurrent wasm invocations.
//!
//! It also covers the data-plane object reads and writes that hold a wasm permit (ADR-0144).
//!
//! `RESTACT_MAX_WASM_INFLIGHT` bounds the host; this bounds one caller inside it, so a single
//! identity cannot hold every permit (a verb that parks in a WASI sleep holds its permit while
//! burning no fuel). The key is the requesting principal's label, the one the tenant quota uses (a verified delivery's is the owner's webhook account, ADR-0161 D20).
//! A slot is taken without waiting, BEFORE the global permit, and moves into the blocking
//! closure so it lives for the wasm's real duration. Compose children and isolation workers
//! never take one; schedule and subscription firings are exempt (their loops bound how many run at once).
//!
//! A second instance, owned by the registration state, caps one principal's schedule and subscription
//! creates and deletes (`RESTACT_MAX_REGISTRATION_WRITES_PER_PRINCIPAL`); its slot moves into the
//! blocking store write the same way.
//!
//! Another holds one place per open event stream (`RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL` and
//! `RESTACT_MAX_SSE_STREAMS_ANONYMOUS`); its slot lives in the stream.
//!
//! The last, owned by the claim limiter, is a share of that limiter and waits for the principal's own
//! slots up to a deadline ([`PrincipalInflight::acquire_until`], ADR-0183 D3); the others never wait.
//! A waiter queues on its key and a dropped slot passes straight to the oldest waiter of that key, so a drop
//! wakes one task and never another principal's, and a principal's waiters are served in arrival order.
use crate::app_state::AppState;
use crate::auth::Principal;
use crate::sync::LockExt;
use axum::http::StatusCode;
use axum::response::Response;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

/// The detail of the per-principal refusal, shared with the embedder seam.
pub(crate) const QUOTA_DETAIL: &str =
    "too many of this caller's requests are running on this node; retry when one finishes";

/// Live per-principal counts plus the two caps. `None` = that bucket is not capped.
pub(crate) struct PrincipalInflight {
    cap: Option<u32>,
    anon_cap: Option<u32>,
    map: Mutex<HashMap<String, Entry>>,
    next_waiter: AtomicU64,
    /// Polls of a waiting acquire's receiver, for the test that a drop wakes only its own key's waiters.
    #[cfg(test)]
    polls: std::sync::atomic::AtomicUsize,
    /// Runs once at a waiting acquire's deadline, before it closes its receiver, so a test can hand a slot
    /// over in that window.
    #[cfg(test)]
    at_deadline: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// One key's live count and its queue of [`PrincipalInflight::acquire_until`] waiters, oldest first.
#[derive(Default)]
struct Entry {
    n: u32,
    waiters: VecDeque<(u64, oneshot::Sender<Slot>)>,
}

/// RAII slot: decrements on drop and removes the entry at zero, or passes itself to the key's oldest waiter.
pub(crate) struct Slot(Arc<Counted>);

struct Counted {
    owner: Arc<PrincipalInflight>,
    key: String,
    /// False for a slot whose count was already given back or handed on.
    live: AtomicBool,
}

impl Drop for Counted {
    fn drop(&mut self) {
        if *self.live.get_mut() {
            self.owner.release(&self.key);
        }
    }
}

impl Slot {
    fn new(owner: Arc<PrincipalInflight>, key: String) -> Self {
        Self(Arc::new(Counted { owner, key, live: AtomicBool::new(true) }))
    }

    /// A share of the slot, which is given back when the last holder drops it.
    pub(crate) fn share(&self) -> crate::invoke::Hold {
        self.0.clone()
    }
}

impl PrincipalInflight {
    /// `cap`: authenticated principals (`RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`);
    /// `anon_cap`: the shared anonymous bucket, applied only when auth is configured
    /// (`RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS`).
    pub(crate) fn new(cap: Option<u32>, anon_cap: Option<u32>) -> Self {
        Self {
            cap,
            anon_cap,
            map: Mutex::new(HashMap::new()),
            next_waiter: AtomicU64::new(0),
            #[cfg(test)]
            polls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            at_deadline: Mutex::new(None),
        }
    }

    /// Give one count of `key` back, or hand it to the key's oldest live waiter, whose slot then carries it.
    fn release(self: &Arc<Self>, key: &str) {
        loop {
            let waiter = {
                let mut m = self.map.lock_safe();
                let Some(e) = m.get_mut(key) else { return };
                match e.waiters.pop_front() {
                    Some((_, tx)) => tx,
                    None => {
                        e.n = e.n.saturating_sub(1);
                        if e.n == 0 {
                            m.remove(key);
                        }
                        return;
                    }
                }
            };
            // The count stays with the new slot. A waiter that gave up hands it back, and the next one is tried.
            let slot = Slot::new(self.clone(), key.to_string());
            match waiter.send(slot) {
                Ok(()) => return,
                Err(unclaimed) => unclaimed.0.live.store(false, Ordering::Relaxed),
            }
        }
    }

    /// Synchronous try-acquire. `Ok(None)` = exempt or disabled. `Err` = the 429 `quota`
    /// response (`Retry-After: 1`). Never waits.
    #[allow(clippy::result_large_err)]
    pub(crate) fn try_acquire(
        self: &Arc<Self>,
        state: &AppState,
        principal: &Principal,
        route: &str,
    ) -> Result<Option<Slot>, Response> {
        self.try_slot(state, principal).map_err(|()| {
            crate::http_util::problem(StatusCode::TOO_MANY_REQUESTS, "quota", QUOTA_DETAIL.to_string(), route)
        })
    }

    /// The cap that applies to `principal`, or `None` when it is exempt or the bucket is off.
    fn cap_for(&self, state: &AppState, principal: &Principal) -> Option<u32> {
        if principal.is_anonymous() {
            if !state.is_anonymous_under_auth(principal) {
                return None;
            }
            self.anon_cap
        } else {
            self.cap
        }
    }

    /// The slot decision without the HTTP response: `Err(())` = the principal is at its cap.
    pub(crate) fn try_slot(self: &Arc<Self>, state: &AppState, principal: &Principal) -> Result<Option<Slot>, ()> {
        self.take(self.cap_for(state, principal), principal.label().to_string())
    }

    /// [`Self::try_slot`] that waits for one of the principal's own slots until `deadline`. `Err(())` = still
    /// at its cap then. It holds nothing while it waits, and dropping the future leaves nothing held.
    pub(crate) async fn acquire_until(
        self: &Arc<Self>,
        state: &AppState,
        principal: &Principal,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Slot>, ()> {
        self.wait_for(self.cap_for(state, principal), principal.label().to_string(), deadline).await
    }

    /// [`Self::acquire_until`] under a verified delivery's account (see [`Self::try_slot_account`]).
    pub(crate) async fn acquire_account_until(
        self: &Arc<Self>,
        account: &crate::http_verb::webhook::account::CostAccount,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Slot>, ()> {
        use crate::http_verb::webhook::account::CostAccount;
        match account {
            CostAccount::Webhook(_) => self.wait_for(self.cap, account.quota_key(), deadline).await,
            CostAccount::Principal(_) => Ok(None),
        }
    }

    async fn wait_for(
        self: &Arc<Self>,
        cap: Option<u32>,
        key: String,
        deadline: tokio::time::Instant,
    ) -> Result<Option<Slot>, ()> {
        let Some(cap) = cap else { return Ok(None) };
        let (id, mut rx) = {
            let mut m = self.map.lock_safe();
            let e = m.entry(key.clone()).or_default();
            if e.n < cap {
                e.n += 1;
                drop(m);
                return Ok(Some(Slot::new(self.clone(), key)));
            }
            let id = self.next_waiter.fetch_add(1, Ordering::Relaxed);
            let (tx, rx) = oneshot::channel();
            e.waiters.push_back((id, tx));
            (id, rx)
        };
        // Leaves the queue when the wait ends any way, including the future being dropped.
        let _queued = Queued { owner: self, key: &key, id };
        let polled = std::future::poll_fn(|cx| {
            #[cfg(test)]
            self.polls.fetch_add(1, Ordering::Relaxed);
            std::future::Future::poll(std::pin::Pin::new(&mut rx), cx)
        });
        if let Ok(Ok(slot)) = tokio::time::timeout_at(deadline, polled).await {
            return Ok(Some(slot));
        }
        #[cfg(test)]
        if let Some(f) = self.at_deadline.lock_safe().take() {
            f();
        }
        // A slot handed over as the deadline fired is still taken.
        rx.close();
        rx.try_recv().map(Some).map_err(|_| ())
    }

    fn take(self: &Arc<Self>, cap: Option<u32>, key: String) -> Result<Option<Slot>, ()> {
        let Some(cap) = cap else { return Ok(None) };
        {
            let mut m = self.map.lock_safe();
            let e = m.entry(key.clone()).or_default();
            if e.n >= cap {
                if e.n == 0 && e.waiters.is_empty() {
                    m.remove(&key);
                }
                drop(m);
                return Err(());
            }
            e.n += 1;
        }
        Ok(Some(Slot::new(self.clone(), key)))
    }

    /// A verified delivery's slot, taken under the owner's webhook account key at the per-principal cap
    /// (ADR-0161 D20). `Err(())` = the account is at its cap. A principal's account answers `Ok(None)`:
    /// it goes through [`Self::try_slot`], which alone decides the anonymous-under-auth rule.
    pub(crate) fn try_slot_account(
        self: &Arc<Self>,
        account: &crate::http_verb::webhook::account::CostAccount,
    ) -> Result<Option<Slot>, ()> {
        use crate::http_verb::webhook::account::CostAccount;
        match account {
            CostAccount::Webhook(_) => self.take(self.cap, account.quota_key()),
            CostAccount::Principal(_) => Ok(None),
        }
    }

    /// The caps on one principal's calls and on the anonymous callers' together, `None` for one that is off.
    pub(crate) fn caps(&self) -> (Option<u32>, Option<u32>) {
        (self.cap, self.anon_cap)
    }

    #[cfg(test)]
    /// Number of keys currently holding a slot (the map must hold only live principals).
    pub(crate) fn live_keys(&self) -> usize {
        self.map.lock_safe().len()
    }
}

/// A queued waiter's place, removed when the wait ends.
struct Queued<'a> {
    owner: &'a PrincipalInflight,
    key: &'a str,
    id: u64,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let mut m = self.owner.map.lock_safe();
        if let Some(e) = m.get_mut(self.key) {
            e.waiters.retain(|(id, _)| *id != self.id);
            if e.n == 0 && e.waiters.is_empty() {
                m.remove(self.key);
            }
        }
    }
}

/// Parse a per-principal cap variable: unset is `default`, `0`/`off` disables, anything but a whole
/// number of `unit` is an `Err` naming the variable (a boot refusal).
pub(crate) fn parse_cap(raw: Option<&str>, var: &str, unit: &str, default: u32) -> Result<Option<u32>, String> {
    let Some(raw) = raw else { return Ok(Some(default)) };
    let v = raw.trim();
    if v == "off" {
        return Ok(None);
    }
    if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(n) = v.parse::<u32>() {
            // `0`, `00` and the like disable the cap.
            return Ok((n != 0).then_some(n));
        }
    }
    Err(format!(
        "{var}='{}' is not a whole number of {unit}, `0` or `off`; refusing to start",
        crate::egress::escape_field(raw)
    ))
}

fn effective_global(global: usize) -> usize {
    if global == 0 {
        256
    } else {
        global
    }
}

/// Parse `RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL`. `global` is `RESTACT_MAX_WASM_INFLIGHT`
/// (0 = unbounded, treated as the 256 default). Unset: max(1, global/4). `0`/`off`: `Ok(None)`.
/// Anything else not a whole number >= 1: `Err` naming the variable.
pub(crate) fn parse_per_principal(raw: Option<&str>, global: usize) -> Result<Option<u32>, String> {
    let d = (effective_global(global) / 4).clamp(1, u32::MAX as usize) as u32;
    parse_cap(raw, "RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL", "invocations", d)
}

/// Parse `RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS`. Unset: max(1, global/2). Otherwise as above.
pub(crate) fn parse_anonymous(raw: Option<&str>, global: usize) -> Result<Option<u32>, String> {
    let d = (effective_global(global) / 2).clamp(1, u32::MAX as usize) as u32;
    parse_cap(raw, "RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS", "invocations", d)
}

/// Read both caps from the environment: the boot refusal for an unusable value. Echoes the
/// effective caps (the boot summary) and warns when an explicit per-principal value does not
/// leave room under the global cap.
pub(crate) fn from_env(global: usize) -> Result<PrincipalInflight, String> {
    let per = std::env::var("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL").ok();
    let anon = std::env::var("RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS").ok();
    let cap = parse_per_principal(per.as_deref(), global)?;
    let anon_cap = parse_anonymous(anon.as_deref(), global)?;
    if let (Some(c), Some(_)) = (cap, per.as_deref()) {
        if global != 0 && c as usize >= global {
            tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL={c} is not below RESTACT_MAX_WASM_INFLIGHT={global}; one principal can fill the host");
        }
    }
    let show = |c: Option<u32>| c.map_or_else(|| "off".to_string(), |n| n.to_string());
    tracing::info!(
        target: crate::telemetry::facade::TARGET_BOOT,
        "wasm in-flight caps: per principal {}, anonymous (only when authentication is configured) {}",
        show(cap),
        show(anon_cap)
    );
    Ok(PrincipalInflight::new(cap, anon_cap))
}

/// The detail of the refusal at one account's share of the open event streams.
const STREAMS_QUOTA_DETAIL: &str = "this account has too many event streams open on this node; close one and retry";
/// The detail of the refusal at the anonymous callers' share of them.
const STREAMS_ANONYMOUS_QUOTA_DETAIL: &str =
    "too many event streams from unauthenticated callers are open on this node; retry later";

/// The place in `shares` an event stream holds until it ends, or the `429` `quota` (`Retry-After: 1`).
#[allow(clippy::result_large_err)]
pub(crate) fn stream_slot(
    shares: &Arc<PrincipalInflight>,
    state: &AppState,
    principal: &Principal,
    topic: &str,
) -> Result<Option<Slot>, Response> {
    shares.try_slot(state, principal).map_err(|()| {
        let detail = if principal.is_anonymous() { STREAMS_ANONYMOUS_QUOTA_DETAIL } else { STREAMS_QUOTA_DETAIL };
        crate::http_util::problem(StatusCode::TOO_MANY_REQUESTS, "quota", detail.to_string(), topic)
    })
}

/// Parse `RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL` and `RESTACT_MAX_SSE_STREAMS_ANONYMOUS` for a node limit of
/// `node` streams, with the defaults and values of the wasm caps: a quarter and a half, from 256 when `node` is 0.
fn parse_stream_shares(
    per: Option<&str>,
    anon: Option<&str>,
    node: usize,
) -> Result<(Option<u32>, Option<u32>), String> {
    let part = |of: usize| (effective_global(node) / of).clamp(1, u32::MAX as usize) as u32;
    Ok((
        parse_cap(per, "RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL", "streams", part(4))?,
        parse_cap(anon, "RESTACT_MAX_SSE_STREAMS_ANONYMOUS", "streams", part(2))?,
    ))
}

/// Read both event-stream shares from the environment: the boot refusal for an unusable value, the boot line, and
/// a warning when one account's share is not below the node limit `node` (0 = unbounded).
pub(crate) fn streams_from_env(node: usize) -> Result<PrincipalInflight, String> {
    let per = std::env::var_os("RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL").map(|v| v.to_string_lossy().into_owned());
    let anon = std::env::var_os("RESTACT_MAX_SSE_STREAMS_ANONYMOUS").map(|v| v.to_string_lossy().into_owned());
    let (cap, anon_cap) = parse_stream_shares(per.as_deref(), anon.as_deref(), node)?;
    if let Some(c) = cap.filter(|c| node != 0 && *c as usize >= node) {
        tracing::warn!(target: crate::telemetry::facade::TARGET_BOOT, "warning: RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL={c} is not below RESTACT_MAX_SSE_STREAMS={node}; one account can hold every event stream");
    }
    let show = |c: Option<u32>| c.map_or_else(|| "off".to_string(), |n| n.to_string());
    tracing::info!(
        target: crate::telemetry::facade::TARGET_BOOT,
        "event stream shares: per principal {}, anonymous (only when authentication is configured) {}",
        show(cap),
        show(anon_cap)
    );
    Ok(PrincipalInflight::new(cap, anon_cap))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;
    use crate::tests::http_tests::{fresh_state, mk_state};
    use crate::wasm_exec::WasmtimeExecutor;
    use axum::http::StatusCode;

    fn p(sub: &str) -> Principal {
        Principal { subject: Some(sub.to_string()), ..Principal::default() }
    }

    /// An HS256-configured state (auth on): anonymous callers are "anonymous under auth".
    fn authed() -> Arc<AppState> {
        let exec = WasmtimeExecutor::new(Arc::new(MemStore::new())).expect("exec");
        mk_state(Arc::new(exec), Some(b"pi-secret".to_vec()), Default::default())
    }

    fn pi(cap: Option<u32>, anon: Option<u32>) -> Arc<PrincipalInflight> {
        Arc::new(PrincipalInflight::new(cap, anon))
    }

    fn take(pi: &Arc<PrincipalInflight>, st: &AppState, who: &Principal) -> Slot {
        pi.try_acquire(st, who, "").expect("admitted").expect("a capped principal gets a slot")
    }

    #[test]
    fn admits_up_to_the_cap_then_refuses() {
        let st = authed();
        let pi = pi(Some(2), Some(2));
        let _a = take(&pi, &st, &p("alice"));
        let _b = take(&pi, &st, &p("alice"));
        let refused = pi.try_acquire(&st, &p("alice"), "").err().expect("third is refused");
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(refused.headers().get("retry-after").map(|v| v.as_bytes()), Some(&b"1"[..]));
    }

    #[test]
    fn refusal_is_a_quota_problem() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let _a = take(&pi, &st, &p("alice"));
        let refused = pi.try_acquire(&st, &p("alice"), "").err().expect("refused");
        let body = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(axum::body::to_bytes(refused.into_body(), usize::MAX))
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["restact_code"], "quota", "{v}");
        assert_eq!(v["status"], 429);
    }

    #[test]
    fn drop_releases_the_slot() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice"), "").is_err(), "at the cap");
        drop(a);
        let _again = take(&pi, &st, &p("alice"));
    }

    #[test]
    fn the_map_holds_only_live_principals() {
        let st = authed();
        let pi = pi(Some(2), Some(2));
        assert_eq!(pi.live_keys(), 0);
        let a = take(&pi, &st, &p("alice"));
        let a2 = take(&pi, &st, &p("alice"));
        let b = take(&pi, &st, &p("bob"));
        assert_eq!(pi.live_keys(), 2, "one key per principal holding a slot");
        drop(a);
        assert_eq!(pi.live_keys(), 2, "alice still holds one");
        drop(a2);
        assert_eq!(pi.live_keys(), 1, "alice's entry is removed at zero");
        drop(b);
        assert_eq!(pi.live_keys(), 0, "no idle entries remain");
    }

    #[test]
    fn principals_are_independent() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice"), "").is_err());
        let _b = take(&pi, &st, &p("bob"));
    }

    #[test]
    fn disabled_never_refuses() {
        let st = authed();
        let pi = pi(None, None);
        for _ in 0..1000 {
            assert!(pi.try_acquire(&st, &p("alice"), "").expect("never refused").is_none(), "disabled -> no slot");
            assert!(pi.try_acquire(&st, &Principal::anonymous(), "").expect("never refused").is_none());
        }
    }

    #[test]
    fn anonymous_under_auth_uses_its_own_cap() {
        let st = authed();
        // Authenticated cap 1, anonymous cap 3: the two are independent.
        let pi = pi(Some(1), Some(3));
        let anon = Principal::anonymous();
        let _s: Vec<Slot> = (0..3).map(|_| take(&pi, &st, &anon)).collect();
        assert!(pi.try_acquire(&st, &anon, "").is_err(), "the fourth anonymous call is refused");
        // The anonymous bucket does not consume alice's slot, nor the reverse.
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice"), "").is_err());
    }

    #[test]
    fn anonymous_cap_disabled_while_per_principal_is_on() {
        let st = authed();
        let pi = pi(Some(1), None);
        for _ in 0..50 {
            assert!(pi.try_acquire(&st, &Principal::anonymous(), "").expect("admitted").is_none());
        }
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.try_acquire(&st, &p("alice"), "").is_err());
    }

    #[test]
    fn anonymous_on_an_open_host_is_never_capped() {
        // `fresh_state` has no auth configured: everyone is anonymous.
        let st = fresh_state();
        let pi = pi(Some(1), Some(1));
        for _ in 0..50 {
            assert!(
                pi.try_acquire(&st, &Principal::anonymous(), "").expect("never refused on an open host").is_none(),
                "an open host exempts anonymous callers (no slot taken)"
            );
        }
        assert_eq!(pi.live_keys(), 0);
    }

    // ---- the waiting acquire ----

    fn soon(ms: u64) -> tokio::time::Instant {
        tokio::time::Instant::now() + std::time::Duration::from_millis(ms)
    }

    /// A waiter that gave up between the pop and the send hands the count back unclaimed; the next waiter
    /// must get it with the count intact, not see the entry freed under it.
    #[tokio::test]
    async fn a_slot_offered_to_a_gone_waiter_passes_to_the_next_with_its_count_intact() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held = take(&pi, &st, &p("alice"));
        // A dead waiter at the front of the queue: its receiver is already gone.
        let (tx, rx) = oneshot::channel();
        drop(rx);
        pi.map.lock_safe().get_mut("alice").expect("alice's entry").waiters.push_back((u64::MAX, tx));
        let waiter = {
            let (pi, st) = (pi.clone(), st.clone());
            tokio::spawn(async move { pi.acquire_until(&st, &p("alice"), soon(5000)).await })
        };
        let queued = std::time::Instant::now();
        while pi.map.lock_safe().get("alice").is_none_or(|e| e.waiters.len() < 2) {
            assert!(queued.elapsed() < std::time::Duration::from_secs(5), "the live waiter never queued");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(held);
        let slot = waiter.await.unwrap().expect("the live waiter is served").expect("a capped principal gets a slot");
        assert!(
            pi.try_acquire(&st, &p("alice"), "").is_err(),
            "the count moved to the waiter's slot, so alice is still at her cap"
        );
        drop(slot);
        assert_eq!(pi.live_keys(), 0, "the entry goes with the last slot");
    }

    /// A slot handed over as the deadline fires is the waiter's, not lost to the refusal.
    #[tokio::test]
    async fn a_slot_handed_over_as_the_deadline_fires_is_taken() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held = take(&pi, &st, &p("alice"));
        *pi.at_deadline.lock_safe() = Some(Box::new(move || drop(held)));
        // The deadline is already past, so the wait ends at its first poll, and the hook then releases the
        // holder before the receiver closes.
        let past = tokio::time::Instant::now() - std::time::Duration::from_millis(1);
        let slot = pi.acquire_until(&st, &p("alice"), past).await.expect("the handed-over slot is taken");
        assert!(slot.is_some());
        assert!(pi.try_acquire(&st, &p("alice"), "").is_err(), "the slot it took holds alice's count");
    }

    #[tokio::test]
    async fn a_waiting_acquire_takes_the_slot_that_drops_and_refuses_at_its_deadline() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held = take(&pi, &st, &p("alice"));
        let t = std::time::Instant::now();
        assert!(pi.acquire_until(&st, &p("alice"), soon(150)).await.is_err(), "still at the cap at the deadline");
        assert!(t.elapsed() >= std::time::Duration::from_millis(140), "it waited for the deadline");
        let waiter = {
            let (pi, st) = (pi.clone(), st.clone());
            tokio::spawn(async move { pi.acquire_until(&st, &p("alice"), soon(5000)).await.map(|s| s.is_some()) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(held);
        assert_eq!(waiter.await.unwrap(), Ok(true), "a dropped slot wakes the waiter");
        assert_eq!(pi.live_keys(), 0, "a dropped waiter leaves nothing behind");
    }

    #[tokio::test]
    async fn a_waiting_acquire_never_waits_on_another_principal_and_exempt_callers_pass() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let _a = take(&pi, &st, &p("alice"));
        assert!(pi.acquire_until(&st, &p("bob"), soon(50)).await.expect("bob has his own slots").is_some());
        let open = fresh_state();
        assert!(pi.acquire_until(&open, &Principal::anonymous(), soon(50)).await.expect("exempt").is_none());
    }

    #[tokio::test]
    async fn a_slot_drop_wakes_only_its_own_keys_waiters() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held_a = take(&pi, &st, &p("alice"));
        let held_b = take(&pi, &st, &p("bob"));
        let waiters: Vec<_> = (0..8)
            .map(|_| {
                let (pi, st) = (pi.clone(), st.clone());
                tokio::spawn(async move {
                    let slot = pi.acquire_until(&st, &p("alice"), soon(5000)).await;
                    // A served waiter keeps its slot, so the next one is not woken in turn.
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    slot.map(|s| s.is_some())
                })
            })
            .collect();
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let parked = pi.polls.load(Ordering::Relaxed);
        assert_eq!(parked, 8, "each waiter polled once to park");
        drop(held_b);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pi.polls.load(Ordering::Relaxed), parked, "another principal's drop polled no waiter on alice");
        assert!(waiters.iter().all(|w| !w.is_finished()));
        drop(held_a);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(pi.polls.load(Ordering::Relaxed), parked + 1, "alice's own drop woke exactly one waiter");
        for w in waiters {
            w.abort();
        }
    }

    #[tokio::test]
    async fn waiters_on_one_key_are_served_in_arrival_order_and_a_new_arrival_does_not_overtake() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held = take(&pi, &st, &p("alice"));
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut joins = Vec::new();
        for i in 0..3u32 {
            let (pi, st, order) = (pi.clone(), st.clone(), order.clone());
            joins.push(tokio::spawn(async move {
                let slot = pi.acquire_until(&st, &p("alice"), soon(5000)).await.expect("served");
                order.lock_safe().push(i);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                drop(slot);
            }));
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        drop(held);
        // A caller arriving while the slot is passed along queues behind the three.
        assert!(pi.try_slot(&st, &p("alice")).is_err(), "the freed slot went to a waiter, not a newcomer");
        for j in joins {
            j.await.unwrap();
        }
        assert_eq!(*order.lock_safe(), vec![0, 1, 2]);
        assert_eq!(pi.live_keys(), 0);
    }

    #[tokio::test]
    async fn a_waiter_that_gave_up_passes_its_turn_on() {
        let st = authed();
        let pi = pi(Some(1), Some(1));
        let held = take(&pi, &st, &p("alice"));
        let quitter = {
            let (pi, st) = (pi.clone(), st.clone());
            tokio::spawn(async move { pi.acquire_until(&st, &p("alice"), soon(5000)).await.map(|s| s.is_some()) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let next = {
            let (pi, st) = (pi.clone(), st.clone());
            tokio::spawn(async move { pi.acquire_until(&st, &p("alice"), soon(5000)).await.map(|s| s.is_some()) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        quitter.abort();
        let _ = quitter.await;
        drop(held);
        assert_eq!(next.await.unwrap(), Ok(true));
        assert_eq!(pi.live_keys(), 0);
    }

    // ---- config parsing ----

    #[test]
    fn per_principal_default_is_a_quarter_of_the_global_cap() {
        assert_eq!(parse_per_principal(None, 256), Ok(Some(64)));
        assert_eq!(parse_per_principal(None, 100), Ok(Some(25)));
        // global 0 (unbounded) falls back to the 256 default.
        assert_eq!(parse_per_principal(None, 0), Ok(Some(64)));
    }

    #[test]
    fn anonymous_default_is_half_the_global_cap() {
        assert_eq!(parse_anonymous(None, 256), Ok(Some(128)));
        assert_eq!(parse_anonymous(None, 100), Ok(Some(50)));
        assert_eq!(parse_anonymous(None, 0), Ok(Some(128)));
    }

    #[test]
    fn defaults_floor_at_one_when_the_global_cap_is_small() {
        for g in [1usize, 2, 3] {
            assert_eq!(parse_per_principal(None, g), Ok(Some(1)), "per-principal, global={g}");
        }
        assert_eq!(parse_anonymous(None, 1), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 2), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 3), Ok(Some(1)));
        assert_eq!(parse_anonymous(None, 4), Ok(Some(2)));
    }

    #[test]
    fn explicit_numbers_are_taken_as_given() {
        assert_eq!(parse_per_principal(Some("7"), 256), Ok(Some(7)));
        assert_eq!(parse_per_principal(Some(" 7 "), 256), Ok(Some(7)));
        assert_eq!(parse_anonymous(Some("9"), 256), Ok(Some(9)));
        assert_eq!(parse_per_principal(Some("4294967295"), 256), Ok(Some(u32::MAX)));
    }

    #[test]
    fn zero_and_off_disable_each_cap() {
        for raw in ["0", "off"] {
            assert_eq!(parse_per_principal(Some(raw), 256), Ok(None), "per-principal {raw}");
            assert_eq!(parse_anonymous(Some(raw), 256), Ok(None), "anonymous {raw}");
        }
    }

    #[test]
    fn whitespace_and_zero_spellings_are_handled_after_trimming() {
        for raw in ["00", " 0 ", " off ", "off\n"] {
            assert_eq!(parse_per_principal(Some(raw), 256), Ok(None), "per-principal {raw:?}");
            assert_eq!(parse_anonymous(Some(raw), 256), Ok(None), "anonymous {raw:?}");
        }
        assert_eq!(parse_per_principal(Some("007"), 256), Ok(Some(7)));
    }

    #[test]
    fn junk_is_an_error_naming_the_variable() {
        for raw in ["", "  ", "-1", "x", "1.5", "+3", "1e2", "4294967296", "OFF "] {
            let e = parse_per_principal(Some(raw), 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_WASM_INFLIGHT_PER_PRINCIPAL"), "{raw:?}: {e}");
            let e = parse_anonymous(Some(raw), 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_WASM_INFLIGHT_ANONYMOUS"), "{raw:?}: {e}");
        }
    }

    #[test]
    fn stream_shares_default_to_a_quarter_and_a_half_of_the_node_limit() {
        assert_eq!(parse_stream_shares(None, None, 256), Ok((Some(64), Some(128))));
        assert_eq!(parse_stream_shares(None, None, 100), Ok((Some(25), Some(50))));
        assert_eq!(parse_stream_shares(None, None, 1), Ok((Some(1), Some(1))));
        assert_eq!(parse_stream_shares(None, None, 0), Ok((Some(64), Some(128))), "an unbounded node keeps the shares");
        assert_eq!(parse_stream_shares(Some("7"), Some("9"), 0), Ok((Some(7), Some(9))));
        assert_eq!(parse_stream_shares(Some("0"), Some("off"), 256), Ok((None, None)));
    }

    #[test]
    fn a_junk_stream_share_is_an_error_naming_the_variable() {
        for raw in ["", "-1", "x", "1.5"] {
            let e = parse_stream_shares(Some(raw), None, 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_SSE_STREAMS_PER_PRINCIPAL"), "{raw:?}: {e}");
            let e = parse_stream_shares(None, Some(raw), 256).expect_err(raw);
            assert!(e.contains("RESTACT_MAX_SSE_STREAMS_ANONYMOUS"), "{raw:?}: {e}");
        }
    }
}
