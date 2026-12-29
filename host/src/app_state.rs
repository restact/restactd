//! Shared application state and the bounded caches behind it.
//!
//! `AppState` is the axum shared state: the execution backend (behind the
//! `Executor` seam), the optional JWT secret, and the `SharedState` handle behind
//! which the idempotency cache + async-operations table live (ADR-0050).
//! `BoundedMap` is the size-bounded map (largest-holder eviction, ADR-0022 #6) that backs the in-process `SharedState`,
//! keeping those two attacker-influenced tables from growing without bound
//! (SEC-M1). Fields/methods are `pub(crate)` so the sibling HTTP handler modules
//! (`discovery`, `management`, `invoke`, `data_plane`) and the dispatcher can
//! reach them.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use crate::coordinator::Coordinator;
use crate::executors::Executor;
use crate::shared_state::SharedState;

/// A size-bounded map: inserting a new key at `cap` evicts an entry the caller allows, from the
/// owner holding the most (`insert_evicting_fair`). Keeps the idempotency cache and operations
/// table from growing without limit. Updating an existing key does not change its eviction order.
pub(crate) struct BoundedMap<V> {
    cap: usize,
    map: HashMap<String, V>,
    order: VecDeque<String>,
}

impl<V> BoundedMap<V> {
    pub(crate) fn new(cap: usize) -> Self {
        Self { cap, map: HashMap::new(), order: VecDeque::new() }
    }
    pub(crate) fn get(&self, k: &str) -> Option<&V> {
        self.map.get(k)
    }
    pub(crate) fn get_mut(&mut self, k: &str) -> Option<&mut V> {
        self.map.get_mut(k)
    }
    /// Insert `k`; at `cap` evict the oldest evictable entry of the owner holding the most of
    /// them (ADR-0022 #6). `owner` reads an entry's owner. Nothing evictable drops the insert, so
    /// the map never exceeds `cap`; callers gate on `count_non_evictable` to refuse new work.
    /// Counted by a scan under the caller's lock, not a second structure kept in step.
    pub(crate) fn insert_evicting_fair(
        &mut self,
        k: String,
        v: V,
        can_evict: impl Fn(&V) -> bool,
        owner: for<'a> fn(&'a str) -> &'a str,
    ) {
        self.insert_evicting_fair_by(k, v, can_evict, |kk, _| owner(kk));
    }
    /// `insert_evicting_fair` for an owner stored in the value rather than the key.
    pub(crate) fn insert_evicting_fair_by(
        &mut self,
        k: String,
        v: V,
        can_evict: impl Fn(&V) -> bool,
        owner: impl for<'a> Fn(&'a str, &'a V) -> &'a str,
    ) {
        if !self.map.contains_key(&k) {
            // A key left in `order` without a map entry would skew the length check.
            if self.order.len() != self.map.len() {
                self.order.retain(|kk| self.map.contains_key(kk));
            }
            if self.order.len() >= self.cap {
                // owner -> (evictable count, position of its oldest evictable entry)
                let mut held: HashMap<&str, (usize, usize)> = HashMap::new();
                for (pos, kk) in self.order.iter().enumerate() {
                    let Some(v0) = self.map.get(kk) else { continue };
                    if can_evict(v0) {
                        held.entry(owner(kk, v0)).or_insert((0, pos)).0 += 1;
                    }
                }
                let Some(pos) = held.values().max_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1))).map(|&(_, pos)| pos)
                else {
                    return;
                };
                if let Some(old) = self.order.remove(pos) {
                    self.map.remove(&old);
                }
            }
            self.order.push_back(k.clone());
        }
        self.map.insert(k, v);
    }
    /// Count the entries eviction may NOT drop (`can_evict` false). `start_async` refuses new
    /// work once the table is saturated with in-flight operations (MOD-C5).
    pub(crate) fn count_non_evictable(&self, can_evict: impl Fn(&V) -> bool) -> usize {
        self.map.values().filter(|v| !can_evict(v)).count()
    }
    /// Remove a key (M4: release an idempotency `Pending` claim when the action
    /// failed, so a retry can execute).
    pub(crate) fn remove(&mut self, k: &str) {
        if self.map.remove(k).is_some() {
            self.order.retain(|x| x != k);
        }
    }
    /// Insertion-ordered iteration (oldest first) — the operations listing
    /// (ADR-0049). Skips keys already evicted from the map.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&String, &V)> {
        self.order.iter().filter_map(move |k| self.map.get(k).map(|v| (k, v)))
    }
}

