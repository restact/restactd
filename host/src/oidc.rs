//! Generic OIDC / JWKS bearer-JWT verification (ADR-0026 Phase 2).
//!
//! This layers cryptographic, vendor-neutral JWT verification onto the ordered
//! identity chain in `authenticate_request`: a forwarded `Authorization: Bearer`
//! (or a configured header) RS256/ES256 token is verified against the issuer's
//! JWKS, **superseding Phase 1's trust assumption** — a deployment switches from
//! the trusted-header demo to real verification by config alone.
//!
//! Security posture, all fail-closed:
//! - The verification **algorithm is pinned from the JWK** (`RSA`→RS256,
//!   `EC P-256`→ES256), never from the attacker-controlled token header (no
//!   alg-confusion / `none` bypass — `jsonwebtoken` then rejects a header `alg`
//!   that disagrees with the pinned one).
//! - `iss` and `aud` are validated by `jsonwebtoken` (audience validation is
//!   **mandatory** — the verifier cannot be built without an audience).
//! - `exp`/`nbf`/`iat` are validated here against an injected `now` so the logic
//!   is deterministic and unit-testable, and so we reproduce SEC-M3: with the
//!   wall clock unavailable (`now == 0`) an `exp`-bearing token is rejected
//!   rather than honored.
//! - The JWKS is fetched over HTTPS (enforced in `build_oidc_config` — a remote
//!   plaintext URL is refused; only loopback `http://` is allowed for the
//!   dev/test harness, since a plaintext JWKS is MITM-able and *is* the trust
//!   root), **size-capped**, cached with a TTL, and refetched on an unknown
//!   `kid` — but refetches are **throttled** so a flood of bogus-`kid` tokens
//!   can't amplify into a JWKS-fetch DoS. A fetch failure fails closed (the token
//!   is rejected, never accepted on stale-but-absent keys).
//!
//! The blocking HTTPS fetch sits behind the `JwksProvider` seam so the crypto +
//! claim logic is fully unit-testable offline (a static provider). The fetch runs
//! detached on the blocking pool; a request waits for it on the async side, so
//! neither stalls the reactor nor holds a pool thread. Like HS256/trusted-header auth this is
//! **deployment config, not a protocol capability**: it is not advertised in the
//! discovery document and there is no conformance change.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::HeaderMap;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};

use crate::auth::Principal;

mod claims;
pub(crate) use claims::ClaimName;
use claims::MappedClaim;

/// Clock-skew tolerance (seconds) for `nbf`/`iat`. Applied only in the *lenient*
/// direction (accepting a token whose clock is slightly off); `exp` stays strict
/// and un-leewayed, mirroring the HS256 path's fail-closed expiry. The HS256 verifier shares it
/// for `nbf` and for the lifetime cap.
pub(crate) const LEEWAY_SECS: u64 = 60;

/// Cap on a fetched JWKS document, so a hostile/oversized `jwks_url` can't stream
/// unbounded memory into the host.
const MAX_JWKS_BYTES: u64 = 1 << 20; // 1 MiB

/// Default JWKS cache TTL (seconds) when `RESTACT_OIDC_JWKS_TTL_SECS` is unset.
pub(crate) const DEFAULT_JWKS_TTL_SECS: u64 = 3600;

/// Minimum seconds between JWKS (re)fetch attempts. Bounds the unknown-`kid`
/// refetch path so attacker-supplied bogus `kid`s can't amplify into a fetch DoS.
const MIN_REFETCH_SECS: u64 = 60;
/// The JWKS fetch's overall deadline; a waiter's own deadline is the same, so none outlives its fetch.
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
/// The most requests that may wait on one JWKS fetch; one more is refused with `KeysBusy`.
pub(crate) const MAX_FETCH_WAITERS: usize = 256;

/// Static OIDC verifier configuration, parsed from `RESTACT_OIDC_*` env vars.
#[derive(Clone, Debug)]
pub(crate) struct OidcConfig {
    /// Expected `iss` claim. Required.
    pub issuer: String,
    /// JWKS document URL (the issuer's signing keys). Required.
    pub jwks_url: String,
    /// Expected `aud` claim. Required — audience validation is mandatory.
    pub audience: String,
    /// Request header carrying the token (lowercased). Default `authorization`.
    pub header: String,
    /// Claim mapped to `Principal.subject`. Default `sub`.
    pub subject_claim: String,
    /// JWKS cache TTL in seconds.
    pub ttl_secs: u64,
    /// The claim mapped to `Principal.roles`; `None` is `roles`.
    pub roles_claim: Option<ClaimName>,
    /// The claim mapped to `Principal.groups`; `None` is `groups`.
    pub groups_claim: Option<ClaimName>,
}

impl OidcConfig {
    /// The default token header (`Authorization: Bearer …`).
    pub(crate) fn default_header() -> String {
        "authorization".to_string()
    }
    /// The default subject claim.
    pub(crate) fn default_subject_claim() -> String {
        "sub".to_string()
    }
}

/// Why a JWKS lookup failed (network/parse). Distinct from a *missing* key, which
/// is `Ok(None)`.
#[derive(Clone, Debug)]
pub(crate) struct JwksError(pub String);

/// Why an OIDC token was rejected. Mapped to a 401 at the HTTP layer, except `KeysBusy` (503);
/// messages are coarse on purpose (no token internals).
#[derive(Debug)]
pub(crate) enum OidcError {
    /// The token isn't a well-formed JWT (or its header won't decode).
    Malformed(String),
    /// The token header carries no `kid`, so no JWK can be selected.
    MissingKid,
    /// No JWK matched the token's `kid` after a fresh (or throttled) fetch.
    UnknownKid,
    /// The JWK's key type/curve isn't a supported RS256/ES256 signer.
    UnsupportedKey(String),
    /// The JWKS could not be fetched/parsed (fail-closed).
    Jwks(String),
    /// Signature / issuer / audience verification failed.
    Verify(String),
    /// `exp` reached, `nbf` not yet valid, `iat` in the future, or the clock is
    /// unavailable while an `exp` is present (SEC-M3).
    Time(String),
    /// The configured subject claim is absent or empty.
    MissingSubject,
    /// A verified token whose `aud` names `restact-delegated` (#1092): delegated tokens are
    /// HS256-only on this host, so an OIDC credential naming that audience is never valid.
    DelegatedAudience,
    /// Too many requests already wait on the fetch in flight: answered `503`, never a fall-through.
    KeysBusy,
}

impl OidcError {
    /// Whether this rejection is the benign "this wasn't an OIDC token" case —
    /// a token with no `kid` or that isn't a JWT at all is most likely an HS256
    /// service token sharing the header, so the OIDC→HS256 fall-through should not
    /// log it as a failure. Genuine OIDC failures (bad signature, wrong audience,
    /// unreachable JWKS, expired) are worth surfacing to operators.
    pub(crate) fn is_benign_fallthrough(&self) -> bool {
        matches!(self, OidcError::MissingKid | OidcError::Malformed(_))
    }
}

impl std::fmt::Display for OidcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OidcError::Malformed(m) => write!(f, "malformed token: {m}"),
            OidcError::MissingKid => write!(f, "token header has no kid"),
            OidcError::UnknownKid => write!(f, "no signing key matches the token kid"),
            OidcError::UnsupportedKey(m) => write!(f, "unsupported signing key: {m}"),
            OidcError::Jwks(m) => write!(f, "jwks unavailable: {m}"),
            OidcError::Verify(m) => write!(f, "verification failed: {m}"),
            OidcError::Time(m) => write!(f, "{m}"),
            OidcError::MissingSubject => write!(f, "token has no usable subject claim"),
            OidcError::DelegatedAudience => write!(f, "delegated tokens are not accepted by this server"),
            OidcError::KeysBusy => write!(f, "too many requests wait for the identity provider's keys"),
        }
    }
}

/// Source of signing keys for the verifier. The blocking HTTPS fetch lives behind
/// this seam so the crypto + claim logic is testable offline.
pub(crate) trait JwksProvider: Send + Sync {
    /// Return the JWK for `kid` (fetching/refreshing as the implementation sees
    /// fit). `now` is Unix seconds for TTL/throttle bookkeeping. `Ok(None)` means
    /// the key is genuinely absent; `Err` means the source itself failed (the
    /// caller fails closed either way).
    fn jwk_for_kid(&self, kid: &str, now: u64) -> Result<Option<Jwk>, JwksError>;

    /// The key for `kid` if it is held now, never fetching: the pre-permit classifier's lookup, so a
    /// slow key endpoint cannot hold an unclassified connection (ADR-0170 D2). A source that holds
    /// no keys itself keeps this default and so never classifies anyone.
    fn cached_jwk_for_kid(&self, _kid: &str, _now: u64) -> Option<Jwk> {
        None
    }

    /// What the caller does next for `kid`, decided without I/O or waiting, so the async chain can wait
    /// for a fetch without holding a blocking thread. A source that answers only by blocking keeps this
    /// default and is asked on the blocking pool.
    fn begin(&self, _kid: &str, _now: u64) -> KeyStep {
        KeyStep::Blocking
    }
}

/// What a caller does next for a key lookup.
pub(crate) enum KeyStep {
    /// The answer, with nothing to wait for.
    Ready(Result<Option<Jwk>, JwksError>),
    /// A fetch is running and the key is not held: wait for it, then ask again.
    Wait(FetchWait),
    /// This caller owns the fetch: run it on the blocking pool, then ask again.
    Fetch(FetchClaim),
    /// A fetch is running, the key is not held and the most callers already wait.
    Busy,
    /// The source answers only by blocking: ask `jwk_for_kid` on the blocking pool.
    Blocking,
}

