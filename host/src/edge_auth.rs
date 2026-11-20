//! Request authentication: the identity chain, anonymous-mutation refusal, and the pre-permit budget
//! classifier (ADR-0170).

use crate::*;

/// Authenticate a request, returning the caller principal or a 401 response.
///
/// An ordered identity chain (ADR-0026), first non-anonymous source wins:
/// 1. a trusted forwarded-identity header set by a perimeter proxy (Phase 1, no
///    crypto);
/// 2. a cryptographically-verified OIDC/JWKS bearer JWT (Phase 2), if configured;
/// 3. an `Authorization: Bearer` HS256 token;
/// 4. anonymous.
///
/// The trusted path never errors — an absent/empty header falls through. OIDC,
/// when configured, owns its header on *success*; on failure it **falls through**
/// to the HS256 path so an HS256 service token on the same header still
/// authenticates (and a genuinely-bad token then yields a 401 there or via the
/// no-secret path — a present-but-invalid token never silently becomes anonymous).
///
/// `async` because the OIDC step may wait on a JWKS fetch, which it does without blocking the
/// reactor or holding a blocking-pool thread.
/// ADR-0100 D4: records onto whatever `restact.auth` span is already
/// CURRENT, rather than minting its own — this function is shared by every
/// authenticated call site. The span itself is
/// NOT always minted by [`handle_v1`] specifically — most call sites mint
/// theirs through [`authenticate_in_span`] below, and a handful that predate
/// that helper (`handle_v1`, `list_objects_handler`, `upload_module`, and
/// the async-operations listing/poll/cancel handlers) mint their own by
/// hand around a direct call to this function instead; MCP's `call_tool`
/// also calls this function directly, under `restact.mcp.call_tool` (never
/// `restact.auth`). Either way, exactly one `restact.auth` span exists per
/// request by the time this function records onto it — enforced by
/// `spans_tests.rs`'s
/// `no_authenticate_request_call_outside_the_helper_the_ad_hoc_wrappers_
/// and_mcp` structural pin, not by this doc comment.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
pub(crate) async fn authenticate_request(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<delegation::Delegation>), Response> {
    let result = authenticate_request_inner(state, headers).await;
    let span = tracing::Span::current();
    match &result {
        Ok((principal, mechanism, deleg)) => {
            telemetry::facade::record_auth_success(&span, principal, *mechanism, deleg.as_ref());
            // D4/D8 (orchestrator ruling): `restact.agent.turn_id` from
            // `X-Restact-Turn-Id`, non-anonymous principals only.
            let raw = headers
                .get(telemetry::facade::TURN_ID_HEADER)
                .and_then(|v| v.to_str().ok());
            telemetry::facade::record_turn_id(&span, principal, raw);
            // `restact.auth.decisions` (D5, §6-5): ONLY when a credential was
            // actually presented — an anonymous request never increments
            // this metric (the ruling: "there is no `anonymous` value").
            if mechanism.is_some() {
                telemetry::facade::record_auth_decision(*mechanism, "ok");
            }
        }
        // A REJECTED authentication still gets
        // `restact.auth.outcome=rejected` — no longer an empty span. A
        // rejection only ever happens when a credential WAS presented (a
        // fully anonymous request always falls through to `Ok`), so this arm
        // always counts — never gated on `mechanism`, which doesn't exist here.
        Err(_) => {
            telemetry::facade::record_auth_rejected(&span);
            telemetry::facade::record_auth_decision(None, "rejected");
        }
    }
    result.map(|(p, _, d)| (p, d))
}

