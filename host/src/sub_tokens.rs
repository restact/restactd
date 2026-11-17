//! Path-scoped sub-tokens (ADR-0092): mint (`POST /v1/tokens/sub`, D2), the
//! deny-only enforcement gate consulted at every relevant HTTP entry point (D4,
//! D5), and the narrow `Origin: null` CORS allowance (D6).
//!
//! `auth.rs` owns the credential shape (`Principal.sub_scope`, D1) and the
//! verifier that recognizes `aud: SUBTOKEN_AUD` on the ordinary HS256 bearer
//! path (D3); this module owns everything HTTP-layer: minting, and the
//! attenuation gate every `/v1`-family handler consults before doing its
//! ordinary work.
//!
//! **Enforcement scope — v1 AMENDMENT (see the dated addendum in
//! `spec/decisions/0092-path-scoped-sub-tokens.md`; this replaces the original
//! "GET passes, POST is denied" reading below a security fix pass found
//! insufficient).** A sub-token's ENTIRE v1 authority is exactly one
//! operation: a direct GET/HEAD read of the stored representation of an
//! object strictly within `sub_scope.prefix`. Nothing else — no verb
//! invocation (function OR action), no management-plane read (`:verb/code`,
//! `:verb/policy`, `:verb/props`, `:verb/history`), no `?meta=` facet read, no
//! SSE subscribe, no accessor-verb-mediated dispatch, no custom
//! embedder-registered route (`HostBuilder::register_route`) — regardless of
//! HTTP method, regardless of the minting principal's own rights. This is
//! enforced STRUCTURALLY, not just at the same layer the original method-only
//! gate lived at:
//!
//! - [`enforce_object_scope`]: the bare-object arm of `handle_v1` — GET/HEAD
//!   only, in-prefix only, AND refuses the SSE/`?meta=` sub-branches of that
//!   same arm before they can run (both flagged in by the caller, since this
//!   function has no header/query access of its own).
//! - `handle_v1`'s verb arm (`obj:verb[...]`) no longer calls
//!   `enforce_object_scope` at all — ANY path containing verb syntax is
//!   refused for a sub-token via [`deny_unscoped`], unconditionally, closing
//!   verb invocation (function/action), `:verb/history`, `:verb/code`, and
//!   every other property-management GET in one structural cut (a `:` can
//!   never appear in a bare in-scope object path, so this is a clean
//!   partition, not a heuristic).
//! - `handle_v1`'s accessor-dispatch branch (ADR-0031, bare-path CRUD
//!   mediated by a deployed `:get`/`:list` accessor VERB) is skipped
//!   entirely for a sub-scoped principal — an in-scope GET always falls
//!   through to the raw stored-representation read, never to a verb.
//! - [`deny_unscoped`]: every OTHER authenticated surface (`POST /v1/modules`,
//!   `GET /v1` collection listing, `/operations*`, `/admin/*`,
//!   `/v1/schedules*`, `/v1/subscriptions*`) — refused outright for a
//!   sub-scoped principal, as before.
//! - `custom_routes.rs`'s `custom_route_handler` wrapper (every embedder-registered
//!   route, e.g. a downstream `/chat` proxy) refuses a request that verifies
//!   as a sub-token BEFORE the embedder's own handler ever runs — a v1
//!   sub-token has no authority on any surface an embedder controls, and an
//!   embedder cannot be trusted to individually re-derive that rule.
//!
//! A later version MAY add scope-checked verb reads additively (the amendment
//! is explicit that this is a narrowing, reversible posture) — see the ADR
//! addendum for the full reasoning on why v1 draws the line here.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::auth::{Principal, TrustedHeaders, SUBTOKEN_AUD};
use crate::http_util::{options_response, problem};
use std::sync::Arc;

/// A HashMap-backed [`MintRateLimiter`] tracks a `RateState` per DISTINCT
/// principal it has ever seen and never expires the entry (L12) — an
/// unbounded number of distinct subjects (e.g. an attacker cycling `sub`
/// claims on ordinary bearers it mints itself, if it can reach any endpoint
/// that ends up calling `allow` with an attacker-chosen label) grows the map
/// forever. This is a coarse, cheap mitigation: once the map holds more than
/// this many entries, a lazy sweep drops every entry whose window has already
/// expired before inserting a new one — bounding steady-state memory without
/// a background timer/thread. Generous: an operator with more than this many
/// distinct concurrently-active principals is not the common case this guards
/// against.
const RATE_MAP_SWEEP_THRESHOLD: usize = 10_000;