/// HTTPS-backed JWKS provider with a TTL cache and throttled refetch.
pub(crate) struct HttpJwksProvider {
    shared: Arc<Shared>,
}

/// The provider's state, shared with every claim and waiter.
struct Shared {
    url: String,
    ttl: u64,
    agent: ureq::Agent,
    /// The fetch's overall deadline, and so every waiter's.
    fetch_timeout: Duration,
    cache: Mutex<JwksCache>,
    /// Counts finished fetches; a waiter subscribed while one runs sees the bump.
    done: tokio::sync::watch::Sender<u64>,
}

#[derive(Default)]
struct JwksCache {
    /// `kid` → JWK from the most recent successful fetch.
    keys: HashMap<String, Jwk>,
    /// When `keys` was last populated (Unix secs).
    fetched_at: u64,
    /// When a fetch was last *attempted* (Unix secs) — for refetch throttling.
    last_attempt: u64,
    /// The last attempt's failure, kept until a fetch succeeds, so a throttled caller reports "jwks
    /// unavailable" rather than "no signing key matches" when the source is what is wrong.
    last_error: Option<JwksError>,
    /// A fetch is running.
    fetching: bool,
    /// Which fetch `waiters` and `deadline` belong to, so a waiter of a finished fetch returns no place.
    fetch_id: u64,
    /// Requests waiting on the running fetch.
    waiters: usize,
    /// When the running fetch gives up (and so its waiters do).
    deadline: Option<std::time::Instant>,
}

/// A place among the requests waiting on the fetch in flight; dropping it returns the place.
pub(crate) struct FetchWait {
    shared: Arc<Shared>,
    rx: tokio::sync::watch::Receiver<u64>,
    fetch_id: u64,
    deadline: std::time::Instant,
}

impl FetchWait {
    /// Resolves when the fetch this waiter joined ends.
    pub(crate) async fn changed(&mut self) {
        let _ = self.rx.changed().await;
    }

    /// When the fetch this waiter joined gives up.
    fn deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.deadline)
    }
}

impl Drop for FetchWait {
    fn drop(&mut self) {
        let mut c = self.shared.lock();
        if c.fetch_id == self.fetch_id {
            c.waiters = c.waiters.saturating_sub(1);
        }
    }
}

/// The right to run the fetch. Dropped, run or not, it clears `fetching` and wakes every waiter, so a
/// claim that panics or is never run (runtime shutdown) cannot leave the cache stuck.
pub(crate) struct FetchClaim {
    shared: Arc<Shared>,
    now: u64,
}

impl FetchClaim {
    /// The blocking fetch and cache update; the outcome is for whoever asks next.
    pub(crate) fn run(self) {
        let shared = self.shared.clone();
        let _ = self.run_with("", || shared.fetch());
    }

    /// [`Self::run`] with the fetch injected, answering for `kid` (the inline path and the unit tests).
    fn run_with<F>(self, kid: &str, fetch: F) -> Result<Option<Jwk>, JwksError>
    where
        F: FnOnce() -> Result<JwkSet, JwksError>,
    {
        // Fetch outside the lock (blocking I/O). On error, fail closed: propagate
        // the JwksError (the caller rejects the token) — never serve absent keys.
        let set = match fetch() {
            Ok(set) => set,
            Err(e) => {
                self.shared.lock().last_error = Some(e.clone());
                return Err(e);
            }
        };
        let mut keys = HashMap::new();
        for jwk in set.keys {
            if let Some(id) = jwk.common.key_id.clone() {
                keys.insert(id, jwk);
            }
        }
        let found = keys.get(kid).cloned();
        {
            let mut c = self.shared.lock();
            c.keys = keys;
            c.fetched_at = self.now;
            c.last_error = None;
        }
        Ok(found)
    }
}

impl Drop for FetchClaim {
    fn drop(&mut self) {
        self.shared.lock().fetching = false;
        // After `fetching` clears, so a waiter that subscribed under the lock always sees the bump.
        self.shared.done.send_modify(|n| *n = n.wrapping_add(1));
    }
}

/// The operator-facing text of a failed JWKS request: the URL (the caller redacts
/// its userinfo), then the reason. ureq 3's own messages omit the URL, which
/// operators rely on to see which endpoint failed; the shapes below keep the
/// text ureq 2 produced for a refused connection and a 4xx/5xx status.
fn fetch_error_text(url: &str, e: &ureq::Error) -> String {
    match e {
        ureq::Error::StatusCode(c) => format!("{url}: status code {c}"),
        ureq::Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => {
            format!("{url}: Connection Failed: Connect error: {io}")
        }
        other => format!("{url}: {other}"),
    }
}

impl HttpJwksProvider {
    pub(crate) fn new(url: String, ttl: u64) -> Self {
        Self::build(url, ttl, FETCH_TIMEOUT)
    }

    fn build(url: String, ttl: u64, fetch_timeout: Duration) -> Self {
        // Tight timeouts bound how long a hung/slow JWKS endpoint can occupy a
        // blocking-pool thread (the refetch throttle already caps it to one fetch
        // per MIN_REFETCH_SECS). `timeout_global` is an overall deadline, applied to
        // every read, so a slow-drip response cannot outlast it.
        //
        // F1 item 6: never follow a redirect. `secure_jwks_url` (`boot.rs`)
        // validates only the CONFIGURED url — the first hop — so a followed
        // redirect would fetch keys from a target that check never saw. The
        // JWKS URL is operator-configured and has no legitimate need to
        // redirect; a 3xx is refused outright by the explicit status check
        // in `fetch()` below (fail-closed), never silently followed or
        // accidentally accepted as success.
        let agent: ureq::Agent = crate::ureq_tls::agent_config()
            .max_redirects(0)
            // ureq 3 reads `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` by default; ureq 2 never did.
            .proxy(None)
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_global(Some(fetch_timeout))
            .build()
            .into();
        let (done, _) = tokio::sync::watch::channel(0u64);
        let shared = Shared { url, ttl, agent, fetch_timeout, cache: Mutex::new(JwksCache::default()), done };
        Self { shared: Arc::new(shared) }
    }
}

impl Shared {
    /// Recover the guard even if a prior holder panicked (poisoned): the cache is
    /// best-effort and the panic path is unreachable here, but the lints forbid
    /// `unwrap`, and proceeding fail-closed beats taking down the auth path.
    fn lock(&self) -> std::sync::MutexGuard<'_, JwksCache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Fetch + parse the JWKS, size-capped.
    fn fetch(&self) -> Result<JwkSet, JwksError> {
        // ADR-0100 D10: `ureq`'s `Error` `Display`
        // reproduces the exact request URL, verbatim -- userinfo included
        // when `self.url` carries one (a loopback `http://user:pass@…` is
        // permitted by `secure_jwks_url`). Scrub every occurrence of
        // `self.url`'s own userinfo from the resulting text before it can
        // reach `OidcError::Jwks`'s `Display` (stderr, JSON mode alike).
        let mut resp = self.agent.get(&self.url).call().map_err(|e| {
            JwksError(
                crate::telemetry::redact_url_in(&format!("fetch: {}", fetch_error_text(&self.url, &e)), &self.url)
                    .into_owned(),
            )
        })?;
        // R2-m1: with `.max_redirects(0)` above, ureq returns a 3xx as `Ok`, not
        // `Err` -- only status >= 400 is ever an `Err`. Without this
        // explicit check a 3xx whose body happens to parse as a valid (even
        // empty) key set would be silently accepted as success.
        if resp.status().as_u16() != 200 {
            return Err(JwksError(format!(
                "fetch: unexpected status {} (expected 200; redirects are not followed, so a \
                 3xx here means the configured RESTACT_OIDC_JWKS_URL is not the final address)",
                resp.status().as_u16()
            )));
        }
        let mut body = String::new();
        resp.body_mut()
            .as_reader()
            .take(MAX_JWKS_BYTES)
            .read_to_string(&mut body)
            .map_err(|e| JwksError(crate::telemetry::redact_url_in(&format!("read: {e}"), &self.url).into_owned()))?;
        serde_json::from_str(&body).map_err(|e| {
            // ADR-0100 D10: a `Category::Data` error
            // (e.g. `{"keys":"…"}`) Displays the offending JWKS body content
            // VERBATIM -- a position-only message here, the same S-1 shape as
            // F-2/`secrets.rs`'s `read_map`. `Category::Syntax`/`Category::Eof`
            // never quote input, so those keep serde's own text.
            if e.classify() == serde_json::error::Category::Data {
                JwksError(format!("parse: invalid JWKS shape at line {} column {}", e.line(), e.column()))
            } else {
                JwksError(format!("parse: {e}"))
            }
        })
    }
}

