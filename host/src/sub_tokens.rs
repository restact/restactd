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
//! **Enforcement scope (a deliberate, conservative v1 choice — see the PR/task
//! report for the full reasoning).** The ADR's D4 is phrased generally ("the
//! policy evaluation path, and every gate that consults it"); implementing that
//! literally would mean threading an object path into `policy.rs`'s matcher
//! evaluation, touched from every one of its many call sites — a large,
//! `policy.rs`-wide refactor for a brand-new, single-consumer credential. This
//! implementation instead adds a deny-only PRE-GATE at every top-level HTTP
//! handler that authenticates a caller (the same idiom `deny_anonymous_mutation`
//! already uses in `lib.rs`), which can only ever turn an allow into a deny:
//!
//! - [`enforce_object_scope`]: the two `/v1/{*path}` branches in `handle_v1`
//!   (bare-object data plane + verb invocation/management) — GET only, and only
//!   within the scope's prefix.
//! - [`deny_unscoped`]: every OTHER authenticated surface (`POST /v1/modules`,
//!   `GET /v1` collection listing, `/operations*`, `/admin/*`,
//!   `/v1/schedules*`, `/v1/subscriptions*`) — refused outright for a
//!   sub-scoped principal, since none of them are addressed by an object-path
//!   prefix a sub-token could be meaningfully confined to, and several are
//!   mutating (schedule/subscription registration would otherwise let a
//!   leaked sub-token cause a LATER mutation running as the full-authority
//!   registrant — `wasm_exec::registrant_principal` reconstructs a registrant
//!   principal from just the stored owner subject, with no scope memory).
//!
//! Verb EXECUTION (`GET`/`POST :verb`) is treated identically to a bare-object
//! read for GATING purposes (method-based: GET passes the prefix check, POST is
//! denied) — the ADR's D4 does not separately name "execute" among its denied
//! actions, and GET-dispatches-to-function / POST-dispatches-to-action is
//! REST/ACT's own foundational method convention, so gating on HTTP method
//! alone is the natural reading. This is flagged explicitly because the ADR
//! text does not resolve it in so many words.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;

use crate::app_state::AppState;
use crate::auth::{Principal, SUBTOKEN_AUD};
use crate::http_util::{options_response, problem};
use std::sync::Arc;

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

/// Deny-only pre-gate (ADR-0092 D4) for the object-addressed `/v1/{*path}`
/// surface (bare-object data plane + verb invocation/management). `None` for an
/// ordinary principal (unaffected — this can only ever turn an allow into a
/// deny, never the reverse); for a sub-scoped principal, `Some(403)` unless
/// `is_read` (the caller's HTTP-method classification — GET only, see the
/// module doc's "verb execution" note) AND `object_path` is within the scope's
/// prefix (a plain byte `starts_with`, mirroring `Executor::query_objects`'s
/// existing prefix semantics — not segment-boundary-aware).
pub(crate) fn enforce_object_scope(
    principal: &Principal,
    is_read: bool,
    object_path: &str,
    route_for_problem: &str,
) -> Option<Response> {
    let scope = principal.sub_scope.as_ref()?;
    if !is_read {
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            "a path-scoped sub-token is read-only".into(),
            route_for_problem,
        ));
    }
    if !object_path.starts_with(scope.prefix.as_str()) {
        return Some(problem(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!("path is outside the sub-token's scope '{}'", scope.prefix),
            route_for_problem,
        ));
    }
    None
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
    let principal = match crate::authenticate_request(&state, &headers).await {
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
    // D5: a sub-token may not mint a further sub-token (scope-laundering /
    // depth-attack foreclosure) — the mint is a non-read action, so this is
    // also what `deny_unscoped` would say; stated explicitly per the ADR text.
    if let Some(resp) = deny_unscoped(&principal, ROUTE) {
        return resp;
    }
    let req: MintRequest = match serde_json::from_slice(&body) {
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
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "no HS256 issuer configured; sub-tokens cannot be minted".into(),
                ROUTE,
            )
        }
    };
    // D2's load-bearing attenuation check: can the CALLER itself read `prefix`,
    // against LIVE policy (the same read gate the data plane uses:
    // `Executor::object_get`, which returns `None` for absent-OR-denied,
    // indistinguishable — the same fail-closed shape `GET /v1/<path>` itself
    // exhibits). Synchronous FsStore I/O, so run it off the reactor.
    let st = state.clone();
    let (p2, prefix2) = (principal.clone(), prefix.clone());
    let readable = tokio::task::spawn_blocking(move || st.exec.object_get(&prefix2, &p2).is_some())
        .await
        .unwrap_or(false);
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

