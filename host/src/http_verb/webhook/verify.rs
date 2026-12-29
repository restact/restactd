//! The steps of the draft's "Verifying a delivery" that make no call into an executor (ADR-0161 D17):
//! the size and route checks, the header fields, the key checks, the MAC under its semaphore, and the
//! replay identity. The edge (`invoke.rs`) orders them, runs the claim and invokes the verb.
//!
//! A refusal is a [`Refused`]: the wire answer and the one audit reason. Every step-5 refusal is
//! byte-identical on the wire, so a sender cannot tell which check failed.

use super::keys::{KeyCache, KeyId, KeyRefusal, OwnerTag, RefreshOutcome, ResolvedKey};
use super::schemes::{self, Parsed, Reason, Scheme};
use crate::quota::QuotaClock;
use crate::secret_lookup::{self, Granted, SecretLookup, SecretRequest, SecretSource, SecretUse};
use crate::sync::LockExt;
use crate::telemetry::instruments;
use crate::webhook_replay::{FullScope, ReplayId, Retention, HOST_CAP_VAR, OWNER_CAP_VAR};
use axum::body::Bytes;
use axum::http::StatusCode;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

pub(crate) const SIGNED_ONLY: &str = "this route accepts only signed deliveries";
pub(crate) const OWN_ROUTE_ONLY: &str = "this verb accepts only signed deliveries at its own route";
/// Step 5's one detail: it names neither the check that failed nor anything about the reference.
const UNAVAILABLE: &str = "this route cannot verify deliveries right now; try again shortly";

/// `github` keeps an identity for 72 hours from acceptance; a timestamped scheme for the window plus
/// a 60 s margin for clock skew (ADR-0161 D21).
const GITHUB_RETENTION_SECS: u64 = 72 * 3600;
const TIMESTAMP_RETENTION_SECS: u64 = 360;

/// Every `reason` of a delivery: the draft's closed set of audit reasons, and `NoReason` where it has none.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum AuditReason {
    NoReason,
    TooLarge,
    WrongRoute,
    MissingHeader,
    MalformedHeader,
    StaleTimestamp,
    FutureTimestamp,
    Mismatch,
    NotBound,
    SecretDenied,
    SecretUnavailable,
    KeyTooShort,
    OwnerChanged,
    Replay,
    InFlight,
    GuardFull,
    Quota,
    RateLimited,
}

impl AuditReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoReason => "none",
            Self::TooLarge => "too-large",
            Self::WrongRoute => "wrong-route",
            Self::MissingHeader => "missing-header",
            Self::MalformedHeader => "malformed-header",
            Self::StaleTimestamp => "stale-timestamp",
            Self::FutureTimestamp => "future-timestamp",
            Self::Mismatch => "mismatch",
            Self::NotBound => "not-bound",
            Self::SecretDenied => "secret-denied",
            Self::SecretUnavailable => "secret-unavailable",
            Self::KeyTooShort => "key-too-short",
            Self::OwnerChanged => "owner-changed",
            Self::Replay => "replay",
            Self::InFlight => "in-flight",
            Self::GuardFull => "guard-full",
            Self::Quota => "quota",
            Self::RateLimited => "rate-limited",
        }
    }

    /// A sender can trigger these for free (steps 1 to 4), so their lines are rate-limited.
    pub(crate) const fn is_free(self) -> bool {
        matches!(
            self,
            Self::TooLarge
                | Self::WrongRoute
                | Self::MissingHeader
                | Self::MalformedHeader
                | Self::StaleTimestamp
                | Self::FutureTimestamp
        )
    }
}

impl From<Reason> for AuditReason {
    fn from(r: Reason) -> Self {
        match r {
            Reason::MissingHeader => Self::MissingHeader,
            Reason::MalformedHeader => Self::MalformedHeader,
            Reason::StaleTimestamp => Self::StaleTimestamp,
            Reason::FutureTimestamp => Self::FutureTimestamp,
            Reason::Mismatch => Self::Mismatch,
            Reason::KeyTooShort => Self::KeyTooShort,
        }
    }
}

/// What became of a delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryOutcome {
    Accepted,
    Refused,
    Released,
    Unknown,
}