/// Default TTL when `ttl_seconds` is absent (ADR-0092 D2).
pub(crate) const DEFAULT_TTL_SECS: u64 = 300;
/// Ceiling a requested TTL is clamped to — never refused (ADR-0092 D2).
pub(crate) const MAX_TTL_SECS: u64 = 900;
/// Per-principal mint budget: at most this many mints per [`RATE_WINDOW`]
/// (ADR-0092 D2: "a per-principal token-bucket limit"). A host constant, like
/// the TTL bounds — generous enough that a legitimate embedder minting one
/// sub-token per sandboxed frame load never trips it, tight enough that a
/// runaway loop can't turn the mint endpoint into a signature-DoS generator.
const RATE_LIMIT_PER_WINDOW: u32 = 30;
const RATE_WINDOW: Duration = Duration::from_secs(60);

/// The route name `problem()` reports for the mint endpoint's own errors.
const ROUTE: &str = "tokens/sub";

// ---- D4/D5: the deny-only enforcement pre-gate -----------------------------

/// Deny-only pre-gate (ADR-0092 D4, v1-amended) for the bare-object arm of
/// `handle_v1` — the ONE operation a v1 sub-token may ever perform: a direct
/// GET/HEAD read of the stored representation of an in-scope object. `None`
/// for an ordinary principal (unaffected — this can only ever turn an allow
/// into a deny, never the reverse). For a sub-scoped principal:
///
/// - `Some(403)` unless `method` is GET or HEAD (read-only).
/// - `Some(403)` if `is_event_stream` (SSE subscribe is a standing connection
///   outliving the token's own TTL bound, and is not "reading the stored
///   representation") — the caller classifies this (this function has no
///   header access of its own).
/// - `Some(403)` if `is_meta_facet` (`?meta=policy` etc. is a distinct,
///   manage-adjacent read channel, not the object's stored representation).
/// - `Some(403)` unless `object_path` is within the scope's prefix by a
///   SEGMENT-BOUNDARY match: equal to the prefix, or the prefix followed by
///   `/` (M4 fix — a plain byte `starts_with` previously let a scope of
///   `ws/1` also admit sibling paths merely sharing that byte sequence, e.g.
///   `ws/10` or `ws/1-private`).
pub(crate) fn enforce_object_scope(
    principal: &Principal,
    method: &Method,
    object_path: &str,
    is_event_stream: bool,
    is_meta_facet: bool,
    route_for_problem: &str,
) -> Option<Response> {
    let scope = principal.sub_scope.as_ref()?;
    // ADR-0100 D4: `restact.policy` — the sub-token confinement gate is
    // only APPLICABLE for a sub-scoped principal (the early `?` above), so
    // the span is created only once we know a real decision is being made.
    // Every deny branch below shares the one closed reason value
    // `sub-token-scope` (D4's enum has no separate value per branch).
    let span = crate::telemetry::facade::policy_span();
    let _entered = span.enter();
    if !matches!(*method, Method::GET | Method::HEAD) {
        crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::SubTokenScope);
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a path-scoped sub-token is read-only".into(),
            route_for_problem,
        ));
    }
    if is_event_stream {
        crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::SubTokenScope);
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a path-scoped sub-token may not open an event stream".into(),
            route_for_problem,
        ));
    }
    if is_meta_facet {
        crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::SubTokenScope);
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a path-scoped sub-token may not read object metadata".into(),
            route_for_problem,
        ));
    }
    if !in_scope(object_path, &scope.prefix) {
        crate::telemetry::facade::record_policy_deny(&span, crate::telemetry::facade::PolicyDenyReason::SubTokenScope);
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("path is outside the sub-token's scope '{}'", scope.prefix),
            route_for_problem,
        ));
    }
    crate::telemetry::facade::record_policy_allow(&span);
    None
}

/// Segment-boundary prefix match (M4 fix): `path` is in scope under `prefix`
/// iff it equals `prefix` exactly, or starts with `prefix` followed by a `/`.
/// A plain `starts_with` (the pre-fix behavior, still deliberately used
/// elsewhere for `Executor::query_objects`'s own prefix-scoped listing, which
/// has different, already-documented semantics) would let `ws/1` also admit
/// `ws/10` or `ws/1-private` — a real confinement leak for a credential whose
/// entire safety property is confinement.
pub(crate) fn in_scope(path: &str, prefix: &str) -> bool {
    // A minter-supplied prefix MAY already end in `/` (an explicit way to ask
    // for a segment-boundary-safe scope); normalize it away so the match
    // logic below has exactly one shape to handle instead of two.
    let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

/// Deny-only pre-gate (ADR-0092 D4/D5) for every surface with no object-path
/// prefix to check against: `None` for an ordinary principal; `Some(403)` for a
/// sub-scoped one, unconditionally. Covers the collection listing, async
/// operations, admin, schedules/subscriptions, and the mint endpoint itself
/// (D5: a sub-token minting a further sub-token is refused) — see the module
/// doc for why this surface is out of scope for a v1 sub-token rather than
/// individually prefix-gated.
pub(crate) fn deny_unscoped(principal: &Principal, route_for_problem: &str) -> Option<Response> {
    if principal.sub_scope.is_some() {
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a path-scoped sub-token may not access this endpoint".into(),
            route_for_problem,
        ));
    }
    None
}