pub(crate) async fn options_mint_sub_token() -> Response {
    options_response(&["POST", "OPTIONS"])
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
    pub(crate) fn allow(&self, principal: &str) -> bool {
        let mut map = match self.0.lock() {
            Ok(g) => g,
            // A poisoned lock (a prior panic while held) fails CLOSED — refuse
            // rather than risk an unbounded mint rate from a corrupted tally.
            Err(_) => return false,
        };
        let now = Instant::now();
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
/// **A structural limitation, not a choice**: for a CORS PREFLIGHT (`OPTIONS`),
/// the Fetch spec never sends the real request's `Authorization` VALUE — only
/// `Access-Control-Request-Headers` DECLARING that the follow-up will carry one.
/// The preflight branch below is therefore the closest observable proxy for "a
/// sub-token is coming", not a cryptographic check. The actual (non-preflight)
/// request CAN be inspected precisely — `peek_aud` reads the (unverified) `aud`
/// claim. Either way, CORS decides only whether a BROWSER lets page JS read the
/// response; it grants no server-side authority. A forged/expired/wrong-secret
/// token still gets a `401`/`403` from `authenticate_request` +
/// [`enforce_object_scope`]/[`deny_unscoped`] regardless of what CORS decided —
/// exactly the existing `cors_layer` rationale ("CORS only governs whether a
/// browser lets the page read the response").
pub(crate) fn null_origin_allowed(
    origin: &axum::http::HeaderValue,
    parts: &axum::http::request::Parts,
) -> bool {
    if origin.as_bytes() != b"null" {
        return false;
    }
    if let Some(acrh) = parts
        .headers
        .get(axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS)
    {
        if let Ok(s) = acrh.to_str() {
            if s.split(',')
                .any(|h| h.trim().eq_ignore_ascii_case("authorization"))
            {
                return true;
            }
        }
    }
    parts
        .headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let (scheme, rest) = s.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest)
        })
        .and_then(crate::auth::peek_aud)
        .as_deref()
        == Some(SUBTOKEN_AUD)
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

    #[test]
    fn ordinary_principal_is_never_gated() {
        assert!(enforce_object_scope(&ordinary(), true, "anything", "r").is_none());
        assert!(enforce_object_scope(&ordinary(), false, "anything", "r").is_none());
        assert!(deny_unscoped(&ordinary(), "r").is_none());
    }

    #[test]
    fn sub_scope_denies_non_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), false, "ws/1", "r").is_some());
    }

    #[test]
    fn sub_scope_denies_out_of_prefix_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), true, "ws/2", "r").is_some());
        assert!(enforce_object_scope(&scoped("ws/1"), true, "other", "r").is_some());
    }

    #[test]
    fn sub_scope_allows_in_prefix_read() {
        assert!(enforce_object_scope(&scoped("ws/1"), true, "ws/1", "r").is_none());
        assert!(enforce_object_scope(&scoped("ws/1"), true, "ws/1/pages/2", "r").is_none());
        // Exact byte-prefix semantics (mirrors `query_objects`), NOT
        // segment-boundary-aware — documented, not accidental.
        assert!(enforce_object_scope(&scoped("ws/1"), true, "ws/10", "r").is_none());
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

    #[test]
    fn null_origin_allowed_preflight_declares_authorization() {
        let mut req = axum::http::Request::builder()
            .method("OPTIONS")
            .header(
                axum::http::header::ACCESS_CONTROL_REQUEST_HEADERS,
                "authorization,content-type",
            )
            .body(())
            .unwrap();
        let origin = axum::http::HeaderValue::from_static("null");
        let (parts, _) = std::mem::replace(&mut req, axum::http::Request::new(())).into_parts();
        assert!(null_origin_allowed(&origin, &parts));
    }

    #[test]
    fn null_origin_allowed_rejects_non_null_origin() {
        let req = axum::http::Request::builder()
            .method("GET")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        let origin = axum::http::HeaderValue::from_static("https://evil.example");
        assert!(!null_origin_allowed(&origin, &parts));
    }

    #[test]
    fn null_origin_allowed_actual_request_checks_aud() {
        let secret = b"k";
        let sub_token = crate::auth::mint_hs256(
            &serde_json::json!({"aud": SUBTOKEN_AUD, "sub": "a", "prefix": "x"}),
            secret,
        );
        let ordinary_token = crate::auth::mint_hs256(&serde_json::json!({"sub": "a"}), secret);
        let origin = axum::http::HeaderValue::from_static("null");

        let req = axum::http::Request::builder()
            .method("GET")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {sub_token}"),
            )
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert!(null_origin_allowed(&origin, &parts));

        let req2 = axum::http::Request::builder()
            .method("GET")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {ordinary_token}"),
            )
            .body(())
            .unwrap();
        let (parts2, _) = req2.into_parts();
        assert!(!null_origin_allowed(&origin, &parts2));
    }
}