impl DeliveryOutcome {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Refused => "refused",
            Self::Released => "released",
            Self::Unknown => "unknown",
        }
    }
}

/// A refused delivery: the answer and the audit reason from the draft's closed set.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) status: StatusCode,
    pub(crate) code: &'static str,
    pub(crate) detail: String,
    /// The audit reason (draft, "Failures and audit").
    pub(crate) reason: AuditReason,
    /// `owner` or `host`, on a `guard-full` refusal.
    pub(crate) scope: Option<&'static str>,
    /// Step 5's `503` carries `Retry-After: 1`.
    pub(crate) retry_after: bool,
}

fn refused(status: StatusCode, code: &'static str, detail: String, reason: AuditReason) -> Refused {
    Refused { status, code, detail, reason, scope: None, retry_after: false }
}

/// Step 5's refusal: one status, one detail and one header whatever failed.
pub(crate) fn unavailable(reason: AuditReason) -> Refused {
    Refused {
        retry_after: true,
        ..refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable", UNAVAILABLE.to_string(), reason)
    }
}

/// Step 7's refusal when the guard's store does not answer: nothing runs, and no first delivery is attested.
pub(crate) fn guard_unavailable() -> Refused {
    let r = refused(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the replay guard could not record this delivery; retry later".to_string(),
        AuditReason::GuardFull,
    );
    Refused { retry_after: true, ..r }
}

/// A delivery the claim limiter did not admit (ADR-0183), refused before anything was claimed: the owner's
/// account share is `429` `quota`, a node with no capacity left `503` `unavailable`. The detail says it is
/// the node's claim capacity, not the replay guard, so no variable is named.
pub(crate) fn claim_not_admitted(account_share: bool) -> Refused {
    let r = if account_share {
        refused(
            StatusCode::TOO_MANY_REQUESTS,
            "quota",
            "the owner's webhook account has too many deliveries starting on this node; retry shortly".to_string(),
            AuditReason::Quota,
        )
    } else {
        refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "this node is starting too many deliveries (its claim capacity, not the replay guard); retry later"
                .to_string(),
            AuditReason::GuardFull,
        )
    };
    Refused { retry_after: true, ..r }
}

/// `403 signature-invalid`, the draft's detail and one reason (steps 4 and 6).
fn signature_invalid(why: &str, reason: AuditReason) -> Refused {
    refused(StatusCode::FORBIDDEN, "signature-invalid", format!("{SIGNED_ONLY}: {why}"), reason)
}

/// Step 1: the content is no larger than the server verifies.
pub(crate) fn check_size(len: usize, cap: usize) -> Result<(), Refused> {
    if len > cap {
        return Err(refused(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload-too-large",
            format!("the delivery is larger than the {cap} bytes this server verifies"),
            AuditReason::TooLarge,
        ));
    }
    Ok(())
}

/// Step 2: the request reaches the verb at the route it is defined at, not by inheritance.
pub(crate) fn check_route(requested: &str, defining: Option<&str>) -> Result<(), Refused> {
    let own =
        defining.is_some_and(|d| crate::registry::canonical_route(d) == crate::registry::canonical_route(requested));
    if own {
        return Ok(());
    }
    Err(refused(StatusCode::FORBIDDEN, "forbidden", OWN_ROUTE_ONLY.to_string(), AuditReason::WrongRoute))
}

/// Step 4: the scheme's header fields, read from the raw map (none for an entry that carries no
/// request, so the facet gets `missing-header`).
pub(crate) fn parse_fields(
    scheme: Scheme,
    headers: Option<&axum::http::HeaderMap>,
    now_secs: i64,
) -> Result<Parsed, Refused> {
    let empty = axum::http::HeaderMap::new();
    schemes::parse(scheme, headers.unwrap_or(&empty), now_secs).map_err(|r| signature_invalid(r.as_str(), r.into()))
}

/// Step 5, first: the owner is still who accepted the deliveries.
pub(crate) fn check_accepted_by(decl: &crate::http_verb::VerifyDecl, owner: &str) -> Result<(), Refused> {
    if decl.accepted_by != owner {
        return Err(unavailable(AuditReason::OwnerChanged));
    }
    Ok(())
}