pub(crate) struct AppState {
    /// The decoded-route byte bound for deploys and `PUT :code`/`:policy` (#862, `RESTACT_MAX_ROUTE_BYTES`).
    pub(crate) max_route_bytes: usize,
    /// The parsed `RESTACT_PUBLIC_ORIGIN` (#1863): the origin of an MCP resource uri, else `http://<Host>`.
    pub(crate) public_origin: Option<String>,
    /// ADR-0117 D1: the parsed `RESTACT_ALLOWED_HOSTS`; the Host guard reads it.
    pub(crate) host_allowlist: crate::origin_guard::HostAllowlist,
    /// ADR-0117 D3: the parsed `RESTACT_CORS_ALLOW_ORIGIN`, shared with `cors_layer`.
    pub(crate) cors_origins: crate::origin_guard::CorsOrigins,
    /// Is delegation live on this node (ADR-0109 D12): the `RESTACT_DELEGATION`
    /// switch is not off AND the node can sign. `serve()` computes it once;
    /// `grants::delegation_live` (also checking `jwt_secret`), the stock router's
    /// mounting and recognition, the advertisement, the registration firings and
    /// the executor's stamp checks all read it.
    pub(crate) delegation_enabled: bool,
    /// The execution backend, behind the `Executor` seam (G-1).
    pub(crate) exec: Arc<dyn Executor>,
    /// HS256 secret for bearer-JWT validation; None → anonymous-only (ADR-0017).
    pub(crate) jwt_secret: Option<Vec<u8>>,
    /// `RESTACT_JWT_MAX_TTL_SECS`: the longest remaining lifetime an HS256 token may carry; `None` is no cap.
    pub(crate) jwt_max_ttl: Option<u64>,
    /// Names of the trusted forwarded-identity headers a perimeter proxy sets;
    /// consulted ahead of the bearer path. Off unless `subject_header` is set
    /// (ADR-0026 Phase 1).
    pub(crate) trusted_headers: crate::auth::TrustedHeaders,
    /// The reserved external subjects and character rules (restact#325), parsed once at boot.
    pub(crate) subject_rules: crate::auth::SubjectRules,
    /// Generic OIDC / JWKS verifier (ADR-0026 Phase 2): cryptographically
    /// verifies a forwarded RS256/ES256 bearer JWT against the issuer's JWKS.
    /// Consulted between the trusted header and the HS256 path. `None` unless
    /// `RESTACT_OIDC_ISSUER`/`_JWKS_URL`/`_AUDIENCE` are all set.
    pub(crate) oidc: Option<std::sync::Arc<crate::oidc::OidcVerifier>>,
    /// HTTP-layer shared state behind the `SharedState` seam (ADR-0050): the
    /// Idempotency-Key cache (single-flight replay, scoped to
    /// "principal\0route\0key" so a key reused on another route re-executes —
    /// F-3/SEC-M1) and the async-operation resources (F-4, AIP-151).
    /// `InProcessSharedState` by default; the PostgreSQL backend makes both
    /// cross-node.
    pub(crate) shared: Arc<dyn SharedState>,
    /// The write-lock + schedule-claim coordinator (ADR-0050): the SAME `Arc` the
    /// executor uses, so the schedule firing loop claims a due schedule through the
    /// same backend (in-process by default; cross-node single-fire on PostgreSQL).
    pub(crate) coordinator: Arc<dyn Coordinator>,
    /// The durable store (the SAME `Arc` the executor + registrations use), held
    /// directly so the readiness probe (`/readyz`, ADR-0050) and the discovery
    /// `admin-checkpoint` gate (`supports_checkpoint`) can consult the backend
    /// without reaching through another subsystem.
    pub(crate) store: Arc<dyn crate::store::Store>,
    /// The event bus (ADR-0039): the same one the executor's verbs publish to and
    /// the host auto-publishes lifecycle events to; the SSE endpoint tails it.
    pub(crate) event_bus: Arc<crate::events::EventBus>,
    /// Global cap on concurrently-executing wasm invocations (M2). The permit is
    /// held by the blocking task itself, so it is released only when the wasm
    /// actually finishes — even if the awaiting HTTP future was dropped by the
    /// request timeout. This bounds in-flight wasm work INDEPENDENTLY of the HTTP
    /// request, so a burst of slow invocations can't pin the blocking pool. Set by
    /// `RESTACT_MAX_WASM_INFLIGHT`.
    pub(crate) wasm_limiter: Arc<tokio::sync::Semaphore>,
    /// Cap on concurrent SSE subscriptions (M5). A subscription holds a permit for
    /// the stream's lifetime; past the cap a new subscribe is refused (`503`) rather
    /// than letting unbounded long-lived streams accumulate. Set by
    /// `RESTACT_MAX_SSE_STREAMS`.
    pub(crate) sse_limiter: Arc<tokio::sync::Semaphore>,
    /// One account's and the anonymous callers' shares of `sse_limiter` (ADR-0144).
    pub(crate) sse_shares: Arc<crate::principal_inflight::PrincipalInflight>,
    /// Server-wide object-binding policy (ADR-0030): whether deploying a verb on a
    /// not-yet-existing object is a no-op (`Implicit`) or is refused (`Strict`). Set by `RESTACT_OBJECT_BINDING`;
    /// advertised in discovery. Drives the deploy-time gate (`management`) and the
    /// object-DELETE cascade (`data_plane`).
    pub(crate) object_binding: crate::policy::ObjectBinding,
    /// Whether a bare-object CRUD request dispatches to a defined accessor verb
    /// (`:get`/`:update`/`:create`/`:delete`; ADR-0031). On by default (the
    /// "verbs are the CRUD path" model); a deployment can disable it with
    /// `RESTACT_ACCESSOR_DISPATCH=off` to always serve stored data. When on but no
    /// accessor resolves, CRUD still serves stored data unchanged — dispatch only
    /// activates once an accessor is deployed.
    pub(crate) accessor_dispatch: bool,
    /// Whether a successful bare-object data-plane mutation fires the object's
    /// reserved lifecycle-hook verb (`onCreate`/`onChange`/`onDelete`; ADR-0035).
    /// On by default — inert until a hook verb is deployed; a deployment may
    /// disable server-initiated invocation entirely with `RESTACT_LIFECYCLE_HOOKS=off`
    /// (a denial-of-wallet / amplification surface). Advertised in discovery.
    pub(crate) lifecycle_hooks: bool,
    /// Is eventing enabled (`RESTACT_DISABLE_EVENTS` unset)? Captured ONCE at
    /// construction rather than read from the process env per request, so the SSE
    /// branch is deterministic — a parallel test (or a runtime env change) can't flip
    /// it mid-flight (M18.4). Mirrors the executor's own `events_enabled` capture; the
    /// complete kill-switch gates the SSE endpoint, host auto-publish, the guest
    /// `event.publish`, and the discovery token on the same flag (M5).
    pub(crate) events_enabled: bool,
    /// Does this host run every invocation in a worker subprocess
    /// (`RESTACT_ISOLATION=process` actually in effect)? The worker's reads never reach
    /// the parent's request read-set, so discovery withholds `targeted-invalidation`.
    pub(crate) process_isolation: bool,
    /// Prefix-inherited object policy (ADR-0062, `RESTACT_POLICY_INHERITANCE`).
    /// Captured ONCE at construction (mirrors the executor's own
    /// `ExecCtx::policy_inheritance`, from the same env source) so discovery's
    /// `object-policy-inheritance` feature token can't drift from the engine's
    /// resolver behavior and a parallel test can't flip it mid-flight. Off by
    /// default → the token is omitted and discovery is byte-identical to before.
    pub(crate) policy_inheritance: bool,
    /// The governed-creation gate (ADR-0085, `RESTACT_GOVERNED_CREATION`).
    /// Captured ONCE at construction (mirrors the executor's own
    /// `ExecCtx::governed_creation`, from the same env source) so discovery's
    /// `governed-creation` feature token can't drift from the engine's gate and a
    /// parallel test can't flip it mid-flight. Off by default → the token is
    /// omitted and discovery is byte-identical to before.
    pub(crate) governed_creation: bool,
    /// The ancestor-creation guard (restact#292): on wherever authentication is configured,
    /// computed once by `serve()`, mirrored on the executor and handed to isolation workers. Drives the
    /// `ancestor-creation-guard` discovery token, so the advert cannot drift from the behaviour.
    pub(crate) ancestry_guard: bool,
    /// The configured secrets mount's route PATTERN (ADR-0087 D3), or `None`
    /// when the feature does not exist (the default). Captured ONCE at
    /// construction from the SAME source (`secrets::secrets_mount_pattern_from_env`)
    /// the engine's `ExecCtx::secrets_mount_pattern` reads, so the discovery
    /// `secrets-management` token (D7) and the data plane's own mount check
    /// (`data_plane.rs`) can't drift from each other or from the engine.
    pub(crate) secrets_mount: Option<String>,
    /// Registered schedules + topic subscriptions (ADR-0045): the live registry
    /// the firing loops consult, persistence (`registrations.json`), and the
    /// env-configured bounds.
    pub(crate) regs: std::sync::Arc<crate::registrations::RegState>,
    /// Operator clean-reset (ADR-0047): `Some(matchers)` when `RESTACT_ADMIN_RESET`
    /// enables `POST /admin/reset` for principals matching ANY of these subjects;
    /// `None` (the default) → the route answers 404 (deny-by-default) and the
    /// `admin-reset` discovery token is omitted.
    pub(crate) reset_policy: Option<Vec<crate::policy::Subject>>,
    /// Operator reown (ADR-0111 D3): `Some(sub: matchers)` when `RESTACT_ADMIN_REOWN` enables
    /// `POST /admin/reown`; `None` (default) -> 404 and no `admin-reown` token.
    pub(crate) reown_policy: Option<Vec<crate::policy::Subject>>,
    /// The configured wasm in-flight cap (`RESTACT_MAX_WASM_INFLIGHT`; 0 =
    /// unbounded). The admin reset's quiesce acquires this many permits so
    /// running invocations drain before the wipe, and refuses when it cannot.
    pub(crate) wasm_permits: usize,
    /// Durable checkpoints (ADR-0048): `Some(matchers)` when
    /// `RESTACT_ADMIN_CHECKPOINT` enables `POST /admin/checkpoint` for matching
    /// principals; `None` (default) → the route answers 404. Interval
    /// checkpoints (`RESTACT_CHECKPOINT_INTERVAL_SECS`) run regardless — they
    /// are operator config, not a caller-reachable mutation.
    pub(crate) checkpoint_policy: Option<Vec<crate::policy::Subject>>,
    /// Where snapshots land (`RESTACT_CHECKPOINT_DIR`, default
    /// `<data-dir>/snapshots`). Each checkpoint is a `checkpoint-<ts>-<seq>`
    /// subdirectory; `wipe_all` never touches it (snapshots survive a reset).
    pub(crate) checkpoint_dir: std::path::PathBuf,
    /// Process-monotonic checkpoint sequence — disambiguates same-second
    /// snapshots in the directory name.
    pub(crate) checkpoint_seq: AtomicU64,
    /// The admin-operation lock (ADR-0125 D5): a reset and a checkpoint never overlap.
    pub(crate) admin_lock: AdminLock,
    /// Keeps a reset apart from the writes that hold no wasm permit (ADR-0047).
    pub(crate) reset_gate: ResetGate,
    /// The operator-supplied OpenAPI base document (ADR-0055), loaded once at
    /// startup from `RESTACT_OPENAPI_SPEC` by `openapi_doc::load_openapi_base`.
    /// `None` (the default — no env var set) → `/openapi.json` serves exactly
    /// today's fully-generated document; `Some(base)` → each request MERGES it
    /// with the live generated parts (`openapi_doc::merge_openapi_base`).
    pub(crate) openapi_base: Option<serde_json::Value>,
    /// Per-principal mint rate limit for `POST /act/tokens/sub` (ADR-0092 D2).
    /// In-process, fixed-window; see [`crate::sub_tokens::MintRateLimiter`].
    pub(crate) sub_token_mint_rate: crate::sub_tokens::MintRateLimiter,
    /// Per-principal rate limit of a grant's `POST` and `PATCH` (ADR-0109 D2): the same limiter as its own
    /// instance, so one budget never spends the other.
    pub(crate) grant_write_rate: crate::sub_tokens::MintRateLimiter,
    /// The operator's `RESTACT_SUB_TOKENS` switch (restact#186): off leaves
    /// `POST /act/tokens/sub` unmounted and `path-scoped-tokens` unadvertised.
    /// It gates minting only; verifying an issued sub-token is unaffected.
    pub(crate) sub_tokens_enabled: bool,
    /// Is the optional remote MCP facet enabled (ADR-0093 D1, `RESTACT_MCP`)?
    /// Captured ONCE at construction from the SAME source `build_router`'s
    /// mount decision (`mcp_facet::mount`) reads, so the discovery `mcp-facet`
    /// feature token (D5) can never advertise a facet that isn't actually
    /// mounted, or vice versa. Off by default — `/mcp` doesn't exist (404) and
    /// the token is omitted, byte-identical to before this ADR.
    pub(crate) mcp_enabled: bool,
    /// The mediated-egress configuration (ADR-0094 D8), or `None` when the
    /// feature does not exist — the default, and the ONLY shape a host that has
    /// not set `RESTACT_EGRESS_ALLOW` can be in. Its presence IS the feature:
    /// `RouteContext::mediated_call` returns `None` without it, and discovery's
    /// `mediated-egress` token reads THIS field, so the advert can never drift
    /// from what the call path will actually do. Captured ONCE at construction
    /// (`egress::egress_from_env`, whose interlock is fatal at boot rather than
    /// discovered on first use), so a parallel test can't flip it mid-flight.
    pub(crate) egress: Option<std::sync::Arc<crate::egress::EgressConfig>>,
    /// The HTTP-verb switches, present exactly when `RESTACT_VERB_HTTP_HANDLERS` is on (ADR-0161 D1).
    pub(crate) http_verbs: Option<crate::http_verb::HttpVerbsConfig>,
    /// The engine's frozen site checks (ADR-0221); `None` when the embedder registered none.
    pub(crate) site_checks: Option<Arc<crate::site_checks::registry::SiteRegistry>>,
    /// The boot-verified secrets backend (ADR-0087 D3), or `None` when no mount
    /// is configured. The SAME handle `serve()` wired into the engine, held here
    /// so ADR-0094's splice, the deploy-time verify check and the webhook key cache — `resolve()`'s callers — can reach it
    /// from the server process WITHOUT a value-returning method on the
    /// `Executor` seam. Present only in the parent: an `AppState` exists only
    /// where the HTTP plane is served, which is exactly D2.2's "one execution
    /// locus" for a credentialed call.
    pub(crate) secrets_backend: Option<std::sync::Arc<dyn crate::secrets::SecretsBackend>>,
    /// The embedder's own secret lookup, in place of `secrets_backend`; never both.
    pub(crate) secret_lookup: Option<std::sync::Arc<dyn crate::secret_lookup::SecretLookup>>,
    /// The webhook verify-key cache over `secrets_backend` (ADR-0161 D17); `None` with no backend.
    pub(crate) webhook_keys: Option<std::sync::Arc<crate::http_verb::webhook::keys::KeyCache>>,
    /// restact#1026: the per-principal in-flight wasm cap.
    pub(crate) principal_inflight: std::sync::Arc<crate::principal_inflight::PrincipalInflight>,
    /// ADR-0183: the bound on the blocking hops that claim, release and settle idempotency keys and webhook
    /// replay identities, with each principal's share of it.
    pub(crate) claim_limiter: std::sync::Arc<crate::claim_limiter::ClaimLimiter>,
    /// The asynchronous operations answered `202` and not finished, which a stop waits for (ADR-0166).
    pub(crate) accepted_ops: std::sync::Arc<crate::accepted_ops::AcceptedOps>,
    /// ADR-0175: the bound on concurrent blocking store reads (listings, `?meta`, discovery, `/openapi.json`,
    /// `:verb` property reads, event subscribes, a webhook delivery's pre-signature reads, the facet's list tools).
    pub(crate) read_limiter: std::sync::Arc<crate::read_limiter::ReadLimiter>,
    /// The per-node byte budget for buffered request bodies (ADR-0165); `None` is off.
    pub(crate) body_budget: Option<std::sync::Arc<crate::body_budget::BodyBudget>>,
    /// The per-node byte budget for response bodies held for slow readers (ADR-0169); `None` is off.
    pub(crate) response_budget: Option<std::sync::Arc<crate::response_budget::ResponseBudget>>,
    /// Holds `true` from the shutdown signal on: event streams end and no further request starts (ADR-0166).
    pub(crate) draining: tokio::sync::watch::Receiver<bool>,
    /// The store ping `/readyz` probes share while one runs (ADR-0170 D6).
    pub(crate) ready_ping: std::sync::Mutex<Option<ReadyPing>>,
}