/// ADR-0100 D4: the ONE facade helper for a call site
/// that authenticates with no dedicated `restact.auth` span already wrapping
/// it. `/admin/reset`, checkpoint restore, the sub-token mint, the three
/// `/v1/schedules*`/`/v1/subscriptions*` handlers, and every
/// embedder-registered custom route route through this instead of calling
/// `authenticate_request` directly. This is NOT
/// the only path onto a `restact.auth` span, and getting one is not
/// enforced "by construction" merely by this function existing — a call
/// site may still mint its own span by hand and call `authenticate_request`
/// directly instead. `handle_v1`, `list_objects_handler`, `upload_module`,
/// and the async-operations listing/poll/cancel handlers do exactly that
/// (they predate this helper); MCP's `call_tool` calls
/// `authenticate_request` directly too, under
/// `restact.mcp.call_tool` (it cannot use this helper — its call runs from
/// inside the `rmcp` SDK's own tool-call dispatch, already current under
/// that span, so D4 documents that span as MCP's auth span instead of
/// minting a second one). What actually closes the gap is a structural pin,
/// `spans_tests.rs`'s `no_authenticate_request_call_outside_the_helper_the_
/// ad_hoc_wrappers_and_mcp`: any NEW direct call to `authenticate_request`
/// outside its fixed allowlist fails that test, so a new authenticating
/// call site belongs here instead.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
pub(crate) async fn authenticate_in_span(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<delegation::Delegation>), Response> {
    use tracing::Instrument as _;
    let auth_span = telemetry::facade::auth_span();
    async { authenticate_request(state, headers).await }
        .instrument(auth_span)
        .await
}

/// [`budget_class`] mirrors this order for the anonymous shares; a new mechanism or a new refusal
/// here belongs there too, or the classifier is more generous than the chain (ADR-0170).
///
/// [`authenticate_request`]'s body, additionally returning WHICH mechanism
/// (if any) produced the principal — `None` for anonymous (D4: "there is no
/// `anonymous` mechanism value") — so the wrapper above can record
/// `restact.auth.mechanism` on the `restact.auth` span only when a
/// credential was actually presented.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
pub(crate) async fn authenticate_request_inner(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(Principal, Option<&'static str>, Option<delegation::Delegation>), Response> {
    // The HS256 bearer token, if the `Authorization` header carries one. MIN-5:
    // the `Bearer` auth-scheme is case-insensitive (RFC 9110 §11.1), so match it
    // that way rather than only `Bearer `/`bearer `.
    let token = bearer_token(headers);
    if let Some(p) = auth::principal_from_trusted_headers(headers, &state.trusted_headers) {
        // ADR-0109 D4: a trusted identity header together with a bearer that
        // names the delegated audience is refused. Otherwise the proxy's
        // identity would win and the request would run with none of the grant's
        // bounds, silently. Reading `aud` unverified is safe: it only refuses.
        if token.is_some_and(auth::names_delegated_aud) {
            return Err(problem(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "a delegated token may not accompany a trusted identity header".into(),
                "",
            ));
        }
        return reserve_subject(state, p, "trusted-header", D8_DETAIL_TRUSTED_HEADER).map(|p| (p, Some("trusted-header"), None));
    }
    if let Some(verifier) = &state.oidc {
        if let Some(token) = verifier.extract_bearer(headers) {
            let verifier = verifier.clone();
            let now = store::now_unix();
            // A key the host lacks waits on the async side for the fetch already running, so it holds
            // no blocking thread and stops when the request does.
            match verifier.verify_async(token, now).await {
                Ok(Ok(p)) => return reserve_subject(state, p, "oidc", D8_DETAIL_OIDC).map(|p| (p, Some("oidc"), None)),
                // The host cannot decide the token yet: never a fall-through to HS256 or anonymous, and
                // no log line per request (the access log records the 503).
                Ok(Err(oidc::OidcError::KeysBusy)) => {
                    let mut resp = problem(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "unavailable",
                        "the server is fetching its identity provider's keys; retry later".into(),
                        "",
                    );
                    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
                    return Err(resp);
                }
                Ok(Err(e)) => {
                    // MOD-A1: fail CLOSED. A token that WAS an OIDC token but failed
                    // verification (bad signature, expired, wrong audience, unknown
                    // kid, JWKS unavailable, …) is a `401` — NOT a fall-through to
                    // anonymous, which would silently downgrade an authenticated
                    // request to unauthenticated. Only the benign "wasn't an OIDC
                    // token" case (e.g. an HS256 service token on the same header)
                    // falls through, so HS256 can still try it. (`OidcError` Display
                    // carries no token internals.)
                    if !e.is_benign_fallthrough() {
                        tracing::warn!(
                            target: telemetry::facade::TARGET_AUTH,
                            "auth: OIDC rejected token: {e}"
                        );
                        return Err(problem(
                            StatusCode::UNAUTHORIZED,
                            "unauthorized",
                            if matches!(e, oidc::OidcError::DelegatedAudience) {
                                "delegated tokens are not accepted by this server".into()
                            } else {
                                "OIDC token verification failed".into()
                            },
                            "",
                        ));
                    }
                }
                Err(join) => {
                    return Err(problem(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal",
                        format!("auth task failed: {join}"),
                        "",
                    ))
                }
            }
        }
    }
    let mechanism = token.is_some().then_some("hs256");
    // ADR-0109 D4: a token this host issued through the exchange is a delegated
    // credential, recognised only where the host has delegation live (ADR-0109 D12).
    // Everything else, including a delegated token on a host without it, takes
    // the ordinary path, which refuses the delegated audience `401`.
    if delegation_recognised() {
        if let (Some(tok), Some(secret)) = (token, state.jwt_secret.as_deref()) {
            if let Some(dc) = auth::verified_delegated_claims(tok, secret, store::now_unix(), state.jwt_max_ttl) {
                let (p, d) = delegated_principal(state, dc).await?;
                return Ok((p, mechanism, Some(d)));
            }
        }
    }
    match auth::authenticate(token, state.jwt_secret.as_deref(), store::now_unix(), state.jwt_max_ttl) {
        Ok(p) => reserve_subject(state, p, "hs256", D8_DETAIL_HS256).map(|p| (p, mechanism, None)),
        Err(AuthError::InvalidToken(m)) => Err(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            format!("invalid bearer token: {m}"),
            "",
        )),
    }
}