/// Step 5 up to the key, for the server's own secrets: the owner may read the reference and its `verifiers` member lists
/// this route and owner. A reference the owner cannot read answers as an absent one. The answer names the one value that may
/// serve this delivery; a record without a `version` has none.
pub(crate) fn check_reference(
    source: &SecretSource<'_>,
    decl: &crate::http_verb::VerifyDecl,
    route: &str,
    owner: &str,
) -> Result<KeyId, Refused> {
    let route = crate::registry::canonical_route(route);
    let principal = crate::wasm_exec::registrant_principal(owner);
    let granted = source.check(&delivery_request(decl, &route, owner, &principal)).map_err(lookup_refused)?;
    let version = granted.version.ok_or_else(|| lookup_refused(secret_lookup::Refused::NoValue))?;
    Ok(KeyId { reference: decl.secret.clone(), version })
}

/// Step 5's key from an embedder's lookup. It is asked at every delivery, so a refusal or a new key counts at once and
/// a mismatch needs no second look. Blocking.
pub(crate) fn ask_key(
    lookup: &dyn SecretLookup,
    decl: &crate::http_verb::VerifyDecl,
    route: &str,
    owner: &str,
    scheme: Scheme,
) -> Result<Key, Refused> {
    let route = crate::registry::canonical_route(route);
    let principal = crate::wasm_exec::registrant_principal(owner);
    let value = SecretSource::Embedder(lookup)
        .value(&delivery_request(decl, &route, owner, &principal), &Granted::default())
        .map_err(lookup_refused)?;
    decode(scheme, &ResolvedKey { key: Arc::new(value), resolved_at: Instant::now() })
}

fn delivery_request<'a>(
    decl: &'a crate::http_verb::VerifyDecl,
    route: &'a str,
    owner: &'a str,
    principal: &'a crate::auth::Principal,
) -> SecretRequest<'a> {
    SecretRequest { name: &decl.secret, principal, usage: SecretUse::Webhook { route, owner } }
}

/// A refused lookup as its audit reason; the wire answer is the same for all of them.
pub(crate) fn lookup_refused(r: secret_lookup::Refused) -> Refused {
    use secret_lookup::Refused as L;
    unavailable(match r {
        L::NotMount | L::NotBound(_) => AuditReason::NotBound,
        L::Denied => AuditReason::SecretDenied,
        L::Fault(_) | L::NoValue | L::Failed => AuditReason::SecretUnavailable,
    })
}

/// The first 16 bytes of the SHA-256 of the owner's webhook account key (ADR-0161 D21).
pub(crate) fn owner_tag(owner: &str) -> OwnerTag {
    let key = super::account::CostAccount::webhook(owner).quota_key();
    let d = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&d.as_ref()[..16]);
    tag
}

/// A key and the instant it was resolved; the bytes wipe on drop.
pub(crate) struct Key {
    bytes: Zeroizing<Vec<u8>>,
    resolved_at: Instant,
}

fn decode(scheme: Scheme, resolved: &ResolvedKey) -> Result<Key, Refused> {
    match schemes::decode_key(scheme, resolved.key.expose_bytes()) {
        Ok(bytes) => Ok(Key { bytes, resolved_at: resolved.resolved_at }),
        Err(_) => Err(unavailable(AuditReason::KeyTooShort)),
    }
}

/// Step 5's key: from the cache or one resolve, then the 16-byte floor.
pub(crate) async fn resolve_key(cache: &KeyCache, owner: OwnerTag, id: &KeyId, scheme: Scheme) -> Result<Key, Refused> {
    let resolved = cache.lookup(owner, id).await.map_err(|r: KeyRefusal| unavailable(r.audit_reason()))?;
    decode(scheme, &resolved)
}

/// Calls of an embedder's lookup at once on this node, of which one owner may hold half: a delivery is not yet
/// authenticated there, so a slow lookup must not let one route's senders take every blocking thread.
pub(crate) const LOOKUP_PERMITS: usize = 32;