// ---- D2: the mint endpoint --------------------------------------------------

#[derive(Deserialize)]
struct MintRequest {
    prefix: Option<String>,
    ttl_seconds: Option<u64>,
}

/// `POST /v1/tokens/sub` (ADR-0092 D2): mint a path-scoped, read-only,
/// short-lived sub-token strictly attenuated from the caller's own authority.
pub(crate) async fn mint_sub_token(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    // Authenticated only — an anonymous caller is refused 401, UNCONDITIONALLY
    // (D2: minting buys an anonymous caller nothing an anonymous read couldn't
    // already do, and would collapse the per-principal rate limit into one
    // shared anonymous bucket).
    let (principal, deleg) = match crate::authenticate_in_span(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    if principal.is_anonymous() {
        return problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to mint a sub-token".into(),
            ROUTE,
        );
    }
    // A JSON body that repeats a member name is refused after authentication, before any
    // authority decision.
    if let Some(resp) = crate::strict_json::repeat_refusal(&body, ROUTE) {
        return resp;
    }
    // ADR-0109 D7: a delegated principal never mints a credential (PX-3).
    if let Some(resp) = crate::delegation::deny_surface(&deleg, ROUTE) {
        return resp;
    }
    // D5: a sub-token may not mint a further sub-token (scope-laundering /
    // depth-attack foreclosure) — the mint is a non-read action, so this is
    // also what `deny_unscoped` would say; stated explicitly per the ADR text.
    if let Some(resp) = deny_unscoped(&principal, ROUTE) {
        return resp;
    }
    // ADR-0109 D7: the actor of a live grant it has EXCHANGED may not mint a
    // sub-token, even with its own bearer. The one predicate the grants API uses
    // (`grants::is_bound_actor`); being named binds no one (E1).
    if let Some(who) = principal.subject.clone() {
        let st = state.clone();
        let bound = tokio::task::spawn_blocking(move || {
            crate::grants::is_bound_actor(st.store.as_ref(), &who, crate::store::now_unix())
        })
        .await;
        match bound {
            Ok(Ok(false)) => {}
            Ok(Ok(true)) => {
                return problem(
                    StatusCode::FORBIDDEN,
                    "delegation-bound",
                    "a principal that is the actor of a live grant it has exchanged may not mint sub-tokens".into(),
                    ROUTE,
                )
            }
            // Fail closed: a store that cannot answer is not a licence to mint.
            Ok(Err(_)) | Err(_) => {
                return problem(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "unavailable",
                    "grant store unavailable".into(),
                    ROUTE,
                )
            }
        }
    }
    let req: MintRequest = match crate::strict_json::typed_from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                format!("invalid JSON: {e}"),
                ROUTE,
            )
        }
    };
    let prefix = match req.prefix {
        Some(p) if !p.is_empty() => p,
        _ => {
            return problem(
                StatusCode::BAD_REQUEST,
                "invalid-input",
                "'prefix' (a non-empty object-path prefix) is required".into(),
                ROUTE,
            )
        }
    };
    // Rate limit BEFORE the (heavier) read-gate check — a cheap refusal for an
    // exhausted caller, matching the ADR's DoS rationale (mint is cheap to
    // ATTEMPT; every attempt costs a signature either way, so budget the
    // attempts, not just the successes).
    if !state.sub_token_mint_rate.allow(principal.label()) {
        let mut resp = problem(
            StatusCode::TOO_MANY_REQUESTS,
            "quota",
            "sub-token mint rate exceeded; wait for the window to roll over".into(),
            ROUTE,
        );
        resp.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from_static("60"),
        );
        return resp;
    }
    let ttl = req
        .ttl_seconds
        .map(|t| t.clamp(1, MAX_TTL_SECS))
        .unwrap_or(DEFAULT_TTL_SECS);
    let secret = match state.jwt_secret.clone() {
        Some(s) => s,
        // No HS256 issuer configured at all — the mint endpoint can mint
        // nothing (there is no key to sign with). Distinct from the feature
        // gate (route registration itself), which already implies a secret is
        // configured; this is defense in depth against that invariant ever
        // drifting.
        None => {
            return problem(
                StatusCode::NOT_IMPLEMENTED,
                "unsupported-feature",
                "no HS256 issuer configured; sub-tokens cannot be minted".into(),
                ROUTE,
            )
        }
    };
    // D2's load-bearing attenuation check: can the CALLER itself read `prefix`,
    // against LIVE policy (the same read gate the data plane uses:
    // `Executor::object_directly_readable_checked`: `false` for absent-OR-denied,
    // indistinguishable, like `GET /v1/<path>`; `Err` for a store fault, which is a 503, not a
    // refusal of authority). Synchronous FsStore I/O, so run it off the reactor — carrying
    // the span and dispatch across that hop (the same carry `list_objects_handler`
    // and `meta_op`'s blocking hop use), or the `restact.policy` span
    // `object_read_allowed_checked` mints resolves the ambient dispatcher on the
    // blocking pool's own thread and is silently dropped from this request's
    // tree instead of nesting under `restact.auth`.
    let st = state.clone();
    let (p2, prefix2) = (principal.clone(), prefix.clone());
    let carry_span = tracing::Span::current();
    let carry_dispatch = tracing::dispatcher::get_default(Clone::clone);
    let readable = tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&carry_dispatch, || {
            let _entered = carry_span.enter();
            st.exec.object_directly_readable_checked(&prefix2, &p2)
        })
    })
    .await
    .unwrap_or(Ok(false));
    let readable = match readable {
        Ok(r) => r,
        Err(_) => {
            return crate::data_plane::store_fault_problem(ROUTE);
        }
    };
    if !readable {
        return problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!(
                "'{}' may not read '{prefix}'; a sub-token cannot be minted for it",
                principal.label()
            ),
            ROUTE,
        );
    }
    let now = crate::store::now_unix();
    let exp = now.saturating_add(ttl);
    let claims = serde_json::json!({
        "sub": principal.subject,
        "aud": SUBTOKEN_AUD,
        "prefix": prefix,
        // L8: stamped for forward-compatibility/observability — a decoded
        // token is self-describing without cross-referencing this endpoint's
        // behavior. The VERIFIER (`auth::sub_token_principal`) deliberately
        // does NOT read this claim back and hardcodes `read_only: true`
        // unconditionally instead (v1 has no write-capable sub-token to
        // trust a wire value for; see that function's doc).
        "read_only": true,
        "iat": now,
        "exp": exp,
    });
    let token = crate::auth::mint_hs256(&claims, &secret);
    crate::access_log(
        "POST",
        &format!("/{ROUTE}"),
        principal.label(),
        StatusCode::OK,
    );
    crate::http_util::json_response(
        StatusCode::OK,
        serde_json::json!({
            "token": token,
            "expires_at": exp,
            "prefix": prefix,
            "read_only": true,
        }),
    )
}