/// The subject rules, applied to every ORDINARY authentication path (trusted header,
/// OIDC, HS256 bearer including the path-scoped sub-token). Host rules apply on every
/// path: the exact subject `anonymous` (restact#276), the `client:` prefix while
/// delegation is live ([`client_subjects_reserved`], ADR-0109 D8) and any control
/// character. The external rules (a reserved prefix, a format character, `:`, whitespace)
/// apply only to the trusted header and OIDC; see [`auth::SubjectRules::classify`]. The
/// `client:` prefix is never applied to the delegated principal, whose subject is the
/// grant's; `anonymous` is (see `delegated_principal`). A refusal is the ordinary
/// invalid-credential problem and does not say why, so no rule is an oracle.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn reserve_subject(state: &AppState, p: Principal, mechanism: &'static str, detail: &str) -> Result<Principal, Response> {
    let Some(sub) = p.subject.as_deref() else { return Ok(p) };
    if let Some(class) = state.subject_rules.classify(sub, mechanism, client_subjects_reserved()) {
        // One operator-visible line naming the mechanism and the rule class, never the
        // subject, the matched prefix or a token byte, so the log is no oracle either.
        tracing::warn!(target: telemetry::facade::TARGET_AUTH, "{}", auth::SubjectRules::refusal_log(mechanism, class));
        return Err(problem(StatusCode::UNAUTHORIZED, "unauthorized", detail.into(), ""));
    }
    Ok(p)
}

/// The host's encoding of the anonymous identity, which no credential may carry.
const ANONYMOUS_SUBJECT: &str = "anonymous";