/// The blocking-thread bound of step 6: `max(2, cores / 2)` permits, of which one owner tag may hold
/// at most half, so a flood signed for one owner cannot starve every other owner's deliveries.
pub(crate) fn mac_permits_for(cores: usize) -> usize {
    (cores / 2).max(2)
}

struct GateInner {
    total: usize,
    owner_cap: usize,
    st: Mutex<GateState>,
    freed: tokio::sync::Notify,
}

struct GateState {
    free: usize,
    held: HashMap<OwnerTag, usize>,
}

pub(crate) struct MacGate {
    inner: Arc<GateInner>,
}

impl std::fmt::Debug for MacGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacGate").field("total", &self.inner.total).field("free", &self.free()).finish()
    }
}

/// A MAC slot; it returns to the gate when dropped.
pub(crate) struct MacPermit {
    inner: Arc<GateInner>,
    owner: OwnerTag,
}

impl Drop for MacPermit {
    fn drop(&mut self) {
        {
            let mut st = self.inner.st.lock_safe();
            st.free += 1;
            if let Some(n) = st.held.get_mut(&self.owner) {
                *n -= 1;
                if *n == 0 {
                    st.held.remove(&self.owner);
                }
            }
        }
        self.inner.freed.notify_waiters();
    }
}

impl MacGate {
    pub(crate) fn new(total: usize) -> MacGate {
        let total = total.max(1);
        let inner = GateInner {
            total,
            owner_cap: (total / 2).max(1),
            st: Mutex::new(GateState { free: total, held: HashMap::new() }),
            freed: tokio::sync::Notify::new(),
        };
        MacGate { inner: Arc::new(inner) }
    }

    #[cfg(test)]
    pub(crate) fn total(&self) -> usize {
        self.inner.total
    }

    #[cfg(test)]
    pub(crate) fn owner_cap(&self) -> usize {
        self.inner.owner_cap
    }

    pub(crate) fn free(&self) -> usize {
        self.inner.st.lock_safe().free
    }

    /// A permit if one is free and `owner` is under its share.
    pub(crate) fn try_acquire(&self, owner: OwnerTag) -> Option<MacPermit> {
        let mut st = self.inner.st.lock_safe();
        if st.free == 0 || st.held.get(&owner).copied().unwrap_or(0) >= self.inner.owner_cap {
            return None;
        }
        st.free -= 1;
        *st.held.entry(owner).or_insert(0) += 1;
        Some(MacPermit { inner: self.inner.clone(), owner })
    }

    /// Waits for a permit; the request's own timeout bounds the wait, as it drops this future.
    pub(crate) async fn acquire(&self, owner: OwnerTag) -> MacPermit {
        loop {
            let notified = self.inner.freed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(p) = self.try_acquire(owner) {
                return p;
            }
            notified.await;
        }
    }
}

/// One MAC on a blocking thread, the permit moving into the closure so the thread count stays
/// bounded after the request gives up.
async fn mac_once(
    gate: &MacGate,
    owner: OwnerTag,
    key: Key,
    parsed: &Arc<Parsed>,
    body: &Bytes,
) -> Result<[u8; 32], Refused> {
    let permit = gate.acquire(owner).await;
    let (parsed, body) = (parsed.clone(), body.clone());
    let joined = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        schemes::verify(&key.bytes, &[&parsed.prefix, &body], &parsed.candidates)
    })
    .await;
    match joined {
        Ok(Ok(mac)) => Ok(mac),
        Ok(Err(_)) => Err(signature_invalid("does not match", AuditReason::Mismatch)),
        Err(_) => Err(unavailable(AuditReason::SecretUnavailable)),
    }
}