impl HttpJwksProvider {
    /// The cache/throttle/refetch decision with no I/O and no waiting: under one lock so concurrent
    /// callers don't stampede the network. A fresh cached key returns at once; a held key is served
    /// while a fetch runs; only a key not held is worth waiting for one, so a detached refresh never
    /// leaves the identity chain with a throttled miss for a key that is about to land. Otherwise
    /// exactly one caller per MIN_REFETCH window claims the fetch (by stamping `last_attempt`) and
    /// the rest serve what's cached.
    fn step(&self, kid: &str, now: u64) -> KeyStep {
        let mut c = self.shared.lock();
        let fresh = now.saturating_sub(c.fetched_at) < self.shared.ttl;
        if fresh {
            if let Some(j) = c.keys.get(kid) {
                return KeyStep::Ready(Ok(Some(j.clone())));
            }
        }
        if c.fetching {
            // A held key is served as the throttled branch does.
            if let Some(j) = c.keys.get(kid) {
                return KeyStep::Ready(Ok(Some(j.clone())));
            }
            if c.waiters >= MAX_FETCH_WAITERS {
                return KeyStep::Busy;
            }
            c.waiters += 1;
            // Subscribed under the lock, before the fetch can settle.
            return KeyStep::Wait(FetchWait {
                shared: self.shared.clone(),
                rx: self.shared.done.subscribe(),
                fetch_id: c.fetch_id,
                deadline: c.deadline.unwrap_or_else(std::time::Instant::now),
            });
        }
        if now.saturating_sub(c.last_attempt) < MIN_REFETCH_SECS {
            // Throttled: don't hit the network. Serve a cached key if we have
            // one; else repeat the last failure, else the caller sees unknown-kid.
            return KeyStep::Ready(match (c.keys.get(kid), &c.last_error) {
                (Some(j), _) => Ok(Some(j.clone())),
                (None, Some(e)) => Err(e.clone()),
                (None, None) => Ok(None),
            });
        }
        c.last_attempt = now;
        c.fetching = true;
        c.fetch_id += 1;
        c.waiters = 0;
        c.deadline = Some(std::time::Instant::now() + self.shared.fetch_timeout);
        KeyStep::Fetch(FetchClaim { shared: self.shared.clone(), now })
    }

    /// Fetch + parse the JWKS, size-capped.
    fn fetch(&self) -> Result<JwkSet, JwksError> {
        self.shared.fetch()
    }

    /// The blocking lookup with the network fetch injected, so the stateful behavior (TTL freshness,
    /// the MIN_REFETCH throttle, fail-closed on fetch error) is unit-testable without a real
    /// `ureq::Agent`. It fetches inline when it owns the fetch and otherwise answers what is held,
    /// never waiting, so no blocking thread waits on another caller's fetch.
    fn jwk_for_kid_with<F>(&self, kid: &str, now: u64, fetch: F) -> Result<Option<Jwk>, JwksError>
    where
        F: FnOnce() -> Result<JwkSet, JwksError>,
    {
        match self.step(kid, now) {
            KeyStep::Ready(r) => r,
            KeyStep::Fetch(claim) => claim.run_with(kid, fetch),
            KeyStep::Wait(_) | KeyStep::Busy | KeyStep::Blocking => Ok(None),
        }
    }
}

#[cfg(test)]
impl HttpJwksProvider {
    /// Requests now waiting on the fetch in flight.
    pub(crate) fn fetch_waiters(&self) -> usize {
        self.shared.lock().waiters
    }

    /// As `new`, with the fetch timeout (and so every waiter's deadline) set to `timeout`.
    pub(crate) fn with_fetch_timeout(url: String, ttl: u64, timeout: Duration) -> Self {
        Self::build(url, ttl, timeout)
    }
}

impl JwksProvider for HttpJwksProvider {
    fn cached_jwk_for_kid(&self, kid: &str, now: u64) -> Option<Jwk> {
        let c = self.shared.lock();
        (now.saturating_sub(c.fetched_at) < self.shared.ttl).then(|| c.keys.get(kid).cloned()).flatten()
    }

    fn jwk_for_kid(&self, kid: &str, now: u64) -> Result<Option<Jwk>, JwksError> {
        self.jwk_for_kid_with(kid, now, || self.fetch())
    }