// The `detail` of each D8 refusal is byte-identical to the invalid-credential `401` the
// SAME path already answers, so the refusal is no oracle for the reservation: the HS256
// forged-signature `401` (`auth::verify_hs256`) and the OIDC verification `401`. The
// trusted-header path has no invalid-credential `401` (the proxy's value is taken at
// face value and no bearer was sent), so it gets the plain refusal that names none.
const D8_DETAIL_HS256: &str = "invalid bearer token: signature mismatch";
const D8_DETAIL_OIDC: &str = "OIDC token verification failed";
const D8_DETAIL_TRUSTED_HEADER: &str = "the credential is not accepted";

/// Is the `client:` subject reservation (ADR-0109 D8) in force for the current call?
/// It is when the serving router recognises delegation, and also, FAILING CLOSED, when
/// no router scope is present (an authenticating call on a task spawned outside the
/// router layer): [`delegation_recognised`] reads `false` there, which is the refusing
/// default for delegated tokens but would be a fail-open here.
fn client_subjects_reserved() -> bool {
    DELEGATION_RECOGNISED.try_with(|v| *v).unwrap_or(true)
}

/// The bearer token of an `Authorization` header (MIN-5: the `Bearer` auth-scheme
/// is case-insensitive, RFC 9110 §11.1).
pub(crate) fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            let (scheme, rest) = s.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then_some(rest)
        })
}

/// ADR-0109 D4, per request: load the grant the verified delegated token names,
/// check that it is live with a recorded exchange and that its subject and actor
/// are the token's, and build the delegated principal from the stored snapshot.
/// Every refusal is the same `401 unauthorized`. Nothing is cached, so a revoke,
/// an expiry, a `PATCH` or a lost exchange record is visible on the next request
/// (`revocationLatencySeconds` is 0), and the token's own claims never reach a
/// matcher.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn delegated_principal(
    state: &AppState,
    dc: auth::DelegatedClaims,
) -> Result<(Principal, delegation::Delegation), Response> {
    let unauthorized = || {
        problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid bearer token: the delegation is not valid".into(),
            "",
        )
    };
    let (Some(sub), Some(act), Some(gid)) = (dc.sub, dc.act_sub, dc.grant) else {
        return Err(unauthorized());
    };
    let store = state.store.clone();
    let loaded = tokio::task::spawn_blocking(move || store.grant(&gid))
        .await
        .map_err(|e| {
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                format!("auth task failed: {e}"),
                "",
            )
        })?
        .map_err(|e| {
            tracing::warn!(target: telemetry::facade::TARGET_STORE, "delegation: grant read: {e}");
            problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "grant store unavailable".into(),
                "",
            )
        })?;
    let Some(g) = loaded else {
        return Err(unauthorized());
    };
    // restact#276: a grant whose subject is the reserved `anonymous` (e.g. a legacy or
    // directly stored record) never yields a delegated principal either.
    if !g.binds_its_actor(store::now_unix()) || g.subject != sub || g.actor_id() != act || g.subject == ANONYMOUS_SUBJECT {
        return Err(unauthorized());
    }
    let principal = Principal {
        subject: Some(g.subject.clone()),
        scopes: g.snapshot.scopes.clone(),
        roles: g.snapshot.roles.clone(),
        groups: g.snapshot.groups.clone(),
        claims: g.snapshot.claims.clone(),
        sub_scope: None,
    };
    let d = delegation::Delegation {
        actor: act,
        grant: g.id.clone(),
        read_only: g.read_only,
    };
    Ok((principal, d))
}