/// Step 6: the MAC over the scheme's signed content. A mismatch against a key older than five seconds
/// re-resolves the key once and checks again, so a key rotated on another node verifies at once; no
/// MAC permit is held across the re-resolve. Without a cache the key was fetched for this delivery, so a mismatch is
/// final. Returns the MAC the server computed.
pub(crate) async fn check_signature(
    gate: &MacGate,
    kept: Option<(&KeyCache, &KeyId)>,
    owner: OwnerTag,
    scheme: Scheme,
    parsed: &Arc<Parsed>,
    body: &Bytes,
    key: Key,
) -> Result<[u8; 32], Refused> {
    let stale = key.resolved_at;
    let first = mac_once(gate, owner, key, parsed, body).await;
    let Some((cache, id)) = kept else { return first };
    match first {
        Err(first) if first.reason == AuditReason::Mismatch => match cache.refresh(owner, id, stale).await {
            RefreshOutcome::Refreshed(newer) => mac_once(gate, owner, decode(scheme, &newer)?, parsed, body).await,
            RefreshOutcome::RateLimited => Err(signature_invalid("does not match", AuditReason::RateLimited)),
            RefreshOutcome::Mismatch => Err(first),
        },
        other => other,
    }
}

/// The identity of a delivery: the route, the reference path and the MAC the server computed, NUL
/// separated (ADR-0161 D21). The route is the verb's own, never the request target's text.
pub(crate) fn replay_identity(route: &str, reference: &str, mac: &[u8; 32]) -> ReplayId {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(crate::registry::canonical_route(route).as_bytes());
    ctx.update(&[0]);
    ctx.update(reference.as_bytes());
    ctx.update(&[0]);
    ctx.update(mac);
    let mut id = [0u8; 32];
    id.copy_from_slice(ctx.finish().as_ref());
    id
}

/// How long the identity is kept: `github` for 72 hours, a timestamped scheme until its timestamp plus 360 s.
pub(crate) fn retention(parsed: &Parsed) -> Retention {
    match parsed.timestamp {
        Some(ts) => Retention::Until(ts.saturating_add(TIMESTAMP_RETENTION_SECS)),
        None => Retention::For(GITHUB_RETENTION_SECS),
    }
}

/// Step 7's refusal when the guard cannot record another identity; the detail names the scope's variable.
pub(crate) fn guard_full(scope: FullScope) -> Refused {
    let (name, detail) = match scope {
        FullScope::Owner => (
            "owner",
            format!("the replay guard for this route's owner is full; the server operator can raise {OWNER_CAP_VAR}"),
        ),
        FullScope::Host => {
            ("host", format!("this server's replay guard is full; the server operator can raise {HOST_CAP_VAR}"))
        }
    };
    Refused {
        scope: Some(name),
        ..refused(StatusCode::SERVICE_UNAVAILABLE, "unavailable", detail, AuditReason::GuardFull)
    }
}

/// The audit counter's name (draft, "Audit"): `scheme`, `outcome` and `reason`, and no route, whose
/// values an attacker chooses without bound.
pub(crate) const DELIVERIES_COUNTER: &str = concat!("restact", ".webhook.deliveries");
/// Audit lines of steps 1 to 4 that the limiter withheld.
pub(crate) const AUDIT_DROPPED_COUNTER: &str = concat!("restact", ".webhook.audit.dropped");

/// Every `outcome` the counter records.
pub(crate) const OUTCOMES: &[&str] = &[
    DeliveryOutcome::Accepted.as_str(),
    DeliveryOutcome::Refused.as_str(),
    DeliveryOutcome::Released.as_str(),
    DeliveryOutcome::Unknown.as_str(),
];
/// Every `reason` the counter records.
pub(crate) const REASONS: &[&str] = &[
    AuditReason::NoReason.as_str(),
    AuditReason::TooLarge.as_str(),
    AuditReason::WrongRoute.as_str(),
    AuditReason::MissingHeader.as_str(),
    AuditReason::MalformedHeader.as_str(),
    AuditReason::StaleTimestamp.as_str(),
    AuditReason::FutureTimestamp.as_str(),
    AuditReason::Mismatch.as_str(),
    AuditReason::NotBound.as_str(),
    AuditReason::SecretDenied.as_str(),
    AuditReason::SecretUnavailable.as_str(),
    AuditReason::KeyTooShort.as_str(),
    AuditReason::OwnerChanged.as_str(),
    AuditReason::Replay.as_str(),
    AuditReason::InFlight.as_str(),
    AuditReason::GuardFull.as_str(),
    AuditReason::Quota.as_str(),
    AuditReason::RateLimited.as_str(),
];
/// The `reason`s of withheld audit lines: those `is_free` names, the only ones limited.
pub(crate) const FREE_REASONS: &[&str] = &[
    AuditReason::TooLarge.as_str(),
    AuditReason::WrongRoute.as_str(),
    AuditReason::MissingHeader.as_str(),
    AuditReason::MalformedHeader.as_str(),
    AuditReason::StaleTimestamp.as_str(),
    AuditReason::FutureTimestamp.as_str(),
];