const MINT_METHODS: &[&str] = &["POST", "OPTIONS"];

pub(crate) async fn options_mint_sub_token() -> Response {
    options_response(MINT_METHODS)
}

pub(crate) async fn mint_not_allowed() -> Response {
    crate::http_util::not_allowed(MINT_METHODS)
}

// ---- D2: per-principal mint rate limit --------------------------------------

#[derive(Default)]
struct RateState {
    window_start: Option<Instant>,
    count: u32,
}

/// A simple in-process fixed-window rate limiter keyed by principal subject
/// (ADR-0092 D2). Deliberately NOT the fuel/calls `Quotas` machinery
/// (`quota.rs`): that ledger is invocation-metered (checked/debited around a
/// verb call, cross-node-pluggable) and has no notion of "mint attempts",
/// which are never invocations. A dedicated, minimal counter is the better fit
/// — mirrors `Quotas`' own windowed-tally shape (`Usage.window_start`) at a
/// fraction of the surface.
pub(crate) struct MintRateLimiter(Mutex<HashMap<String, RateState>>);

impl MintRateLimiter {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    /// `true` iff this call is admitted (and, in that case, already debited
    /// against the window). Fixed window: expiry is lazy, like `quota.rs`'s own
    /// windowed tally — an elapsed window's count silently resets on the next
    /// call rather than needing a sweep/timer.
    ///
    /// L12: the map itself is unbounded in the number of DISTINCT principal
    /// labels it will hold — an attacker able to mint distinct labels (e.g.
    /// distinct `sub` claims on ordinary bearers reaching any call site) that
    /// each `allow()` once would otherwise grow this map forever. Past
    /// [`RATE_MAP_SWEEP_THRESHOLD`] entries, a lazy sweep drops every entry
    /// whose window has already elapsed before inserting a new one — no
    /// background thread/timer, bounded amortized cost, byte-identical
    /// behavior for any deployment that never gets near the threshold.
    pub(crate) fn allow(&self, principal: &str) -> bool {
        let mut map = match self.0.lock() {
            Ok(g) => g,
            // A poisoned lock (a prior panic while held) fails CLOSED — refuse
            // rather than risk an unbounded mint rate from a corrupted tally.
            Err(_) => return false,
        };
        let now = Instant::now();
        if !map.contains_key(principal) && map.len() >= RATE_MAP_SWEEP_THRESHOLD {
            map.retain(|_, s| {
                s.window_start
                    .map(|start| now.duration_since(start) < RATE_WINDOW)
                    .unwrap_or(true)
            });
            if map.len() >= RATE_MAP_SWEEP_THRESHOLD {
                // Still at capacity after sweeping every expired entry — refuse
                // rather than grow the map past the bound. This makes an
                // extreme flood of distinct labels within a single live
                // window a (harmless, self-correcting-next-window) refusal
                // instead of unbounded memory growth — the L12 fix.
                return false;
            }
        }
        let state = map.entry(principal.to_string()).or_default();
        let expired = state
            .window_start
            .map(|start| now.duration_since(start) >= RATE_WINDOW)
            .unwrap_or(true);
        if expired {
            state.window_start = Some(now);
            state.count = 0;
        }
        if state.count >= RATE_LIMIT_PER_WINDOW {
            return false;
        }
        state.count += 1;
        true
    }
}