/// M3: on a server with authentication configured, an ANONYMOUS caller may not
/// MUTATE. Otherwise the unauthenticated attacker matches the `owner` matcher of
/// anonymously-owned / bootstrapped resources (the default `$policy`/verb-policy is
/// owner-write) and can seize them — e.g. replace `docs:renderHTML`'s code, or
/// PUT/DELETE any anonymously-uploaded resource. Returns a `401` to short-circuit a
/// mutating method (`POST`/`PUT`/`PATCH`/`DELETE`); reads (`GET`/`OPTIONS`/`HEAD`)
/// are always allowed, and with no auth configured the deployment is intentionally
/// open so anonymous may write. Apply right after `authenticate_request` on every
/// mutating path (`handle_v1`'s data-plane and verb branches, module upload).
pub(crate) fn deny_anonymous_mutation(
    state: &AppState,
    principal: &Principal,
    method: &Method,
) -> Option<Response> {
    let mutating = matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    );
    if mutating && state.is_anonymous_under_auth(principal) {
        return Some(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to mutate on this server".into(),
            "/v1",
        ));
    }
    None
}

/// A caller the classifier verified: the subject, and for a delegated token the actor (`act.sub`).
#[derive(Clone, Debug)]
pub(crate) struct Verified {
    pub(crate) subject: String,
    pub(crate) actor: Option<String>,
}

/// Which request-body and slot shares a request counts against (ADR-0170 D3): `Some` only when
/// [`authenticate_request_inner`] would authenticate the same non-anonymous principal, with no
/// `sub_scope`; everything else, errors included, is anonymous. It mirrors the chain's order and
/// reads no store and records nothing, so a delegated token whose grant was revoked keeps its
/// subject here until it expires, and the handler still answers `401`.
pub(crate) async fn budget_class(state: &AppState, headers: &HeaderMap) -> Option<Verified> {
    let token = bearer_token(headers);
    if let Some(p) = auth::principal_from_trusted_headers(headers, &state.trusted_headers) {
        if token.is_some_and(auth::names_delegated_aud) {
            return None;
        }
        return budget_class_subject(state, p, "trusted-header");
    }
    if let Some(verifier) = &state.oidc {
        if let Some(token) = verifier.extract_bearer(headers) {
            let verifier = verifier.clone();
            let now = store::now_unix();
            let for_refresh = verifier.clone();
            let tok = token.clone();
            match tokio::task::spawn_blocking(move || verifier.verify_cached(&token, now)).await {
                Ok(Ok(p)) => return budget_class_subject(state, p, "oidc"),
                Ok(Err(crate::oidc::OidcError::UnknownKid)) => {
                    // This request stays anonymous; the next one finds the key.
                    for_refresh.refresh_detached(&tok, now);
                    return None;
                }
                Ok(Err(e)) if !e.is_benign_fallthrough() => return None,
                Ok(Err(_)) => {}
                Err(_) => return None,
            }
        }
    }
    let secret = state.jwt_secret.as_deref();
    if delegation_recognised() {
        if let (Some(tok), Some(secret)) = (token, secret) {
            if let Some(dc) = auth::verified_delegated_claims(tok, secret, store::now_unix(), state.jwt_max_ttl) {
                return budget_class_delegated(dc);
            }
        }
    }
    let p = auth::authenticate(token, secret, store::now_unix(), state.jwt_max_ttl).ok()?;
    budget_class_subject(state, p, "hs256")
}

/// An ordinary principal passes the same subject rules as the chain's `reserve_subject`.
fn budget_class_subject(state: &AppState, p: Principal, mechanism: &'static str) -> Option<Verified> {
    let sub = p.subject.as_deref()?;
    if p.sub_scope.is_some() || state.subject_rules.classify(sub, mechanism, client_subjects_reserved()).is_some() {
        return None;
    }
    Some(Verified { subject: sub.to_string(), actor: None })
}

/// A verified delegated token with all three claims and a subject other than `anonymous`, the
/// shape `delegated_principal` accepts before it reads the grant.
fn budget_class_delegated(dc: auth::DelegatedClaims) -> Option<Verified> {
    let (Some(sub), Some(act), Some(_grant)) = (dc.sub, dc.act_sub, dc.grant) else { return None };
    (sub != ANONYMOUS_SUBJECT).then_some(Verified { subject: sub, actor: Some(act) })
}