pub(crate) fn delivery_labels(
    scheme: &str,
    outcome: DeliveryOutcome,
    reason: AuditReason,
) -> [(&'static str, String); 3] {
    [("scheme", scheme.to_string()), ("outcome", outcome.as_str().to_string()), ("reason", reason.as_str().to_string())]
}

/// Lines per reason per window for steps 1 to 4: enough to see a pattern, too few to fill a log.
const AUDIT_LINES_PER_WINDOW: u32 = 20;
const AUDIT_WINDOW: Duration = Duration::from_secs(60);

/// The limiter a host starts with.
pub(crate) fn default_audit_limiter() -> AuditLimiter {
    AuditLimiter::new(AUDIT_LINES_PER_WINDOW, AUDIT_WINDOW, Arc::new(crate::quota::InstantClock))
}

/// Count a delivery's outcome, and write its audit line unless the limiter withholds it. The line names
/// the reason, the scheme and the route; never the signature, the key, its length or the content.
pub(crate) fn record(
    limiter: &AuditLimiter,
    route: &str,
    scheme: &str,
    outcome: DeliveryOutcome,
    reason: AuditReason,
    scope: Option<&str>,
) {
    crate::telemetry::metrics::add_counter(
        &instruments::WEBHOOK_DELIVERIES,
        1,
        &delivery_labels(scheme, outcome, reason),
    );
    if outcome == DeliveryOutcome::Accepted {
        return;
    }
    if reason.is_free() && !limiter.admit(reason) {
        return;
    }
    let route = crate::egress::escape_field(route);
    // A delivery with no draft reason (an unknown outcome, a verb's own failure) names its outcome instead,
    // so the line never carries a reason outside the draft's closed set.
    let what = if reason == AuditReason::NoReason {
        format!("outcome={}", outcome.as_str())
    } else {
        format!("reason={}", reason.as_str())
    };
    match scope {
        Some(scope) => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_WEBHOOK_AUDIT, "webhook-audit: {what} scheme={scheme} route={route} scope={scope}")
        }
        None => {
            tracing::warn!(target: crate::telemetry::facade::TARGET_WEBHOOK_AUDIT, "webhook-audit: {what} scheme={scheme} route={route}")
        }
    }
}

/// A per-reason window on the audit lines that anyone can trigger for free (steps 1 to 4); the lines
/// past the window are counted, not written.
pub(crate) struct AuditLimiter {
    max: u32,
    window: Duration,
    clock: Arc<dyn QuotaClock>,
    seen: Mutex<HashMap<AuditReason, (Instant, u32)>>,
    dropped: AtomicU64,
}

impl std::fmt::Debug for AuditLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditLimiter").field("max", &self.max).field("dropped", &self.dropped()).finish()
    }
}

impl AuditLimiter {
    pub(crate) fn new(max_per_window: u32, window: Duration, clock: Arc<dyn QuotaClock>) -> Self {
        Self { max: max_per_window, window, clock, seen: Mutex::new(HashMap::new()), dropped: AtomicU64::new(0) }
    }

    /// Whether a line for `reason` may be written now.
    pub(crate) fn admit(&self, reason: AuditReason) -> bool {
        let now = self.clock.now();
        let mut seen = self.seen.lock_safe();
        let slot = seen.entry(reason).or_insert((now, 0));
        if now.saturating_duration_since(slot.0) >= self.window {
            *slot = (now, 0);
        }
        if slot.1 < self.max {
            slot.1 += 1;
            return true;
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
        let labels = [("reason", reason.as_str().to_string())];
        crate::telemetry::metrics::add_counter(&instruments::WEBHOOK_AUDIT_DROPPED, 1, &labels);
        false
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}