// ---- D6: the narrow `Origin: null` CORS allowance --------------------------

/// Whether the existing env-gated CORS layer (`cors_layer`, ADR-0041) should
/// treat `origin` as allowed for THIS request, beyond the operator's configured
/// origin list — the ADR-0092 D6 narrow sub-token allowance. Only ever called
/// when `RESTACT_CORS_ALLOW_ORIGIN` is already configured to something (the
/// layer does not exist at all otherwise — see `cors_layer`'s doc comment for
/// why this must stay that way).
///
/// **Preflight (`OPTIONS`) is a structural limitation, not a choice**: the
/// Fetch spec never sends the real request's `Authorization` VALUE at
/// preflight time — only `Access-Control-Request-Headers` DECLARING that the
/// follow-up will carry one, and `Access-Control-Request-Method` declaring
/// the follow-up's method. This branch is therefore the closest observable
/// proxy for "a read-only sub-token request is coming", not a cryptographic
/// check — restricted to a declared GET/HEAD follow-up (H2: a v1 sub-token
/// is read-only, so a preflight for PUT/POST/DELETE must never get the
/// allowance).
///
/// **The actual (non-preflight) request is fully, cryptographically
/// verified** (H2 fix): `secret` is the SAME `RESTACT_JWT_SECRET`-derived key
/// `authenticate_request` itself verifies against (threaded in by
/// `cors_layer`'s caller, `serve`), reusing [`crate::auth::authenticate`]
/// directly — the identical HS256 + `aud` + `exp` + lifetime cap + `prefix`-required
/// verification the real request will be judged by, not a mere unverified
/// peek at the claims. This closes the exploit primitive where a
/// `sub-token`-SHAPED-but-garbage-signed bearer got the same CORS allowance
/// as a real one, since CORS previously never checked the signature.
///
/// It ALSO refuses the allowance when `trusted_headers` (the SAME config
/// `authenticate_request` consults) resolves a principal from THIS request's
/// headers — because the identity chain tries trusted headers BEFORE the
/// bearer, so if they're present the server will actually serve the request
/// as that FULL-AUTHORITY ambient principal, ignoring the sub-token bearer
/// entirely; extending the null-origin allowance for the bearer in that case
/// would let an opaque-origin frame read a full-authority response merely by
/// attaching a sub-token-shaped `Authorization` header it doesn't even need
/// to sign correctly for the ambient identity to still be what gets served.
/// (The equivalent OIDC-bearer-precedence case is a smaller residual risk,
/// not closed here: a genuinely HS256-signed sub-token cannot ALSO verify as
/// an OIDC RS256/ES256 token, so the OIDC branch of `authenticate_request`
/// falls through harmlessly for every sub-token in practice.)
///
/// Either way, CORS decides only whether a BROWSER lets page JS read the
/// response; it grants no server-side authority of its own — the real
/// decision is still `authenticate_request` + [`enforce_object_scope`]/
/// [`deny_unscoped`], unaffected by anything this function returns.
pub(crate) fn null_origin_allowed(
    origin: &axum::http::HeaderValue,
    parts: &axum::http::request::Parts,
    secret: Option<&[u8]>,
    trusted_headers: &TrustedHeaders,
    max_ttl: Option<u64>,
) -> bool {
    if origin.as_bytes() != b"null" {
        return false;
    }
    if parts.method == Method::OPTIONS {
        let declares_auth = parts
            .headers
            .get(axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS)
            .and_then(|v| v.to_str().ok())
            .map(|s| {
                s.split(',')
                    .any(|h| h.trim().eq_ignore_ascii_case("authorization"))
            })
            .unwrap_or(false);
        let declares_read_method = parts
            .headers
            .get(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD)
            .and_then(|v| v.to_str().ok())
            .map(|m| m.eq_ignore_ascii_case("GET") || m.eq_ignore_ascii_case("HEAD"))
            .unwrap_or(false);
        return declares_auth && declares_read_method;
    }
    if !matches!(parts.method, Method::GET | Method::HEAD) {
        return false;
    }
    // Ambient trusted-header identity would win server-side over the bearer
    // — refuse rather than extend CORS for a bearer the real request won't
    // even consult.
    if crate::auth::principal_from_trusted_headers(&parts.headers, trusted_headers).is_some() {
        return false;
    }
    let Some(secret) = secret else { return false };
    let token = parts
        .headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let (scheme, rest) = s.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest)
        });
    let Some(token) = token else { return false };
    matches!(
        crate::auth::authenticate(Some(token), Some(secret), crate::store::now_unix(), max_ttl),
        Ok(p) if p.sub_scope.is_some()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::SubScope;

    fn scoped(prefix: &str) -> Principal {
        Principal {
            subject: Some("alice".into()),
            sub_scope: Some(SubScope {
                prefix: prefix.into(),
                read_only: true,
            }),
            ..Principal::default()
        }
    }
    fn ordinary() -> Principal {
        Principal {
            subject: Some("alice".into()),
            ..Principal::default()
        }
    }

    const GET: Method = Method::GET;
    const HEAD: Method = Method::HEAD;
    const POST: Method = Method::POST;

    #[test]
    fn ordinary_principal_is_never_gated() {
        assert!(enforce_object_scope(&ordinary(), &GET, "anything", false, false, "r").is_none());
        assert!(enforce_object_scope(&ordinary(), &POST, "anything", false, false, "r").is_none());
        assert!(deny_unscoped(&ordinary(), "r").is_none());
    }

    #[test]
    fn sub_scope_denies_non_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), &POST, "ws/1", false, false, "r").is_some());
    }

    #[test]
    fn sub_scope_allows_head_like_get() {
        assert!(enforce_object_scope(&scoped("ws/1"), &HEAD, "ws/1", false, false, "r").is_none());
    }

    #[test]
    fn sub_scope_denies_out_of_prefix_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "ws/2", false, false, "r").is_some());
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "other", false, false, "r").is_some());
    }

    #[test]
    fn sub_scope_allows_in_prefix_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "ws/1", false, false, "r").is_none());
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "ws/1/pages/2", false, false, "r").is_none());
    }

    /// M4 fix: segment-boundary matching — `ws/10` and `ws/1-private` are
    /// SIBLINGS of `ws/1`, not descendants, and must be denied. This is the
    /// regression test for the finding: the pre-fix version of this test
    /// asserted the leak (`ws/10` allowed) was correct-by-design; it was not.
    #[test]
    fn sub_scope_denies_sibling_paths_sharing_a_byte_prefix() {
        assert!(
            enforce_object_scope(&scoped("ws/1"), &GET, "ws/10", false, false, "r").is_some(),
            "ws/10 is a SIBLING of ws/1, not a descendant — must be denied"
        );
        assert!(
            enforce_object_scope(&scoped("ws/1"), &GET, "ws/1-private", false, false, "r").is_some()
        );
        // A minter can still get a segment-boundary-safe scope by including
        // the trailing slash explicitly in the prefix it requests.
        assert!(enforce_object_scope(&scoped("ws/1/"), &GET, "ws/1/pages/2", false, false, "r").is_none());
    }

    /// The v1 amendment: SSE and `?meta=` reads are refused for a sub-token
    /// even fully in-scope on a GET — only the plain stored representation
    /// read is the one permitted operation.
    #[test]
    fn sub_scope_denies_event_stream_and_meta_facet_even_in_scope() {
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "ws/1", true, false, "r").is_some());
        assert!(enforce_object_scope(&scoped("ws/1"), &GET, "ws/1", false, true, "r").is_some());
    }

    #[test]
    fn deny_unscoped_always_denies_a_sub_token() {
        assert!(deny_unscoped(&scoped("ws/1"), "r").is_some());
    }

    #[test]
    fn rate_limiter_admits_up_to_the_window_cap_then_refuses() {
        let rl = MintRateLimiter::new();
        for _ in 0..RATE_LIMIT_PER_WINDOW {
            assert!(rl.allow("alice"));
        }
        assert!(!rl.allow("alice"));
        // A different principal has its own independent budget.
        assert!(rl.allow("bob"));
    }

    /// L12: the rate limiter's map is HARD-bounded at [`RATE_MAP_SWEEP_THRESHOLD`]
    /// entries — flooding it with far more DISTINCT, single-shot principals
    /// (all within the same live window, so none are expiry-eligible yet;
    /// real-time expiry is covered by the window-rollover test above) never
    /// grows the map past the cap: once at capacity with nothing sweepable,
    /// `allow()` refuses admission rather than inserting an unbounded new
    /// entry (a harmless, self-correcting-next-window refusal, not a memory
    /// leak).
    #[test]
    fn rate_limiter_map_does_not_grow_unboundedly() {
        let rl = MintRateLimiter::new();
        // Each insert past the threshold rescans the whole map, so the overshoot stays small: 500
        // refused inserts past the bound prove it holds as well as 20,000 do, at 1/40 the cost.
        let inserts = RATE_MAP_SWEEP_THRESHOLD + 500;
        for i in 0..inserts {
            rl.allow(&format!("principal-{i}"));
        }
        let len = rl.0.lock().unwrap().len();
        // Exactly at the cap: more is a leak, fewer means the sweep evicted live entries.
        assert_eq!(len, RATE_MAP_SWEEP_THRESHOLD, "map is off the hard bound after {inserts} inserts");
        assert!(!rl.allow("principal-fresh"), "a new key at capacity must be refused");
    }

    fn secret() -> Vec<u8> {
        b"test-cors-secret".to_vec()
    }

    fn no_trusted() -> TrustedHeaders {
        TrustedHeaders::default()
    }

    #[test]
    fn null_origin_allowed_preflight_declares_authorization_and_read_method() {
        let mut req = axum::http::Request::builder()
            .method("OPTIONS")
            .header(
                axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .header(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .body(())
            .unwrap();
        let origin = axum::http::HeaderValue::from_static("null");
        let (parts, _) = std::mem::replace(&mut req, axum::http::Request::new(())).into_parts();
        assert!(null_origin_allowed(&origin, &parts, Some(&secret()), &no_trusted(), None));
    }

    /// H2 (part of): a preflight declaring a MUTATING follow-up method must
    /// NOT get the sub-token null-origin allowance — a v1 sub-token is
    /// read-only and this allowance exists only to serve a confined read to
    /// an opaque-origin frame.
    #[test]
    fn null_origin_allowed_preflight_rejects_mutating_method() {
        let mut req = axum::http::Request::builder()
            .method("OPTIONS")
            .header(
                axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization",
            )
            .header(axum::http::header::ACCESS_CONTROL_REQUEST_METHOD, "PUT")
            .body(())
            .unwrap();
        let origin = axum::http::HeaderValue::from_static("null");
        let (parts, _) = std::mem::replace(&mut req, axum::http::Request::new(())).into_parts();
        assert!(!null_origin_allowed(&origin, &parts, Some(&secret()), &no_trusted(), None));
    }

    #[test]
    fn null_origin_allowed_rejects_non_null_origin() {
        let req = axum::http::Request::builder()
            .method("GET")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let origin = axum::http::HeaderValue::from_static("https://evil.example");
        assert!(!null_origin_allowed(&origin, &parts, Some(&secret()), &no_trusted(), None));
    }

    /// H2 core fix: the actual request is granted the allowance ONLY for a
    /// bearer that genuinely, cryptographically verifies as a sub-token
    /// against the REAL configured secret — an ordinary bearer gets nothing
    /// (unchanged from before), and (the fix) neither does a token that is
    /// merely SHAPED like a sub-token (right claims, right `aud`) but signed
    /// with the wrong key. The pre-fix version of this test minted both
    /// tokens with a key CORS never checked at all ("irrelevant-to-cors") —
    /// that is exactly the bug.
    #[test]
    fn null_origin_allowed_actual_request_verifies_signature_not_just_shape() {
        let real_secret = secret();
        let genuine_sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": 9999999999u64}),
            &real_secret,
        );
        let ordinary_token = crate::auth::mint_hs256(
            &serde_json::json!({"sub": "a", "exp": 9999999999u64}),
            &real_secret,
        );
        // Right SHAPE (aud/prefix/exp all present), WRONG key — a forged/
        // stolen-shape token an attacker can construct without the secret.
        let bogus_signed_sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": 9999999999u64}),
            b"attacker-does-not-know-the-real-secret",
        );
        let origin = axum::http::HeaderValue::from_static("null");

        let mk = |token: &str| {
            let req = axum::http::Request::builder()
                .method("GET")
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(())
                .unwrap();
            req.into_parts().0
        };

        assert!(
            null_origin_allowed(&origin, &mk(&genuine_sub_token), Some(&real_secret), &no_trusted(), None),
            "a genuinely-signed sub-token is allowed"
        );
        assert!(
            !null_origin_allowed(&origin, &mk(&ordinary_token), Some(&real_secret), &no_trusted(), None),
            "an ordinary bearer is never allowed"
        );
        assert!(
            !null_origin_allowed(&origin, &mk(&bogus_signed_sub_token), Some(&real_secret), &no_trusted(), None),
            "H2: a sub-token-SHAPED bearer signed with the WRONG key must be refused, not just peeked at"
        );
    }

    /// A sub-token the verifier refuses (no `exp`, or a lifetime over the cap) gets no null-origin
    /// allowance either: CORS must not extend to a bearer the real request will answer 401.
    #[test]
    fn null_origin_allowed_refuses_an_expless_or_over_cap_sub_token() {
        let real_secret = secret();
        let now = crate::store::now_unix();
        let sub = |claims: serde_json::Value| crate::auth::mint_hs256(&claims, &real_secret);
        let within = sub(serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": now + 300}));
        let no_exp = sub(serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x"}));
        let over_cap = sub(serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": now + 7200}));
        let origin = axum::http::HeaderValue::from_static("null");
        let mk = |token: &str| {
            axum::http::Request::builder()
                .method("GET")
                .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                .body(())
                .unwrap()
                .into_parts()
                .0
        };
        assert!(
            null_origin_allowed(&origin, &mk(&within), Some(&real_secret), &no_trusted(), Some(3600)),
            "control: a within-cap sub-token keeps the allowance"
        );
        assert!(
            !null_origin_allowed(&origin, &mk(&no_exp), Some(&real_secret), &no_trusted(), None),
            "an exp-less sub-token never gets the allowance, cap or no cap"
        );
        assert!(
            !null_origin_allowed(&origin, &mk(&over_cap), Some(&real_secret), &no_trusted(), Some(3600)),
            "an over-cap sub-token gets none"
        );
        assert!(
            null_origin_allowed(&origin, &mk(&over_cap), Some(&real_secret), &no_trusted(), None),
            "control: the same token with the cap off keeps it"
        );
    }

    /// H2 residual fix: even a GENUINELY-signed sub-token gets NO null-origin
    /// allowance when this exact request also carries a configured trusted
    /// forwarded-identity header — because `authenticate_request`'s real
    /// identity chain resolves TRUSTED HEADERS before the bearer, ignoring
    /// the sub-token bearer entirely and serving the request as the
    /// FULL-AUTHORITY ambient principal. Extending CORS for the bearer in
    /// that case would let a null-origin frame read a full-authority
    /// response merely by attaching a sub-token-shaped Authorization header
    /// alongside ambient trusted-header auth it doesn't even need to forge.
    #[test]
    fn null_origin_allowed_actual_request_refused_when_trusted_headers_would_win() {
        let real_secret = secret();
        let genuine_sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": 9999999999u64}),
            &real_secret,
        );
        let trusted = TrustedHeaders { subject_header: Some("x-forwarded-user".into()), ..Default::default() };
        let req = axum::http::Request::builder()
            .method("GET")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {genuine_sub_token}"))
            .header("x-forwarded-user", "ambient-admin")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let origin = axum::http::HeaderValue::from_static("null");
        assert!(
            !null_origin_allowed(&origin, &parts, Some(&real_secret), &trusted, None),
            "ambient trusted-header identity would win server-side; CORS must not open for the bearer"
        );
        // Sanity: with NO trusted header on the request (feature configured,
        // but this request doesn't carry it), the bearer alone still governs
        // and the allowance is granted normally.
        let req2 = axum::http::Request::builder()
            .method("GET")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {genuine_sub_token}"))
            .body(())
            .unwrap();
        let (parts2, _) = req2.into_parts();
        assert!(null_origin_allowed(&origin, &parts2, Some(&real_secret), &trusted, None));
    }

    #[test]
    fn null_origin_allowed_actual_request_rejects_mutating_method() {
        let real_secret = secret();
        let genuine_sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x", "exp": 9999999999u64}),
            &real_secret,
        );
        let req = axum::http::Request::builder()
            .method("PUT")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {genuine_sub_token}"))
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let origin = axum::http::HeaderValue::from_static("null");
        assert!(!null_origin_allowed(&origin, &parts, Some(&real_secret), &no_trusted(), None));
    }

    #[test]
    fn null_origin_allowed_actual_request_with_no_secret_configured_refuses() {
        let req = axum::http::Request::builder()
            .method("GET")
            .header(axum::http::header::AUTHORIZATION, "Bearer whatever")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let origin = axum::http::HeaderValue::from_static("null");
        assert!(!null_origin_allowed(&origin, &parts, None, &no_trusted(), None));
    }
}