/// One store ping, awaited by every concurrent readiness probe until `done`. `Err(None)` is a ping task
/// that failed to run.
pub(crate) struct ReadyPing {
    pub(crate) done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) result:
        futures_util::future::Shared<futures_util::future::BoxFuture<'static, Result<(), Option<String>>>>,
}

impl AppState {
    /// Where a use of a secret gets its value: the server's own secrets, or the embedder's lookup.
    pub(crate) fn secret_source<'a>(
        &'a self,
        read: &'a crate::secret_lookup::RecordRead<'a>,
    ) -> crate::secret_lookup::SecretSource<'a> {
        let mount = self.secrets_mount.as_deref();
        crate::secret_lookup::SecretSource::of(self.secret_lookup.as_ref(), mount, self.secrets_backend.as_ref(), read)
    }

    /// The same, owned, for a deployment that outlives the borrow.
    pub(crate) fn secret_parts(&self) -> crate::secret_lookup::SecretParts {
        crate::secret_lookup::SecretParts {
            embedder: self.secret_lookup.clone(),
            mount: self.secrets_mount.clone(),
            backend: self.secrets_backend.clone(),
        }
    }

    /// Is some authentication mechanism configured (HS256 secret or OIDC)? When it
    /// is, the deployment is multi-tenant and an unauthenticated (anonymous) caller
    /// must not be able to MUTATE — otherwise it would match the `owner` matcher of
    /// anonymously-owned/bootstrapped resources and seize them (M3). With no auth
    /// configured the deployment is intentionally open and anonymous may write.
    ///
    /// M3: a configured trusted forwarded-identity header (ADR-0026 Phase 1) also
    /// counts — it is an authentication mechanism (the perimeter proxy authenticates
    /// and forwards the subject), so a trusted-header-only deployment must likewise
    /// deny anonymous owner-gated mutation, matching the draft's "ANY authentication
    /// configured" rule. Otherwise anonymous could seize anonymously-owned resources.
    pub(crate) fn auth_configured(&self) -> bool {
        crate::policy::auth_configured(
            self.jwt_secret.is_some(),
            self.oidc.is_some(),
            self.trusted_headers.subject_header.is_some(),
        )
    }

    /// True for an ANONYMOUS caller on a server with authentication configured.
    /// Every such caller shares the label "anonymous", so the owner-scoped
    /// surfaces (async operations, schedules, subscriptions) and the M3 gate
    /// treat it as having no identity of its own.
    pub(crate) fn is_anonymous_under_auth(&self, principal: &crate::Principal) -> bool {
        principal.is_anonymous() && self.auth_configured()
    }

    /// Take a blocking-read permit for the authenticated `principal` (ADR-0175). The anonymous class comes
    /// from `is_anonymous_under_auth` (an open stream takes it once at its subscribe), from the principal and
    /// never from a header.
    #[allow(clippy::result_large_err)] // the refusal is the response the handler returns as is
    pub(crate) async fn acquire_read(
        &self,
        principal: &crate::Principal,
        instance: &str,
    ) -> Result<crate::read_limiter::ReadPermit, axum::response::Response> {
        self.read_limiter.acquire(self.is_anonymous_under_auth(principal), instance).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_map_evicts_oldest_at_cap() {
        // SEC-M1/PERF-H1: the cache is bounded; past `cap` the oldest entry is
        // evicted so an attacker can't grow it without limit.
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert_evicting_fair("a".into(), 1, |_| true, one);
        m.insert_evicting_fair("b".into(), 2, |_| true, one);
        m.insert_evicting_fair("c".into(), 3, |_| true, one); // evicts "a" (first inserted)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("b"), Some(&2));
        assert_eq!(m.get("c"), Some(&3));
    }

    #[test]
    fn bounded_map_updates_in_place_without_growing() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert_evicting_fair("a".into(), 1, |_| true, one);
        m.insert_evicting_fair("b".into(), 2, |_| true, one);
        m.insert_evicting_fair("a".into(), 10, |_| true, one); // update existing key: no new slot consumed
        assert_eq!(m.get("a"), Some(&10));
        assert_eq!(m.get("b"), Some(&2));
        // get_mut mutates in place (the operations table path)
        *m.get_mut("b").unwrap() = 20;
        assert_eq!(m.get("b"), Some(&20));
    }

    #[test]
    fn fair_eviction_never_drops_a_non_evictable_entry() {
        // MOD-C5: at cap, evict the oldest EVICTABLE entry (here `true` = a settled
        // op), never a still-running one — even when the running one is older.
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting_fair("running".into(), false, |&done| done, one); // oldest, NOT evictable
        m.insert_evicting_fair("done1".into(), true, |&done| done, one);
        m.insert_evicting_fair("done2".into(), true, |&done| done, one); // over cap → evict done1, not running
        assert_eq!(m.get("running"), Some(&false), "a running entry is never evicted");
        assert!(m.get("done1").is_none(), "the oldest settled entry was evicted");
        assert_eq!(m.get("done2"), Some(&true));
    }

    fn one(_: &str) -> &str {
        ""
    }

    fn prefix(k: &str) -> &str {
        k.split(':').next().unwrap_or(k)
    }

    #[test]
    fn fair_eviction_keeps_a_non_evictable_entry_even_as_its_largest_owners_oldest() {
        // `a` holds the most entries and `a1` is its oldest, but `a1` is in flight: the victim
        // is `a`'s oldest EVICTABLE entry.
        let mut m: BoundedMap<bool> = BoundedMap::new(4);
        m.insert_evicting_fair("a:1".into(), false, |&done| done, prefix);
        m.insert_evicting_fair("a:2".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("a:3".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("b:1".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("b:2".into(), true, |&done| done, prefix);
        assert_eq!(m.get("a:1"), Some(&false), "an in-flight entry is never evicted");
        assert!(m.get("a:2").is_none(), "the largest owner's oldest evictable entry goes");
        assert_eq!(m.get("a:3"), Some(&true));
        assert_eq!(m.get("b:1"), Some(&true));
        assert_eq!(m.get("b:2"), Some(&true));
    }

    #[test]
    fn fair_eviction_breaks_a_tie_by_the_older_oldest_entry() {
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting_fair("b:1".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("a:1".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("c:1".into(), true, |&done| done, prefix);
        assert!(m.get("b:1").is_none(), "equal counts: the owner with the older entry pays");
        assert_eq!(m.get("a:1"), Some(&true));
        assert_eq!(m.get("c:1"), Some(&true));
        // The same with the insertion order swapped, so the answer is not a fixed owner name.
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting_fair("a:1".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("b:1".into(), true, |&done| done, prefix);
        m.insert_evicting_fair("c:1".into(), true, |&done| done, prefix);
        assert!(m.get("a:1").is_none());
        assert_eq!(m.get("b:1"), Some(&true));
    }

    #[test]
    fn fair_eviction_with_nothing_evictable_drops_the_insert() {
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting_fair("a:1".into(), false, |&done| done, prefix);
        m.insert_evicting_fair("b:1".into(), false, |&done| done, prefix);
        m.insert_evicting_fair("c:1".into(), true, |&done| done, prefix);
        assert!(m.get("c:1").is_none(), "the insert is dropped, not traded for an in-flight entry");
        assert_eq!(m.get("a:1"), Some(&false));
        assert_eq!(m.get("b:1"), Some(&false));
    }

    #[test]
    fn count_non_evictable_tracks_in_flight_entries() {
        // MOD-C5: `start_async` gates on this so a flood of in-flight (non-evictable)
        // ops can't grow the table past `cap` — the over-cap window.
        let mut m: BoundedMap<bool> = BoundedMap::new(8);
        m.insert_evicting_fair("a".into(), false, |&done| done, one); // in-flight
        m.insert_evicting_fair("b".into(), false, |&done| done, one); // in-flight
        m.insert_evicting_fair("c".into(), true, |&done| done, one); // settled
        assert_eq!(m.count_non_evictable(|&done| done), 2, "two in-flight ops counted");
        // Settling an entry drops it from the non-evictable count.
        *m.get_mut("a").unwrap() = true;
        assert_eq!(m.count_non_evictable(|&done| done), 1);
    }

    #[test]
    fn bounded_map_eviction_is_by_first_insertion_order() {
        let mut m: BoundedMap<i32> = BoundedMap::new(2);
        m.insert_evicting_fair("a".into(), 1, |_| true, one);
        m.insert_evicting_fair("b".into(), 2, |_| true, one);
        m.insert_evicting_fair("a".into(), 10, |_| true, one); // update does not refresh insertion order
        m.insert_evicting_fair("c".into(), 3, |_| true, one); // evicts "a" (oldest by first insertion)
        assert!(m.get("a").is_none());
        assert_eq!(m.get("c"), Some(&3));
    }

    /// The key being inserted is never its own eviction victim: with every other entry held,
    /// the map and its order list must stay the same size and within the cap.
    #[test]
    fn fair_eviction_never_evicts_the_key_it_inserts() {
        let mut m: BoundedMap<bool> = BoundedMap::new(2);
        m.insert_evicting_fair("held-1".into(), false, |settled| *settled, one);
        m.insert_evicting_fair("held-2".into(), false, |settled| *settled, one);
        m.insert_evicting_fair("new".into(), true, |settled| *settled, one);
        assert_eq!(m.map.len(), m.order.len(), "a map entry is missing from the eviction order");
        assert!(m.map.len() <= 2, "the map grew past its cap: {}", m.map.len());
        assert!(m.get("held-1").is_some() && m.get("held-2").is_some(), "a held entry was evicted");
    }
}

/// The one admin-operation lock (ADR-0125 D5). `POST /admin/reset` and every checkpoint take it;
/// an operation that finds it held is refused with the name of the one in progress, never queued.
#[derive(Clone, Default)]
pub(crate) struct AdminLock(Arc<std::sync::Mutex<Option<&'static str>>>);

/// Held while an admin operation runs; releases the lock when dropped.
pub(crate) struct AdminGuard(AdminLock);

impl AdminLock {
    /// Take the lock for `op` (`"checkpoint"` or `"reset"`), or return the operation holding it.
    pub(crate) fn try_acquire(&self, op: &'static str) -> Result<AdminGuard, &'static str> {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match *g {
            Some(held) => Err(held),
            None => {
                *g = Some(op);
                Ok(AdminGuard(self.clone()))
            }
        }
    }

    /// Wait until no admin operation runs (graceful shutdown). No cap: an operation holds the lock
    /// only while its blocking work runs, and the runtime waits for that work anyway.
    pub(crate) async fn wait_idle(&self) {
        while self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

impl Drop for AdminGuard {
    fn drop(&mut self) {
        *(self.0).0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// What a write that holds no wasm permit holds instead, so a reset never wipes under it (ADR-0047): each such
/// write shares it for as long as its blocking work runs, and a reset holds it alone from before the wipe to the
/// end of the reseed.
#[derive(Clone, Default)]
pub(crate) struct ResetGate {
    lock: Arc<tokio::sync::RwLock<()>>,
    /// Set from the start of a reset's wipe to the end of its reseed: a look-up that finds nothing then proves nothing.
    marked: Arc<std::sync::atomic::AtomicBool>,
}

/// Clears the mark when dropped, on every way out of the work that holds it.
#[must_use]
pub(crate) struct ResetMark(Arc<std::sync::atomic::AtomicBool>);

impl Drop for ResetMark {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl ResetGate {
    /// A write's share, released when dropped. `None` while a reset holds the gate or waits for it, so a write
    /// never queues behind one and a stream of writes cannot keep a reset out.
    pub(crate) fn try_share(&self) -> Option<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.lock.clone().try_read_owned().ok()
    }

    /// Mark a reset as wiping or reseeding. The blocking work holds the mark, so a dropped request does not clear it.
    pub(crate) fn mark(&self) -> ResetMark {
        self.marked.store(true, std::sync::atomic::Ordering::SeqCst);
        ResetMark(self.marked.clone())
    }

    pub(crate) fn reset_marked(&self) -> bool {
        self.marked.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The reset's side: waits for every share to end.
    pub(crate) async fn hold(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.lock.clone().write_owned().await
    }
}