    fn begin(&self, kid: &str, now: u64) -> KeyStep {
        self.step(kid, now)
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam (restact#202): how many times THIS thread has built a `DecodingKey` from a JWK.
    /// Whatever code builds the key must bump it, so a test can assert that a repeat verification
    /// with the same `kid` builds no new key. Thread-local so parallel tests do not see each other.
    pub(crate) static DECODING_KEY_BUILDS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A cryptographic OIDC verifier: config + a key source.
pub(crate) struct OidcVerifier {
    subject_claim: String,
    roles: MappedClaim,
    groups: MappedClaim,
    header: String,
    provider: Arc<dyn JwksProvider>,
    /// A detached refresh is running (see [`Self::refresh_detached`]).
    refreshing: Arc<AtomicBool>,
    /// Parsed keys by `kid`, each stored with the exact JWK it was built from. A cached key is
    /// reused only while the provider still returns an identical JWK, so a rotated or replaced
    /// key is never served stale and a removed one is never reached (the provider is asked first).
    keys: Mutex<std::collections::HashMap<String, (Jwk, Arc<DecodingKey>)>>,
    /// One prebuilt `Validation` per supported pinned algorithm (RS256, ES256).
    rs256: Validation,
    es256: Validation,
}

impl OidcVerifier {
    pub(crate) fn new(cfg: &OidcConfig, provider: Arc<dyn JwksProvider>) -> Self {
        Self {
            subject_claim: cfg.subject_claim.clone(),
            roles: MappedClaim::roles(cfg.roles_claim.as_ref()),
            groups: MappedClaim::groups(cfg.groups_claim.as_ref()),
            header: cfg.header.to_ascii_lowercase(),
            provider,
            refreshing: Arc::new(AtomicBool::new(false)),
            keys: Mutex::new(std::collections::HashMap::new()),
            rs256: build_validation(Algorithm::RS256, &cfg.issuer, &cfg.audience),
            es256: build_validation(Algorithm::ES256, &cfg.issuer, &cfg.audience),
        }
    }

    /// The prebuilt validation for a pinned algorithm; `pin_algorithm` yields only these two.
    fn validation_for(&self, alg: Algorithm) -> &Validation {
        if alg == Algorithm::ES256 {
            &self.es256
        } else {
            &self.rs256
        }
    }

    /// The parsed key for `jwk` under `kid`: the cached one when the JWK is unchanged, else a
    /// fresh parse that replaces the entry.
    fn decoding_key(&self, kid: &str, jwk: &Jwk) -> Result<Arc<DecodingKey>, OidcError> {
        if let Ok(g) = self.keys.lock() {
            if let Some((cached, key)) = g.get(kid) {
                if cached == jwk {
                    return Ok(key.clone());
                }
            }
        }
        #[cfg(test)]
        DECODING_KEY_BUILDS.with(|c| c.set(c.get() + 1));
        let key = Arc::new(DecodingKey::from_jwk(jwk).map_err(|e| OidcError::UnsupportedKey(e.to_string()))?);
        if let Ok(mut g) = self.keys.lock() {
            g.insert(kid.to_string(), (jwk.clone(), key.clone()));
        }
        Ok(key)
    }

    /// Build the live (HTTPS-backed) verifier from config.
    pub(crate) fn from_config(cfg: &OidcConfig) -> Self {
        let provider = Arc::new(HttpJwksProvider::new(cfg.jwks_url.clone(), cfg.ttl_secs));
        Self::new(cfg, provider)
    }

    /// The lowercased request header this verifier reads its token from.
    pub(crate) fn header_name(&self) -> &str {
        &self.header
    }

    /// Extract the bearer token from the configured header, stripping an optional
    /// `Bearer ` prefix. `None` if the header is absent/empty → the caller falls
    /// through to the HS256 path (so non-OIDC service tokens still authenticate).
    pub(crate) fn extract_bearer(&self, headers: &HeaderMap) -> Option<String> {
        let raw = headers.get(self.header.as_str()).and_then(|v| v.to_str().ok())?.trim();
        if raw.is_empty() {
            return None;
        }
        // Strip an optional `Bearer ` scheme. RFC 6750 / RFC 7235: the scheme is
        // case-insensitive and may be followed by ≥1 spaces/tabs. A value with no
        // recognized scheme is taken as a raw token (a proxy-forwarded custom
        // header carries the bare JWT) — except a lone `Bearer` word with no token,
        // which is degenerate and yields None (falls through).
        let tok = match raw.split_once(char::is_whitespace) {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("bearer") => rest.trim(),
            _ if raw.eq_ignore_ascii_case("bearer") => "",
            _ => raw,
        };
        if tok.is_empty() {
            None
        } else {
            Some(tok.to_string())
        }
    }

    /// Verify a token to a `Principal`, blocking on a fetch this call owns. `now` is Unix seconds (0 ⇒
    /// clock unavailable, fail-closed). Synchronous, so callers run it off the reactor; the request
    /// path uses [`Self::verify_async`].
    #[cfg(test)]
    pub(crate) fn verify(&self, token: &str, now: u64) -> Result<Principal, OidcError> {
        self.verify_with(token, now, false)
    }

    /// [`Self::verify`] for the request path. A key the host does not hold while a fetch runs is
    /// awaited on the async side, so no blocking thread waits and a request that goes away stops waiting
    /// (the fetch itself runs detached and fills the cache regardless). The outer `Err` is a failed
    /// blocking task.
    pub(crate) async fn verify_async(
        self: Arc<Self>,
        token: String,
        now: u64,
    ) -> Result<Result<Principal, OidcError>, tokio::task::JoinError> {
        let header = match decode_header(&token) {
            Ok(h) => h,
            Err(e) => return Ok(Err(OidcError::Malformed(e.to_string()))),
        };
        let Some(kid) = header.kid else { return Ok(Err(OidcError::MissingKid)) };
        let found = match self.resolve_key(&kid, now).await? {
            Ok(found) => found,
            Err(e) => return Ok(Err(e)),
        };
        // A key the source no longer carries needs no CPU work: answered here, not on a pool thread.
        if found.is_none() {
            self.forget_key(&kid);
            return Ok(Err(OidcError::UnknownKid));
        }
        // Signature and claims are microseconds of CPU, kept off the reactor.
        tokio::task::spawn_blocking(move || self.verify_with_jwk(&token, &kid, found, now, true)).await
    }

    /// The key for `kid`, waiting at most once for a fetch that is running.
    async fn resolve_key(&self, kid: &str, now: u64) -> Result<Result<Option<Jwk>, OidcError>, tokio::task::JoinError> {
        let mut waited = false;
        loop {
            match self.provider.begin(kid, now) {
                KeyStep::Ready(r) => return Ok(r.map_err(|e| OidcError::Jwks(e.0))),
                KeyStep::Blocking => {
                    let (provider, kid) = (self.provider.clone(), kid.to_string());
                    let r = tokio::task::spawn_blocking(move || provider.jwk_for_kid(&kid, now)).await?;
                    return Ok(r.map_err(|e| OidcError::Jwks(e.0)));
                }
                // Detached: the fetch fills the cache whether or not this request outlives it.
                KeyStep::Fetch(claim) => drop(tokio::task::spawn_blocking(move || claim.run())),
                KeyStep::Wait(mut w) => {
                    if waited {
                        return Ok(Ok(None));
                    }
                    waited = true;
                    // Ending at the fetch's own deadline leaves the held keys to decide.
                    let _ = tokio::time::timeout_at(w.deadline(), w.changed()).await;
                }
                KeyStep::Busy => return Ok(if waited { Ok(None) } else { Err(OidcError::KeysBusy) }),
            }
        }
    }

    /// Ask the key source for `token`'s `kid` on a blocking-pool task nobody awaits, so a cold, stale
    /// or rotated cache heals without the caller waiting. One refresh runs at a time and the source's
    /// own throttle bounds the fetches (ADR-0170 D2). Dropping the handle does not cancel the task.
    pub(crate) fn refresh_detached(&self, token: &str, now: u64) {
        let Some(kid) = decode_header(token).ok().and_then(|h| h.kid) else { return };
        match self.provider.begin(&kid, now) {
            // The blocking thread only fetches; a caller already waiting on another's fetch needs nothing.
            KeyStep::Fetch(claim) => {
                drop(tokio::task::spawn_blocking(move || claim.run()));
                return;
            }
            KeyStep::Blocking => {}
            KeyStep::Ready(_) | KeyStep::Wait(_) | KeyStep::Busy => return,
        }
        if self.refreshing.swap(true, Ordering::AcqRel) {
            return;
        }
        let (provider, flag) = (self.provider.clone(), self.refreshing.clone());
        drop(tokio::task::spawn_blocking(move || {
            // Cleared however the lookup ends, a panic included, or no refresh would ever start again.
            struct Done(Arc<AtomicBool>);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _done = Done(flag);
            // The outcome is the chain's to report; a failure is recorded by the source.
            let _ = provider.jwk_for_kid(&kid, now);
        }));
    }

    /// [`Self::verify`] against the keys held now, never fetching (see `cached_jwk_for_kid`).
    pub(crate) fn verify_cached(&self, token: &str, now: u64) -> Result<Principal, OidcError> {
        self.verify_with(token, now, true)
    }

    fn verify_with(&self, token: &str, now: u64, cached_only: bool) -> Result<Principal, OidcError> {
        let header = decode_header(token).map_err(|e| OidcError::Malformed(e.to_string()))?;
        let kid = header.kid.ok_or(OidcError::MissingKid)?;
        let found = if cached_only {
            self.provider.cached_jwk_for_kid(&kid, now)
        } else {
            self.provider.jwk_for_kid(&kid, now).map_err(|e| OidcError::Jwks(e.0))?
        };
        self.verify_with_jwk(token, &kid, found, now, !cached_only)
    }

    /// The JWKS no longer carries this kid: drop its parsed key rather than hold it.
    fn forget_key(&self, kid: &str) {
        if let Ok(mut g) = self.keys.lock() {
            g.remove(kid);
        }
    }

    /// Signature and claims against the key the source returned. `live` is false for the classifier's
    /// cached lookup, which sees each token first: it leaves the parsed keys alone and logs no claim.
    fn verify_with_jwk(
        &self,
        token: &str,
        kid: &str,
        found: Option<Jwk>,
        now: u64,
        live: bool,
    ) -> Result<Principal, OidcError> {
        let jwk = found.ok_or_else(|| {
            if live {
                self.forget_key(kid);
            }
            OidcError::UnknownKid
        })?;

        // Pin the algorithm from the KEY, never the token header.
        let alg = pin_algorithm(&jwk)?;
        let key = self.decoding_key(kid, &jwk)?;

        let data = decode::<serde_json::Value>(token, &key, self.validation_for(alg))
            .map_err(|e| OidcError::Verify(e.to_string()))?;
        let claims = data.claims;

        verify_time(&claims, now)?;
        // #1092: refuse a delegated audience unconditionally (after signature/aud verification, so
        // only a token the issuer really signed is classified). Never a benign fall-through.
        if crate::auth::aud_names_delegated(&claims) {
            return Err(OidcError::DelegatedAudience);
        }
        let principal = self.principal_from_claims(&claims)?;
        if live {
            self.roles.report(&claims, now);
            self.groups.report(&claims, now);
        }
        Ok(principal)
    }

    /// Map the verified claims to a `Principal`: the configured subject claim →
    /// subject (rejecting an absent/empty one), `scope` (space-split), the named
    /// roles and groups claims (lists of strings), and the scalar claims. Split out
    /// from `verify` so the claim→principal mapping is unit-testable without
    /// minting a signed token.
    fn principal_from_claims(&self, claims: &serde_json::Value) -> Result<Principal, OidcError> {
        let subject = claims
            .get(&self.subject_claim)
            .and_then(scalar_string)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or(OidcError::MissingSubject)?;
        let scopes = claims
            .get("scope")
            .and_then(|v| v.as_str())
            .map(|s| s.split_whitespace().map(String::from).collect())
            .unwrap_or_default();
        let roles = self.roles.values(claims);
        let groups = self.groups.values(claims);
        let extra = crate::auth::scalar_claims_from_value(claims);
        // OIDC-verified principals are always ordinary (never a sub-token — that
        // credential type is HS256-only, ADR-0092 D2).
        Ok(Principal {
            subject: Some(subject),
            scopes,
            roles,
            groups,
            claims: extra,
            sub_scope: None,
            seeding: Default::default(),
        })
    }
}

/// The fixed validation for one pinned algorithm. We validate exp/nbf ourselves (deterministic
/// `now` + SEC-M3) and require exp/iss/aud to be *present*, so a token omitting them is rejected.
fn build_validation(alg: Algorithm, issuer: &str, audience: &str) -> Validation {
    let mut validation = Validation::new(alg);
    validation.algorithms = vec![alg]; // header.alg must equal the pinned alg
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    validation.validate_exp = false;
    validation.validate_nbf = false;
    validation.required_spec_claims = ["exp", "iss", "aud"].iter().map(|s| s.to_string()).collect::<HashSet<String>>();
    validation
}

/// Pin the verification algorithm from the JWK's key material (and cross-check an
/// explicit `alg` if the JWK carries one). Only RS256 (RSA) and ES256 (EC P-256)
/// are supported; anything else is rejected.
fn pin_algorithm(jwk: &Jwk) -> Result<Algorithm, OidcError> {
    match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => {
            if let Some(ka) = jwk.common.key_algorithm {
                if ka != KeyAlgorithm::RS256 {
                    return Err(OidcError::UnsupportedKey(format!("RSA key declares alg {ka:?}")));
                }
            }
            Ok(Algorithm::RS256)
        }
        AlgorithmParameters::EllipticCurve(ec) => {
            if ec.curve != EllipticCurve::P256 {
                return Err(OidcError::UnsupportedKey(format!("EC curve {:?}", ec.curve)));
            }
            if let Some(ka) = jwk.common.key_algorithm {
                if ka != KeyAlgorithm::ES256 {
                    return Err(OidcError::UnsupportedKey(format!("EC key declares alg {ka:?}")));
                }
            }
            Ok(Algorithm::ES256)
        }
        // ADR-0100 D10: `AlgorithmParameters`'s other
        // variants (`OctetKey`/`OctetKeyPair`/`Other`) carry raw key material
        // (`k`, oct or numeric) in their own `Debug` — never Debug-dump `other`
        // itself. Name only the variant KIND; no key bytes ever reach the log.
        AlgorithmParameters::OctetKey(_) => {
            Err(OidcError::UnsupportedKey("unsupported key type: oct (symmetric), no key material logged".to_string()))
        }
        AlgorithmParameters::OctetKeyPair(_) => {
            Err(OidcError::UnsupportedKey("unsupported key type: OKP, no key material logged".to_string()))
        }
        AlgorithmParameters::Other(_) => {
            Err(OidcError::UnsupportedKey("unsupported key type: unrecognized, no key material logged".to_string()))
        }
        // `AlgorithmParameters` is `#[non_exhaustive]` upstream; a future
        // added variant falls here. Same rule: name the kind, never `{:?}`.
        _ => Err(OidcError::UnsupportedKey("unsupported key type: unrecognized, no key material logged".to_string())),
    }
}

/// Validate `exp`/`nbf`/`iat` against `now`. `exp` is required (enforced by
/// `required_spec_claims`), so a zero clock always fails closed (SEC-M3).
fn verify_time(claims: &serde_json::Value, now: u64) -> Result<(), OidcError> {
    let exp = claims.get("exp").and_then(|v| v.as_u64()).ok_or_else(|| OidcError::Time("token missing exp".into()))?;
    if now == 0 {
        return Err(OidcError::Time("clock unavailable; cannot verify token freshness".into()));
    }
    if now >= exp {
        return Err(OidcError::Time("token expired".into()));
    }
    if let Some(nbf) = claims.get("nbf").and_then(|v| v.as_u64()) {
        if now + LEEWAY_SECS < nbf {
            return Err(OidcError::Time("token not yet valid (nbf)".into()));
        }
    }
    if let Some(iat) = claims.get("iat").and_then(|v| v.as_u64()) {
        if iat > now + LEEWAY_SECS {
            return Err(OidcError::Time("token issued in the future (iat)".into()));
        }
    }
    Ok(())
}

/// A JSON scalar (string/number) rendered as a string, for the subject claim.
fn scalar_string(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) struct StaticJwksProvider {
    keys: HashMap<String, Jwk>,
}

#[cfg(test)]
impl StaticJwksProvider {
    pub(crate) fn from_jwks_json(s: &str) -> Self {
        let set: JwkSet = serde_json::from_str(s).expect("valid test JWKS");
        let mut keys = HashMap::new();
        for jwk in set.keys {
            if let Some(id) = jwk.common.key_id.clone() {
                keys.insert(id, jwk);
            }
        }
        Self { keys }
    }
}

#[cfg(test)]
impl JwksProvider for StaticJwksProvider {
    fn jwk_for_kid(&self, kid: &str, _now: u64) -> Result<Option<Jwk>, JwksError> {
        Ok(self.keys.get(kid).cloned())
    }

    fn cached_jwk_for_kid(&self, kid: &str, _now: u64) -> Option<Jwk> {
        self.keys.get(kid).cloned()
    }
}

/// Deterministic OIDC test fixtures, shared by these unit tests and the HTTP
/// integration tests (`http_tests.rs`). Generated offline with Node + Web Crypto
/// (`crypto.generateKeyPairSync` for RSA-2048 / EC P-256, public keys exported as
/// JWKs, tokens hand-signed). Each token carries:
///   sub=alice@example.com iss=https://issuer.test/ aud=restact-test
///   exp=2000000000 (year 2033) nbf=1000000000 iat=1000000000
///   scope="read write" roles=[editor,admin] dept=eng level=7 active=true
#[cfg(test)]
pub(crate) const TEST_JWKS: &str = r#"{"keys":[{"kty":"RSA","n":"oyAaPqcA4XGJwgANX-1d-3l7FVqb7Qiq9Lql4U__I5yJpnMIklxVuK8SWdk9I7NIjHQGJiMB96Rn4yjCOkOxKUYKtvg_VPwXERPYogJF9Qjspa91Da-9cR2G9vYUTTh8kscGardB1egcZK4FYNDBgWxGPtKyFmGp3LoBwiHtPchd5ukqQ8YYwf0ItVXaYn0yK1KlF-Yg69LD6FA_5nBiI1MWKvyQ88KAzxkE1dSKl8D0vYbr5OMNoX15AE0fE_lR9K-Rpd8OkscCPK5xeVFymyy17dtCc4jFjl1N8t2dpSvAq2D67T5dm763Xfg0gCinzvIyqP5g6tNwNT_ZihjIJw","e":"AQAB","kid":"test-rsa-1","alg":"RS256","use":"sig"},{"kty":"EC","x":"EkNauvyk-ISdBphaEtnKcFPlEtjdvMZ95roQh4QbPjo","y":"bJ3dMNw1sBpWA5xcEitNr9IVo8SXfJtelgZNfQaU12Y","crv":"P-256","kid":"test-ec-1","alg":"ES256","use":"sig"}]}"#;
#[cfg(test)]
pub(crate) const TEST_RS256_TOKEN: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3QtcnNhLTEifQ.eyJzdWIiOiJhbGljZUBleGFtcGxlLmNvbSIsImlzcyI6Imh0dHBzOi8vaXNzdWVyLnRlc3QvIiwiYXVkIjoicmVzdGFjdC10ZXN0IiwiZXhwIjoyMDAwMDAwMDAwLCJuYmYiOjEwMDAwMDAwMDAsImlhdCI6MTAwMDAwMDAwMCwic2NvcGUiOiJyZWFkIHdyaXRlIiwicm9sZXMiOlsiZWRpdG9yIiwiYWRtaW4iXSwiZGVwdCI6ImVuZyIsImxldmVsIjo3LCJhY3RpdmUiOnRydWV9.iesUAeORt0uxHmrf_9x8XLkyoKw-ypwZ35Fs44XCnZWnF0zSYLnvId_5O7i63EDRGAdHEiB2mOZvrqlPoW3b3rdlW76n5-nI9VPH4FakeiRxzywZkWvtxmwrOjuEmupJO6yWUfZt48WMMeflPXuwSoywy7RC8lvhUSSJGxPUfwN4hQ7-nljmJ7t5-96ILehl9LAKy6JcELu5XOQmoMoJfpQ6cVTNLfalfY58JRmIfcEzEm5Px5E4PNkmlGIytk5yIzMBvSg_IYT_KFxuA8rs2ben658ZkcUo4PXHlan9E-R6Ft4cIfDQeu67rsFIvilVRtG_oetkyTm2SENXr4fe7w";
#[cfg(test)]
pub(crate) const TEST_ES256_TOKEN: &str = "eyJhbGciOiJFUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InRlc3QtZWMtMSJ9.eyJzdWIiOiJhbGljZUBleGFtcGxlLmNvbSIsImlzcyI6Imh0dHBzOi8vaXNzdWVyLnRlc3QvIiwiYXVkIjoicmVzdGFjdC10ZXN0IiwiZXhwIjoyMDAwMDAwMDAwLCJuYmYiOjEwMDAwMDAwMDAsImlhdCI6MTAwMDAwMDAwMCwic2NvcGUiOiJyZWFkIHdyaXRlIiwicm9sZXMiOlsiZWRpdG9yIiwiYWRtaW4iXSwiZGVwdCI6ImVuZyIsImxldmVsIjo3LCJhY3RpdmUiOnRydWV9.hk_-kW1lAIzv6GsOpbX8_OPC7VIRo9AcXDiZwNzqdjyiVkr5vaoPdvylQyUrarA5HknuV1c4f7_vafqZ36ooBw";
/// A `now` inside the fixtures' [nbf, exp) window.
#[cfg(test)]
pub(crate) const TEST_NOW: u64 = 1_500_000_000;

#[cfg(test)]
mod claim_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::test_support::TlsListener;

    // Re-export the shared fixtures under the names these tests use.
    const JWKS: &str = TEST_JWKS;
    const RS256_TOKEN: &str = TEST_RS256_TOKEN;
    const ES256_TOKEN: &str = TEST_ES256_TOKEN;
    const NOW: u64 = TEST_NOW;

    fn cfg() -> OidcConfig {
        OidcConfig {
            issuer: "https://issuer.test/".into(),
            jwks_url: "https://issuer.test/jwks".into(),
            audience: "restact-test".into(),
            header: OidcConfig::default_header(),
            subject_claim: OidcConfig::default_subject_claim(),
            ttl_secs: DEFAULT_JWKS_TTL_SECS,
            roles_claim: None,
            groups_claim: None,
        }
    }

    fn verifier() -> OidcVerifier {
        OidcVerifier::new(&cfg(), Arc::new(StaticJwksProvider::from_jwks_json(JWKS)))
    }

    /// `custom_subject_claim_remaps_and_numeric_subject_stringifies`: Remapping the subject to a present claim succeeds (only the *absent*
    /// case was covered elsewhere); a numeric claim is stringified.
    #[test]
    fn rs256_and_es256_verification_and_claims_mapping() {
        let v = verifier();
        let p = v.verify(RS256_TOKEN, NOW).expect("valid RS256");
        assert_eq!(p.subject.as_deref(), Some("alice@example.com"));
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        assert_eq!(p.claims.get("level").map(String::as_str), Some("7"));
        assert_eq!(p.claims.get("active").map(String::as_str), Some("true"));

        let p_ec = v.verify(ES256_TOKEN, NOW).expect("valid ES256");
        // The claim→principal mapping, exercised directly (no signed token needed)
        // — guards the `groups` extraction the signed fixtures don't carry.
        assert_eq!(p_ec.subject.as_deref(), Some("alice@example.com"));

        // Direct claim→principal mapping including groups and minimal claims.
        let claims = serde_json::json!({
            "sub": "alice@example.com",
            "scope": "read write",
            "roles": ["editor", "admin"],
            "groups": ["platform", "oncall"],
            "dept": "eng"
        });
        let p = v.principal_from_claims(&claims).expect("principal");
        assert_eq!(p.subject.as_deref(), Some("alice@example.com"));
        assert_eq!(p.scopes, vec!["read".to_string(), "write".to_string()]);
        assert_eq!(p.roles, vec!["editor".to_string(), "admin".to_string()]);
        assert_eq!(p.groups, vec!["platform".to_string(), "oncall".to_string()]);
        // absent roles/groups → empty (not an error).
        assert_eq!(p.claims.get("dept").map(String::as_str), Some("eng"));
        let p2 = v.principal_from_claims(&serde_json::json!({"sub": "bob"})).expect("minimal principal");
        assert!(p2.roles.is_empty() && p2.groups.is_empty() && p2.scopes.is_empty());

        // Custom subject claim remapping (string and numeric stringification).
        for (claim, want) in [("dept", "eng"), ("level", "7")] {
            let mut c = cfg();
            c.subject_claim = claim.into();
            let v_custom = OidcVerifier::new(&c, Arc::new(StaticJwksProvider::from_jwks_json(JWKS)));
            assert_eq!(
                v_custom.verify(RS256_TOKEN, NOW).unwrap().subject.as_deref(),
                Some(want),
                "subject_claim={claim}"
            );
        }
    }

    /// `expired_token_rejected`: now past exp (2000000000).
    ///
    /// `zero_clock_fails_closed`: an exp-bearing token must not validate with now == 0.
    ///
    /// `not_yet_valid_rejected`: now before nbf (1000000000), beyond the leeway.
    #[test]
    fn verification_rejections_and_error_classification() {
        let v = verifier();
        assert!(v.verify(RS256_TOKEN, 2_000_000_001).is_err(), "expired");
        assert!(matches!(v.verify(RS256_TOKEN, 0), Err(OidcError::Time(_))), "zero clock");
        assert!(v.verify(RS256_TOKEN, 1_000_000_000 - LEEWAY_SECS - 1).is_err(), "not yet valid");

        // Wrong audience & wrong issuer.
        let mut bad_aud = cfg();
        bad_aud.audience = "someone-else".into();
        let v_aud = OidcVerifier::new(&bad_aud, Arc::new(StaticJwksProvider::from_jwks_json(JWKS)));
        assert!(matches!(v_aud.verify(RS256_TOKEN, NOW), Err(OidcError::Verify(_))), "wrong aud");

        let mut bad_iss = cfg();
        bad_iss.issuer = "https://evil.test/".into();
        let v_iss = OidcVerifier::new(&bad_iss, Arc::new(StaticJwksProvider::from_jwks_json(JWKS)));
        assert!(matches!(v_iss.verify(RS256_TOKEN, NOW), Err(OidcError::Verify(_))), "wrong iss");

        // Unknown kid.
        let v_empty = OidcVerifier::new(&cfg(), Arc::new(StaticJwksProvider::from_jwks_json(r#"{"keys":[]}"#)));
        assert!(matches!(v_empty.verify(RS256_TOKEN, NOW), Err(OidcError::UnknownKid)), "unknown kid");

        // Tampered signature, on a verifier whose key cache is cold: the refusal must come from the first
        // signature check, not from a key a previous verification already built (the warm-cache refusal is
        // pinned with the key cache cases).
        let mut tampered = RS256_TOKEN.to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'a' { 'b' } else { 'a' });
        assert!(matches!(verifier().verify(&tampered, NOW), Err(OidcError::Verify(_))), "tampered sig, cold key cache");

        // Alg-confusion token without kid -> MissingKid.
        let h =
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, r#"{"alg":"HS256","typ":"JWT"}"#);
        // A token whose header omits kid can't select a JWK → MissingKid (this
        // is also the shape an HS256 service token takes, so it falls through to
        // the HS256 path at the call site).
        let p = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            r#"{"sub":"attacker","exp":2000000000,"iss":"https://issuer.test/","aud":"restact-test"}"#,
        );
        assert!(matches!(v.verify(&format!("{h}.{p}."), NOW), Err(OidcError::MissingKid)), "missing kid");

        // Malformed token.
        assert!(matches!(v.verify("not-a-jwt", NOW), Err(OidcError::Malformed(_))), "malformed");

        // Missing subject claim.
        let mut missing_sub = cfg();
        missing_sub.subject_claim = "preferred_username".into();
        let v_sub = OidcVerifier::new(&missing_sub, Arc::new(StaticJwksProvider::from_jwks_json(JWKS)));
        assert!(matches!(v_sub.verify(RS256_TOKEN, NOW), Err(OidcError::MissingSubject)), "missing subject");

        // JWKS provider failure maps to OidcError::Jwks.
        // End-to-end: a provider that fails to supply keys → verify() returns
        // OidcError::Jwks (fail-closed), NOT UnknownKid or a success.
        struct ErrProvider;
        impl JwksProvider for ErrProvider {
            fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<Jwk>, JwksError> {
                Err(JwksError("issuer unreachable".into()))
            }
        }
        let v_err = OidcVerifier::new(&cfg(), Arc::new(ErrProvider));
        assert!(matches!(v_err.verify(RS256_TOKEN, NOW), Err(OidcError::Jwks(_))), "jwks error");

        // is_benign_fallthrough classification.
        // Benign = "wasn't an OIDC token" (likely an HS256 service token) → not
        // logged as a failure on fall-through. Everything else is a real decline.
        assert!(OidcError::MissingKid.is_benign_fallthrough());
        assert!(OidcError::Malformed("x".into()).is_benign_fallthrough());
        assert!(!OidcError::UnknownKid.is_benign_fallthrough());
        assert!(!OidcError::Jwks("down".into()).is_benign_fallthrough());
        assert!(!OidcError::Verify("bad sig".into()).is_benign_fallthrough());
        assert!(!OidcError::Time("expired".into()).is_benign_fallthrough());
        assert!(!OidcError::MissingSubject.is_benign_fallthrough());
        assert!(!OidcError::UnsupportedKey("ed25519".into()).is_benign_fallthrough());
    }

    #[test]
    fn extract_bearer_strips_prefix_and_reads_custom_header() {
        let v = verifier();
        let mut h = HeaderMap::new();
        h.insert(axum::http::header::AUTHORIZATION, "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(v.extract_bearer(&h).as_deref(), Some("abc.def.ghi"));

        // RFC 6750: the scheme is case-insensitive and may be followed by ≥1
        // spaces/tabs; all of these must strip to the bare token.
        for raw in [
            "bearer abc.def.ghi",
            "BEARER abc.def.ghi",
            "BeArEr abc.def.ghi",
            "Bearer    abc.def.ghi",
            "Bearer\tabc.def.ghi",
        ] {
            let mut m = HeaderMap::new();
            m.insert(axum::http::header::AUTHORIZATION, raw.parse().unwrap());
            assert_eq!(v.extract_bearer(&m).as_deref(), Some("abc.def.ghi"), "header {raw:?}");
        }

        // Empty / absent / scheme-only → None (fall through to HS256).
        assert!(v.extract_bearer(&HeaderMap::new()).is_none());
        for raw in ["   ", "Bearer ", "bearer   "] {
            let mut m = HeaderMap::new();
            m.insert(axum::http::header::AUTHORIZATION, raw.parse().unwrap());
            assert!(v.extract_bearer(&m).is_none(), "header {raw:?} should be None");
        }

        // Custom header, raw token (no Bearer prefix).
        let mut c = cfg();
        c.header = "x-id-token".into();
        let v2 = OidcVerifier::new(&c, Arc::new(StaticJwksProvider::from_jwks_json(JWKS)));
        let mut hc = HeaderMap::new();
        hc.insert("x-id-token", "raw.jwt.token".parse().unwrap());
        assert_eq!(v2.extract_bearer(&hc).as_deref(), Some("raw.jwt.token"));
    }

    // ---- verify_time: deterministic time logic, no crypto -------------------

    fn timed(claims: serde_json::Value, now: u64) -> Result<(), OidcError> {
        verify_time(&claims, now)
    }

    /// `verify_time_accepts_within_window`: exp only (nbf/iat optional).
    ///
    /// `verify_time_missing_exp_is_rejected`: exp is required by the verifier; verify_time also rejects its absence
    /// (defense in depth) rather than treating the token as non-expiring.
    ///
    /// `verify_time_zero_clock_fails_closed`: an exp-bearing token must not validate with the clock unavailable.
    #[test]
    fn verify_time_window_clock_zero_and_leeway() {
        assert!(timed(serde_json::json!({"exp": 2000, "nbf": 1000, "iat": 1000}), 1500).is_ok(), "within window");
        assert!(timed(serde_json::json!({"exp": 2000}), 1500).is_ok(), "exp only");
        // Within leeway, nbf/iat skew is tolerated.
        assert!(timed(serde_json::json!({"exp": 9999, "nbf": 5000, "iat": 5000}), 5000 - 1).is_ok(), "within leeway");

        for (label, claims, now) in [
            ("missing exp", serde_json::json!({"nbf": 1000}), 1500),
            ("zero clock", serde_json::json!({"exp": 2000}), 0),
            ("now == exp", serde_json::json!({"exp": 1000}), 1000),
            ("nbf beyond leeway", serde_json::json!({"exp": 9999, "nbf": 5000}), 5000 - LEEWAY_SECS - 1),
            ("iat beyond leeway", serde_json::json!({"exp": 9999, "iat": 5000}), 5000 - LEEWAY_SECS - 1),
        ] {
            assert!(matches!(timed(claims, now), Err(OidcError::Time(_))), "case: {label}");
        }
    }

    // ---- HttpJwksProvider cache / throttle / fail-closed (injected fetch) ---

    fn test_jwkset() -> JwkSet {
        serde_json::from_str(JWKS).expect("test JWKS")
    }

    #[test]
    fn http_provider_cache_throttle_ttl_and_failure() {
        // Throttles refetch within window.
        {
            let p = HttpJwksProvider::new("https://issuer.test/jwks".into(), DEFAULT_JWKS_TTL_SECS);
            let calls = std::cell::Cell::new(0u32);
            let fetch = || {
                calls.set(calls.get() + 1);
                Ok(test_jwkset())
            };
            // First miss fetches and finds the key.
            assert!(p.jwk_for_kid_with("test-rsa-1", 1_000, fetch).unwrap().is_some());
            assert_eq!(calls.get(), 1);
            // A bogus kid 1s later is within MIN_REFETCH → throttled, no fetch, None.
            assert!(p.jwk_for_kid_with("bogus", 1_001, fetch).unwrap().is_none());
            assert_eq!(calls.get(), 1, "must not refetch within the throttle window");
            // After MIN_REFETCH_SECS an unknown kid may refetch (still absent → None).
            assert!(p.jwk_for_kid_with("bogus", 1_000 + MIN_REFETCH_SECS, fetch).unwrap().is_none());
            assert_eq!(calls.get(), 2);
        }

        // Serves fresh cache without refetch.
        {
            let p = HttpJwksProvider::new("https://issuer.test/jwks".into(), DEFAULT_JWKS_TTL_SECS);
            let calls = std::cell::Cell::new(0u32);
            let fetch = || {
                calls.set(calls.get() + 1);
                Ok(test_jwkset())
            };
            assert!(p.jwk_for_kid_with("test-rsa-1", 1_000, fetch).unwrap().is_some());
            // A known kid within TTL is served from cache — no second fetch.
            assert!(p.jwk_for_kid_with("test-rsa-1", 2_000, fetch).unwrap().is_some());
            assert_eq!(calls.get(), 1);
        }

        // Refetches after TTL expiry.
        {
            let ttl = 100;
            let p = HttpJwksProvider::new("https://issuer.test/jwks".into(), ttl);
            let calls = std::cell::Cell::new(0u32);
            let fetch = || {
                calls.set(calls.get() + 1);
                Ok(test_jwkset())
            };
            assert!(p.jwk_for_kid_with("test-rsa-1", 1_000, fetch).unwrap().is_some());
            // Past TTL (and past the refetch throttle) → refetch even for a known kid.
            let later = 1_000 + ttl + MIN_REFETCH_SECS;
            assert!(p.jwk_for_kid_with("test-rsa-1", later, fetch).unwrap().is_some());
            assert_eq!(calls.get(), 2);
        }

        // Fetch failure fails closed.
        {
            // A fetch error propagates as JwksError (the caller rejects the token) —
            // it is never swallowed into Ok(None)/an accept path.
            let p = HttpJwksProvider::new("https://issuer.test/jwks".into(), DEFAULT_JWKS_TTL_SECS);
            let res = p.jwk_for_kid_with("test-rsa-1", 1_000, || Err(JwksError("boom".into())));
            assert!(matches!(res, Err(JwksError(_))));
        }
    }

    /// `http_provider_blocking_lookup_never_waits_on_another_claim`: Another caller's claim is held unrun: the blocking lookup answers what it holds at once rather
    /// than waiting, so no pool thread ever waits on a fetch.
    ///
    /// `http_provider_a_stale_waiter_does_not_return_a_newer_fetchs_place`: A waiter of a finished fetch returns no place of the fetch that replaced it.
    #[test]
    fn http_provider_concurrency_claim_blocking_and_stale_waiter() {
        // Blocking lookup never waits on another claim.
        {
            let p = Arc::new(HttpJwksProvider::new("http://unused.invalid/jwks".into(), DEFAULT_JWKS_TTL_SECS));
            let claim = match p.begin("held-by-claim", 1_000) {
                KeyStep::Fetch(c) => c,
                _ => panic!("a cold cache hands the first caller the fetch"),
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let q = p.clone();
            std::thread::spawn(move || {
                let _ = tx.send(q.jwk_for_kid("other", 1_001).map(|k| k.is_some()));
            });
            let got =
                rx.recv_timeout(Duration::from_secs(2)).expect("the blocking lookup waited on another caller's fetch");
            assert!(matches!(got, Ok(false)), "nothing is held, so the answer is a miss");
            drop(claim);
        }

        // A stale waiter of a finished fetch returns no place of the fetch that replaced it.
        {
            let p = HttpJwksProvider::new("http://unused.invalid/jwks".into(), DEFAULT_JWKS_TTL_SECS);
            let claim1 = match p.begin("k", 1_000) {
                KeyStep::Fetch(c) => c,
                _ => panic!("a cold cache hands the first caller the fetch"),
            };
            let w1 = match p.begin("k", 1_000) {
                KeyStep::Wait(w) => w,
                _ => panic!("a second caller waits on the fetch in flight"),
            };
            drop(claim1);
            let claim2 = match p.begin("k", 1_000 + MIN_REFETCH_SECS) {
                KeyStep::Fetch(c) => c,
                _ => panic!("the throttle window reopened, so the next caller owns a new fetch"),
            };
            let _w2 = match p.begin("k", 1_000 + MIN_REFETCH_SECS) {
                KeyStep::Wait(w) => w,
                _ => panic!("a caller waits on the new fetch"),
            };
            drop(w1);
            assert_eq!(p.fetch_waiters(), 1, "the old fetch's waiter returned the new fetch's place");
            drop(claim2);
        }
    }

    /// A claim dropped unrun or a fetch that panics clears `fetching` and wakes subscribed waiters.
    ///
    /// `http_provider_a_claim_dropped_unrun_wakes_its_waiters`: A claim dropped without running clears `fetching` and wakes a subscribed waiter.
    ///
    /// `http_provider_a_panicking_fetch_wakes_its_waiters`: A fetch that panics clears `fetching` and wakes a subscribed waiter.
    #[tokio::test]
    async fn http_provider_waiter_wakeup_on_dropped_claim_and_panicking_fetch() {
        // Case 1: claim dropped without running.
        {
            let p = HttpJwksProvider::new("http://unused.invalid/jwks".into(), DEFAULT_JWKS_TTL_SECS);
            let claim = match p.begin("k", 1_000) {
                KeyStep::Fetch(c) => c,
                _ => panic!("a cold cache hands the first caller the fetch"),
            };
            let mut waiter = match p.begin("k", 1_000) {
                KeyStep::Wait(w) => w,
                _ => panic!("a second caller waits on the fetch in flight"),
            };
            drop(claim);
            tokio::time::timeout(Duration::from_secs(2), waiter.changed()).await.expect("the waiter was never woken");
            drop(waiter);
            assert!(
                !matches!(p.begin("k", 1_001), KeyStep::Wait(_) | KeyStep::Busy),
                "the dropped claim left `fetching` set"
            );
        }

        // Case 2: panicking fetch.
        {
            let p = Arc::new(HttpJwksProvider::new("http://unused.invalid/jwks".into(), DEFAULT_JWKS_TTL_SECS));
            let (claimed_tx, claimed_rx) = std::sync::mpsc::channel::<()>();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            let q = p.clone();
            let t = std::thread::spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = q.jwk_for_kid_with("k", 1_000, || {
                        let _ = claimed_tx.send(());
                        let _ = go_rx.recv();
                        panic!("the fetch panicked")
                    });
                }));
            });
            claimed_rx.recv_timeout(Duration::from_secs(2)).expect("the fetch never started");
            let mut waiter = match p.begin("k", 1_000) {
                KeyStep::Wait(w) => w,
                _ => panic!("a caller waits on the fetch in flight"),
            };
            go_tx.send(()).unwrap();
            t.join().unwrap();
            tokio::time::timeout(Duration::from_secs(2), waiter.changed()).await.expect("the waiter was never woken");
            drop(waiter);
            assert!(!matches!(p.begin("k", 1_001), KeyStep::Wait(_) | KeyStep::Busy), "the panic left `fetching` set");
        }
    }

    /// A refresh that owns the fetch runs it and stops: no second blocking task queues behind it.
    #[test]
    fn a_refresh_that_owns_the_fetch_starts_no_second_task() {
        // The endpoint accepts at the TCP level and never answers, so the fetch holds its one thread.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/jwks", l.local_addr().unwrap());
        let provider =
            Arc::new(HttpJwksProvider::with_fetch_timeout(url, DEFAULT_JWKS_TTL_SECS, Duration::from_secs(1)));
        let v = OidcVerifier::new(&cfg(), provider);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async { v.refresh_detached(RS256_TOKEN, NOW) });
        assert!(!v.refreshing.load(Ordering::Acquire), "the refresh queued a second task behind the fetch it owns");
        rt.shutdown_background();
    }

    /// A tiny loopback HTTP stub, modeled on `http_tests.rs`'s `LlmStub`
    /// (duplicated, not shared -- sibling private test modules, no common
    /// exposed seam). Serves `/jwks` with a 302 to `/jwks-redirected`, and
    /// `/jwks-redirected` with 200 + a valid JWKS body.
    struct RedirectStub {
        addr: std::net::SocketAddr,
        redirect_target_hit: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        stop: Arc<std::sync::atomic::AtomicBool>,
    }
    impl RedirectStub {
        fn start() -> Self {
            use std::io::Write;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("addr");
            let redirect_target_hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (hit_w, stop_w) = (redirect_target_hit.clone(), stop.clone());
            let handle = std::thread::spawn(move || loop {
                let Ok((mut sock, _)) = listener.accept() else {
                    break;
                };
                if stop_w.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
                if path.starts_with("/jwks-redirected") {
                    hit_w.store(true, std::sync::atomic::Ordering::SeqCst);
                    let body = TEST_JWKS;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes());
                } else {
                    let resp = "HTTP/1.1 302 Found\r\nLocation: /jwks-redirected\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes());
                }
                let _ = sock.flush();
            });
            Self { addr, redirect_target_hit, handle: Some(handle), stop }
        }
        fn jwks_url(&self) -> String {
            format!("http://{}/jwks", self.addr)
        }
        fn redirect_target_was_requested(&self) -> bool {
            self.redirect_target_hit.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    impl Drop for RedirectStub {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            // Unblock the accept loop's final blocking `accept()`.
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    // The JWKS fetch must not follow redirects. `jwks_url_is_secure` (`boot.rs`) only validates the CONFIGURED URL, the
    // first hop: a client that followed a 302 would let a secure-looking `https://` (or loopback `http://`) JWKS URL
    // reach an attacker-controlled, unvalidated target the check never saw. The stub serves `/jwks` with a redirect
    // and the target path with a perfectly valid JWKS body, so a client that wrongly followed would succeed and go
    // undetected as a false green; `redirect_target_hit` records whether that second path was ever requested.
    #[test]
    fn http_provider_fetch_refuses_redirects_and_non_200_statuses() {
        // Redirect must not be followed.
        {
            let stub = RedirectStub::start();
            let p = HttpJwksProvider::new(stub.jwks_url(), DEFAULT_JWKS_TTL_SECS);
            let result = p.fetch();
            assert!(result.is_err(), "a JWKS fetch that gets redirected must fail closed: {result:?}");
            assert!(!stub.redirect_target_was_requested(), "the redirect target must NEVER be requested");
        }

        // Non-200 status (302 even with a valid JWKS JSON body) must be refused.
        {
            use std::io::Write;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().expect("addr");
            std::thread::spawn(move || {
                if let Ok((mut sock, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = sock.read(&mut buf);
                    // A minimal but perfectly VALID (if empty) JWKS body.
                    let body = r#"{"keys":[]}"#;
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = sock.write_all(resp.as_bytes());
                }
            });
            let p = HttpJwksProvider::new(format!("http://{addr}/jwks"), DEFAULT_JWKS_TTL_SECS);
            let result = p.fetch();
            assert!(result.is_err(), "a non-200 status (302 with valid JWKS body) must be refused: {result:?}");
        }
    }

    // ureq gets no default provider from its features, so an agent without one panics on `https`.
    #[test]
    fn an_https_jwks_fetch_reports_a_certificate_error() {
        let origin = TlsListener::start("localhost");
        let p = HttpJwksProvider::new(format!("https://localhost:{}/jwks", origin.port), DEFAULT_JWKS_TTL_SECS);
        let e = p.fetch().expect_err("a self-signed certificate must be refused");
        assert!(e.0.contains("certificate"), "not a certificate error: {e:?}");
        let saw = origin.server_saw();
        assert_eq!(saw.sni.as_deref(), Some("localhost"), "no TLS ClientHello reached the listener: {saw:?}");
        assert!(!saw.completed, "the handshake must not complete");
        assert!(rustls::crypto::CryptoProvider::get_default().is_none(), "a process-wide provider was installed");
    }

    // ---- restact#202: the parsed DecodingKey is cached per JWKS key ------------

    fn key_builds() -> u32 {
        DECODING_KEY_BUILDS.with(|c| c.get())
    }

    /// `a_repeat_verification_with_the_same_kid_builds_no_new_key`: A second verification with the same `kid` must not parse the JWK again:
    /// `verify` reuses the parsed key instead of calling `DecodingKey::from_jwk` on every call.
    ///
    /// `a_warm_key_cache_still_refuses_tampered_and_expired_tokens`: Caching the key must not cache the verdict: with a warm cache a tampered signature is
    /// still refused, and an expired token is still refused (the time check runs per call).
    ///
    /// `a_key_replaced_under_the_same_kid_is_not_served_stale`: A key the provider REPLACES under the same `kid` (rotation, or a hostile JWKS change) must
    /// take effect on the very next verification: a cached parse of the old key may not outlive
    /// it. The replacement is a DIFFERENT RSA key (same algorithm, so the pinned algorithm alone
    /// cannot refuse it): the token signed by the old key must now be refused, and the new JWK
    /// must have been parsed once.
    ///
    /// `a_kid_the_jwks_dropped_is_evicted_from_the_key_cache`: A kid the JWKS dropped is forgotten: the next verification reports it unknown and the
    /// cached parse is gone (restoring the key parses it again).
    #[test]
    fn key_cache_reuse_warm_refusals_rotation_and_sync_eviction() {
        // Repeat verifications reuse the parsed key; distinct kids build once each.
        {
            let v = verifier();
            let before = key_builds();
            v.verify(RS256_TOKEN, NOW).expect("first verification");
            let first = key_builds() - before;
            assert_eq!(first, 1, "the first verification of a kid builds its key once");
            v.verify(RS256_TOKEN, NOW).expect("second verification");
            v.verify(RS256_TOKEN, NOW).expect("third verification");
            assert_eq!(key_builds() - before, first, "repeat verifications of the same kid must reuse the key");
            // A different kid is a different key: it builds once, then is reused too.
            v.verify(ES256_TOKEN, NOW).expect("another kid");
            v.verify(ES256_TOKEN, NOW).expect("another kid again");
            assert_eq!(key_builds() - before, first + 1, "one build per distinct kid");
        }

        // Warm key cache still refuses tampered and expired tokens.
        {
            let v = verifier();
            v.verify(RS256_TOKEN, NOW).expect("warm the cache");
            // Flip the last character of the signature segment.
            let mut t = RS256_TOKEN.to_string();
            let last = t.pop().unwrap();
            t.push(if last == 'a' { 'b' } else { 'a' });
            assert!(matches!(v.verify(&t, NOW), Err(OidcError::Verify(_))), "tampered signature");
            assert!(v.verify(RS256_TOKEN, 2_000_000_001).is_err(), "expired");
            assert!(v.verify(RS256_TOKEN, NOW).is_ok(), "and the genuine token still verifies");
        }

        // Key replaced under the same kid is not served stale.
        {
            struct Swappable(Mutex<Jwk>);
            impl JwksProvider for Swappable {
                fn jwk_for_kid(&self, kid: &str, _now: u64) -> Result<Option<Jwk>, JwksError> {
                    Ok((kid == "test-rsa-1").then(|| self.0.lock().unwrap().clone()))
                }
            }
            let set: JwkSet = serde_json::from_str(JWKS).unwrap();
            let rsa = set.keys.iter().find(|k| k.common.key_id.as_deref() == Some("test-rsa-1")).unwrap().clone();
            let mut other = rsa.clone();
            match &mut other.algorithm {
                AlgorithmParameters::RSA(r) => r.n = r.n.replacen('o', "p", 1),
                _ => unreachable!("the fixture key is RSA"),
            }
            assert_ne!(other, rsa);
            let provider = Arc::new(Swappable(Mutex::new(rsa)));
            let v = OidcVerifier::new(&cfg(), provider.clone());
            v.verify(RS256_TOKEN, NOW).expect("the original key verifies");
            v.verify(RS256_TOKEN, NOW).expect("and again, from cache");
            let before = key_builds();
            *provider.0.lock().unwrap() = other;
            assert!(
                matches!(v.verify(RS256_TOKEN, NOW), Err(OidcError::Verify(_))),
                "replaced key must refuse old token"
            );
            assert_eq!(key_builds() - before, 1, "the replacement JWK is parsed once");
        }

        // Kid dropped by JWKS is evicted from the key cache.
        {
            struct Dropping(Mutex<Option<Jwk>>);
            impl JwksProvider for Dropping {
                fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<Jwk>, JwksError> {
                    Ok(self.0.lock().unwrap().clone())
                }
            }
            let set: JwkSet = serde_json::from_str(JWKS).unwrap();
            let rsa = set.keys.iter().find(|k| k.common.key_id.as_deref() == Some("test-rsa-1")).unwrap().clone();
            let provider = Arc::new(Dropping(Mutex::new(Some(rsa.clone()))));
            let v = OidcVerifier::new(&cfg(), provider.clone());
            v.verify(RS256_TOKEN, NOW).expect("verifies");
            assert_eq!(v.keys.lock().unwrap().len(), 1);
            // Empty JWKS → no key matches the token's kid.
            *provider.0.lock().unwrap() = None;
            assert!(matches!(v.verify(RS256_TOKEN, NOW), Err(OidcError::UnknownKid)));
            assert!(v.keys.lock().unwrap().is_empty(), "the dropped kid's parsed key must be evicted");
            *provider.0.lock().unwrap() = Some(rsa);
            let before = key_builds();
            v.verify(RS256_TOKEN, NOW).expect("restored key verifies");
            assert_eq!(key_builds() - before, 1);
        }
    }

    /// The request path forgets a dropped kid too: `verify_async` answers it unknown and evicts the parse.
    #[tokio::test]
    async fn a_kid_the_jwks_dropped_is_evicted_on_the_async_path() {
        struct Dropping(Mutex<Option<Jwk>>);
        impl JwksProvider for Dropping {
            fn jwk_for_kid(&self, _kid: &str, _now: u64) -> Result<Option<Jwk>, JwksError> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let set: JwkSet = serde_json::from_str(JWKS).unwrap();
        let rsa = set.keys.iter().find(|k| k.common.key_id.as_deref() == Some("test-rsa-1")).unwrap().clone();
        let provider = Arc::new(Dropping(Mutex::new(Some(rsa))));
        let v = Arc::new(OidcVerifier::new(&cfg(), provider.clone()));
        v.clone().verify_async(RS256_TOKEN.to_string(), NOW).await.unwrap().expect("verifies");
        assert_eq!(v.keys.lock().unwrap().len(), 1);
        *provider.0.lock().unwrap() = None;
        let r = v.clone().verify_async(RS256_TOKEN.to_string(), NOW).await.unwrap();
        assert!(matches!(r, Err(OidcError::UnknownKid)));
        assert!(v.keys.lock().unwrap().is_empty(), "the dropped kid's parsed key must be evicted");
    }
}
