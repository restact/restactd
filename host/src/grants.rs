//! Delegation grants API (ADR-0109 D1/D2): `/act/tokens/grants`.
//!
//! A **grant** is a durable, server-held record: one principal (the subject)
//! lets one actor act for them, within bounds. This module is the subject's
//! management surface (create, list, read, renew/edit, revoke). It also serves the
//! RFC 8693 exchange (D3), which mints the delegated token, and the client-actor
//! code redemption (D8), which issues a client's grant secret (its `actor_token`).
//! Recognising the delegated token (D4) and enforcing its bounds (D5) live in
//! `auth.rs` and `delegation.rs`.
//!
//! **Unadvertised.** While a server does not advertise `delegated-tokens` (D12), the
//! router mounts [`dark_routes`]: every method on the grants paths and
//! on `/act/tokens/exchange` answers `404`, the same problem a path that does
//! not exist answers. [`live_routes`] is mounted when delegation is live
//! (`delegation_live`), and by the test-only [`test_router`].
//!
//! **The one rule for every response:** it carries `Cache-Control: no-store`,
//! and it is built field by field by [`wire`], never by serialising the stored
//! record, so `snapshot`, `secret_hash` and a pending client's `code_challenge`
//! cannot reach the wire by a handler forgetting to omit them.

use std::sync::{Arc, LazyLock};

use axum::body::Body;
use axum::extract::{ConnectInfo, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::any;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::http_util::{json_response, options_response, problem, problem_value, ItemId};
use crate::store::{now_unix, GrantActor, GrantRecord, GrantSnapshot, PendingCode, SecretRotation};

/// `grantTtl.defaultSeconds` (D12 reference value): one hour.
pub(crate) const GRANT_TTL_DEFAULT_SECS: u64 = 3600;
/// `grantTtl.maxSeconds` (D12 reference value): 30 days. A request above it is
/// clamped, never refused (D2).
pub(crate) const GRANT_TTL_MAX_SECS: u64 = 2_592_000;
/// The per-subject cap on LIVE grants (D2: "a per-subject cap on live grants
/// gives `429` `quota`"). A host constant, like the sub-token mint budget. The
/// check is read-then-write, so concurrent creations can overshoot it by the
/// number in flight; it bounds growth, it is not an exact ledger.
const MAX_LIVE_GRANTS_PER_SUBJECT: usize = 200;
/// Expired records one grant creation may remove (I1): above the write rate
/// limit, so a subject's dead records cannot outgrow the pruning.
const PRUNE_PER_WRITE: usize = 50;
/// `label` is at most 200 characters (D1).
const LABEL_MAX_CHARS: usize = 200;
/// A subject string longer than this is not a subject this host would mint.
const ACTOR_MAX_CHARS: usize = 512;
const PAGE_SIZE_DEFAULT: usize = 50;
const PAGE_SIZE_MAX: usize = 200;
/// The route name `problem()` reports; no `:` so `restact_verb` is empty.
const ROUTE: &str = "tokens/grants";

// ---- routing ------------------------------------------------------------

/// The live grants routes (D2). Mounted when delegation is live, and by [`test_router`].
pub(crate) fn live_routes(state: &Arc<AppState>) -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    // The fallback 405 and the refusal of an unreadable id are `no-store` too (D2).
    let no_store = axum::middleware::map_response(|r: Response| async move { ns(r) });
    let router = axum::Router::new()
        .route(
            "/act/tokens/grants",
            post(create_grant).get(list_grants).options(options_collection).fallback(collection_not_allowed),
        )
        // The exchange (D3) and the client-actor redeem (D8). The static
        // `redeem` segment wins over `{id}`.
        .route("/act/tokens/exchange", post(exchange).options(options_post).fallback(post_not_allowed))
        .route("/act/tokens/grants/redeem", post(redeem).options(options_post).fallback(post_not_allowed))
        .layer(no_store.clone());
    let items = get(get_grant).patch(patch_grant).delete(delete_grant).options(options_item).fallback(item_not_allowed);
    crate::server::dispatch::with_item_route(router, state, "/act/tokens/grants/{id}", items.layer(no_store))
}

/// The most entries `restact_bound_by` holds.
pub(crate) const BOUND_BY_MAX: usize = 16;
// A refusal to a bound actor always names at least one grant.
const _: () = assert!(BOUND_BY_MAX >= 1);

/// One `restact_bound_by` entry. These two members are all a refusal may carry of a grant.
#[derive(serde::Serialize)]
pub(crate) struct BoundBy {
    id: String,
    expires_at: u64,
}

/// The grants that bind `subject` by D7: the LIVE ones it has EXCHANGED as actor (ADR-0109
/// E1), so empty means not bound.
/// The one predicate of the grants `POST` / `PATCH` and sub-token mint refusals.
pub(crate) fn binding_grants(
    store: &dyn crate::store::Store,
    subject: &str,
    now: u64,
) -> std::io::Result<Vec<BoundBy>> {
    let mut bound = store.exchanged_grants_for_actor(subject)?;
    bound.retain(|g| g.binds_its_actor(now));
    Ok(bound_by_entries(bound))
}

/// Latest expiry first, then id, so a list cut at [`BOUND_BY_MAX`] still shows when the caller is
/// free at the earliest. It does not rely on the store's order.
pub(crate) fn bound_by_entries(grants: Vec<GrantRecord>) -> Vec<BoundBy> {
    let mut entries: Vec<BoundBy> =
        grants.into_iter().map(|g| BoundBy { id: g.id, expires_at: g.expires_at }).collect();
    entries.sort_by(|a, b| b.expires_at.cmp(&a.expires_at).then_with(|| a.id.cmp(&b.id)));
    entries.truncate(BOUND_BY_MAX);
    entries
}

/// The D7 refusal to a bound actor, naming its grants in `restact_bound_by`. `no-store`: it holds grant ids.
pub(crate) fn bound_actor_refusal(detail: &str, bound: &[BoundBy], route: &str) -> Response {
    let mut body = problem_value(StatusCode::FORBIDDEN, "delegation-bound", detail.into(), route);
    body["restact_bound_by"] = json!(bound);
    let mut resp = problem(StatusCode::FORBIDDEN, "delegation-bound", detail.into(), route);
    *resp.body_mut() = Body::from(serde_json::to_vec(&body).unwrap_or_default());
    ns(resp)
}

/// The reserved delegation paths (D12, spec §Delegated tokens): object paths
/// `tokens/grants`, everything beneath it, and `tokens/exchange`. Checked on the
/// DECODED object path, so `%67rants` and `grants%2Fx` are caught.
pub(crate) fn is_reserved_object_path(p: &str) -> bool {
    let p = p.trim_matches('/');
    p == "tokens/grants"
        || p.starts_with("tokens/grants/")
        || p == "tokens/exchange"
        || p.starts_with("tokens/exchange/")
}

/// The reserved paths while delegation is not advertised (D12): every method
/// answers `404`, `OPTIONS` and `HEAD` included, with no auth work done. A verb alias
/// (`grants/:x`) is the route `grants:x`, which the dispatcher answers.
pub(crate) fn dark_routes(state: &Arc<AppState>) -> axum::Router<Arc<AppState>> {
    let router = axum::Router::new()
        .route("/act/tokens/grants", any(crate::http_util::not_found))
        .route("/act/tokens/exchange", any(crate::http_util::not_found));
    crate::server::dispatch::with_item_route(router, state, "/act/tokens/grants/{id}", any(crate::http_util::not_found))
}

/// How long a client actor's one-time `code` lives (D8 step 3).
pub(crate) const CLIENT_CODE_TTL_SECS: u64 = 120;

/// The redeem's code-expiry check, and ONLY that check, reads "now" through this
/// function, so a test can move the code clock without sleeping 120 s.
#[cfg(test)]
pub(crate) static CODE_CLOCK_SKEW_SECS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) fn code_clock_now() -> u64 {
    let skew = {
        #[cfg(test)]
        {
            CODE_CLOCK_SKEW_SECS.load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(test))]
        {
            0
        }
    };
    now_unix() + skew
}

/// Parse `RESTACT_DELEGATION` (D12): an exact recognised set. Unset or `on`
/// (trimmed, any case) is `Ok(true)`; `off` is `Ok(false)`; anything else,
/// the empty string, `0`, `false` and `no` included, is `Err` naming the variable.
pub(crate) fn parse_delegation_switch(raw: Option<&str>) -> Result<bool, String> {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(other) => {
            Err(format!("RESTACT_DELEGATION={other:?} is not recognised: set it to `on` or `off`, or leave it unset"))
        }
    }
}

/// The boot-time step (D12): parse the switch, and when it is off revoke EVERY
/// stored grant before returning. `Err` refuses boot (a bad value, or a
/// revocation the store could not commit). An on boot never touches the store,
/// so booting on again revives nothing an off boot revoked.
pub(crate) fn boot_delegation_switch(store: &dyn crate::store::Store, raw: Option<&str>) -> Result<bool, String> {
    let enabled = parse_delegation_switch(raw)?;
    if !enabled {
        store
            .delete_all_grants()
            .map_err(|e| format!("RESTACT_DELEGATION=off: could not revoke the stored grants: {e}"))?;
    }
    Ok(enabled)
}

/// [`boot_delegation_switch`] over the process environment. A value that is not
/// valid Unicode refuses boot like any other unrecognised one.
pub(crate) fn boot_delegation_switch_from_env(store: &dyn crate::store::Store) -> Result<bool, String> {
    match std::env::var("RESTACT_DELEGATION") {
        Ok(v) => boot_delegation_switch(store, Some(&v)),
        Err(std::env::VarError::NotPresent) => boot_delegation_switch(store, None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("RESTACT_DELEGATION is not valid Unicode: set it to `on` or `off`".into())
        }
    }
}

/// ADR-0109 D12: is delegation live on this host? It can sign
/// (`RESTACT_JWT_SECRET`, the live-state rule `path-scoped-tokens` follows) and
/// the operator has not switched it off. Discovery's two tokens, the stock
/// router's mounting of the grants API, exchange and redeem, and recognition of
/// delegated tokens all read this one predicate.
pub(crate) fn delegation_live(state: &AppState) -> bool {
    state.jwt_secret.is_some() && state.delegation_enabled
}

/// A router with the grants routes LIVE over `state.store`, for the host tests.
/// PR 1's state is that no ordinary router serves them.
#[cfg(test)]
pub(crate) fn test_router(state: &Arc<AppState>) -> axum::Router {
    crate::build_router_assembled(state.clone(), Vec::new(), true)
}

// ---- response helpers -----------------------------------------------------

/// Every grants response is `no-store` (D2), errors included.
fn ns(mut resp: Response) -> Response {
    resp.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn bad(detail: impl Into<String>) -> Response {
    ns(problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), ROUTE))
}

/// The one answer for absent, expired, revoked, not-live and not-yours (D2): a
/// fixed body, so nothing distinguishes the cases.
fn not_found() -> Response {
    ns(problem(StatusCode::NOT_FOUND, "not-found", "no such grant".into(), ROUTE))
}

/// A grant-store fault: the store cannot answer, so the caller may retry (503).
fn store_unavailable(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "grants: {what}: {e}");
    ns(problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", "grant store unavailable".into(), ROUTE))
}

/// A host fault that is not the store (task join, RNG): a retry is not a remedy (500).
fn internal_fault(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!(target: crate::telemetry::facade::TARGET_MGMT, "grants: {what}: {e}");
    ns(problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "internal error".into(), ROUTE))
}

fn delegation_bound(detail: &str) -> Response {
    ns(problem(StatusCode::FORBIDDEN, "delegation-bound", detail.into(), ROUTE))
}

/// The wire form of a grant: built field by field, so the snapshot, the secret
/// hash and anything a later PR adds to the record stay off the wire unless a
/// line here says otherwise.
fn wire(g: &GrantRecord) -> Value {
    let actor = match &g.actor {
        GrantActor::Principal { sub } => json!({"kind": "principal", "sub": sub}),
        GrantActor::Client { id, label } => json!({"kind": "client", "id": id, "label": label}),
    };
    let mut v = json!({
        "id": g.id,
        "subject": g.subject,
        "actor": actor,
        "read_only": g.read_only,
        "created_at": g.created_at,
        "expires_at": g.expires_at,
    });
    if let Some(o) = v.as_object_mut() {
        if let Some(l) = &g.label {
            o.insert("label".into(), json!(l));
        }
        if let Some(t) = g.last_used_at {
            o.insert("last_used_at".into(), json!(t));
        }
    }
    v
}

fn ok_json(status: StatusCode, v: Value) -> Response {
    ns(json_response(status, v))
}

// ---- the gate every route shares -------------------------------------------

/// Authenticate and apply the rules common to every route (D2), in the order
/// the ADR's refusals compose: authentication (`401`), anonymous (`401`), a
/// confined credential (`403 delegation-bound`), then, for the writes, the
/// actor-of-a-live-grant rule (`403 delegation-bound`; `GET` and `DELETE` are
/// unaffected so a revoke is always possible). Returns the caller's subject.
///
/// This precedes any ownership answer: an actor who PATCHes a grant that is
/// not theirs gets the `403`, not the `404`.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn gate(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    mutating: bool,
    body: &[u8],
) -> Result<(Principal, String), Response> {
    let (principal, deleg) = crate::authenticate_in_span(state, headers).await.map_err(ns)?;
    let Some(subject) = principal.subject.clone() else {
        return Err(ns(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to manage grants".into(),
            ROUTE,
        )));
    };
    // A JSON body that repeats a member name is refused after authentication, before any
    // authority decision.
    if let Some(resp) = crate::strict_json::repeat_refusal(body, ROUTE) {
        return Err(ns(resp));
    }
    // A delegated token is bound (D7, PX-3): every method of the grants API.
    if let Some(resp) = crate::delegation::deny_surface(&deleg, ROUTE) {
        return Err(ns(resp));
    }
    // A path-scoped sub-token is bound (D7): it may not manage grants at all.
    if principal.sub_scope.is_some() {
        return Err(delegation_bound("a path-scoped sub-token may not manage delegation grants"));
    }
    if mutating {
        let st = state.clone();
        let who = subject.clone();
        let bound = blocking(move || binding_grants(st.store.as_ref(), &who, now_unix())).await?;
        if !bound.is_empty() {
            return Err(bound_actor_refusal(
                "a principal that is the actor of a live grant it has exchanged may not create or renew grants",
                &bound,
                ROUTE,
            ));
        }
    }
    Ok((principal, subject))
}

/// Run synchronous store work off the reactor; a store failure is a `503`, a task fault a `500`.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn blocking<T, F>(f: F) -> Result<T, Response>
where
    T: Send + 'static,
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(store_unavailable("store", e)),
        Err(j) => Err(internal_fault("task", j)),
    }
}

/// The creating or renewing credential's authority, as the grant's ceiling (D1).
/// Never wider than the credential presented now.
fn snapshot_of(p: &Principal) -> GrantSnapshot {
    GrantSnapshot {
        roles: p.roles.clone(),
        groups: p.groups.clone(),
        scopes: p.scopes.clone(),
        claims: p.claims.clone(),
    }
}

/// #863: PostgreSQL cannot store U+0000 in the recorded snapshot, so a credential holding it
/// (issuer-controlled) cannot be granted from. Checked before anything is written.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn refuse_nul_snapshot(p: &Principal) -> Result<(), Response> {
    let nul = |s: &String| s.contains('\0');
    if p.roles.iter().chain(&p.groups).chain(&p.scopes).any(nul) || p.claims.iter().any(|(k, v)| nul(k) || nul(v)) {
        return Err(bad("the credential's roles, groups, scopes or claims contain U+0000; a grant cannot record them"));
    }
    Ok(())
}

// ---- body parsing ------------------------------------------------------------

/// The `prefixes` refusal (D1): any member of that name, whatever its
/// value, `null` and `[]` included. A list is never accepted and left unenforced.
const PREFIXES_REFUSED: &str = "workspace prefixes are not supported by this server";

#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    match crate::strict_json::from_slice(body) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(bad("the request body must be a JSON object")),
        Err(e) => Err(bad(format!("invalid JSON: {e}"))),
    }
}

/// Fields common to POST and PATCH, validated before anything is applied.
struct Common {
    read_only: Option<bool>,
    ttl: Option<u64>,
    /// `Some(None)` is an explicit `null`: clear the label (PATCH).
    label: Option<Option<String>>,
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn parse_common(m: &Map<String, Value>) -> Result<Common, Response> {
    if m.contains_key("prefixes") {
        return Err(bad(PREFIXES_REFUSED));
    }
    let read_only = match m.get("read_only") {
        None => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(bad("'read_only' must be a boolean")),
    };
    let ttl = match m.get("ttl_seconds") {
        None => None,
        Some(v) => match v.as_u64() {
            // Clamped, never refused (D2).
            Some(t) => Some(t.clamp(1, GRANT_TTL_MAX_SECS)),
            None => return Err(bad("'ttl_seconds' must be a non-negative integer")),
        },
    };
    let label = match m.get("label") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(s)) if s.chars().count() <= LABEL_MAX_CHARS => Some(Some(s.clone())),
        Some(Value::String(_)) => return Err(bad(format!("'label' is at most {LABEL_MAX_CHARS} characters"))),
        Some(_) => return Err(bad("'label' must be a string")),
    };
    Ok(Common { read_only, ttl, label })
}

/// A fresh grant id: 192 random bits, URL-safe base64 (D1: at least 128). An
/// identifier, not a credential. A failing CSPRNG is an error, never a
/// predictable id (so no zero-filled fallback, unlike an op-id suffix).
fn new_grant_id() -> std::io::Result<String> {
    random_b64::<24>()
}

/// `N` random bytes from the CSPRNG, URL-safe base64 without padding.
fn random_b64<const N: usize>() -> std::io::Result<String> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(|e| std::io::Error::other(format!("csprng: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

/// Hex SHA-256: how a one-time code and a grant secret are stored.
fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().fold(String::with_capacity(64), |mut acc, b| {
        use std::fmt::Write;
        let _ = write!(acc, "{b:02x}");
        acc
    })
}

/// Compare two equal-purpose digests without an early exit.
fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Excess requests (D2): a per-principal fixed window over `POST` and `PATCH`.
fn rate_limited(state: &AppState, subject: &str) -> Option<Response> {
    if state.grant_write_rate.allow(subject) {
        return None;
    }
    let mut resp = problem(
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        "grant request rate exceeded; wait for the window to roll over".into(),
        ROUTE,
    );
    resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    Some(ns(resp))
}

// ---- handlers -----------------------------------------------------------------

/// `POST /act/tokens/grants` (D2): `201` with the grant.
async fn create_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    crate::http_util::RequestBody(body): crate::http_util::RequestBody,
) -> Response {
    let (principal, subject) = match gate(&state, &headers, true, &body).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let m = match parse_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let common = match parse_common(&m) {
        Ok(c) => c,
        Err(r) => return r,
    };
    // D8: a client actor ("client": {...}) or a principal actor ("actor": ...),
    // never both.
    let client = match (m.get("client"), m.contains_key("actor")) {
        (Some(_), true) => return bad("'actor' and 'client' are mutually exclusive"),
        (Some(c), false) => match parse_client(c) {
            Ok(c) => Some(c),
            Err(r) => return r,
        },
        (None, _) => None,
    };
    let actor = match (&client, m.get("actor")) {
        (Some(_), _) => None,
        (None, Some(Value::String(a))) if !a.is_empty() && a.chars().count() <= ACTOR_MAX_CHARS => Some(a.clone()),
        _ => return bad("'actor' (a non-empty subject string) is required"),
    };
    // D1: an actor equal to the subject is refused.
    if actor.as_deref() == Some(subject.as_str()) {
        return bad("the actor of a grant may not be its subject");
    }
    if let Err(r) = refuse_nul_snapshot(&principal) {
        return r;
    }
    if let Some(r) = rate_limited(&state, &subject) {
        return r;
    }
    let now = now_unix();
    let id = match new_grant_id() {
        Ok(id) => id,
        Err(e) => return internal_fault("id", e),
    };
    // A client actor gets a host-assigned random id and a one-time code (D8
    // step 3); only the code's hash is stored.
    let (grant_actor, pending, code) = match (actor, client) {
        (Some(sub), _) => (GrantActor::Principal { sub }, None, None),
        (None, Some(c)) => {
            let (cid, code) = match (random_b64::<16>(), random_b64::<32>()) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(e), _) | (_, Err(e)) => return internal_fault("random", e),
            };
            let pending = PendingCode {
                hash: sha256_hex(&code),
                challenge: c.challenge,
                expires_at: now.saturating_add(CLIENT_CODE_TTL_SECS),
            };
            (GrantActor::Client { id: format!("client:{cid}"), label: c.label }, Some(pending), Some(code))
        }
        (None, None) => return bad("'actor' (a non-empty subject string) is required"),
    };
    let rec = GrantRecord {
        id,
        subject: subject.clone(),
        actor: grant_actor,
        read_only: common.read_only.unwrap_or(true),
        snapshot: snapshot_of(&principal),
        created_at: now,
        expires_at: now.saturating_add(common.ttl.unwrap_or(GRANT_TTL_DEFAULT_SECS)),
        label: common.label.flatten(),
        last_used_at: None,
        secret_hash: None,
        exchanged_at: None,
        pending_code: pending,
        superseded_secrets: Vec::new(),
        prefixes: None,
    };
    let st = state.clone();
    let stored = rec.clone();
    let made = blocking(move || {
        // Cap check + prune + insert in ONE atomic store write (M4, I1).
        Ok(st.store.create_grant_record(&stored, now, PRUNE_PER_WRITE, MAX_LIVE_GRANTS_PER_SUBJECT)?.is_some())
    })
    .await;
    match made {
        Ok(true) => {
            crate::access_log("POST", "/act/tokens/grants", &subject, StatusCode::CREATED);
            let mut body = wire(&rec);
            if let (Some(code), Some(o)) = (code, body.as_object_mut()) {
                // Shown once, here; the list and the read never carry it.
                o.insert("code".into(), json!(code));
            }
            ok_json(StatusCode::CREATED, body)
        }
        Ok(false) => ns(problem(
            StatusCode::TOO_MANY_REQUESTS,
            "quota",
            format!("at most {MAX_LIVE_GRANTS_PER_SUBJECT} live grants per subject; revoke one first"),
            ROUTE,
        )),
        Err(r) => r,
    }
}

/// `GET /act/tokens/grants` (D2): the caller's own live grants, newest first,
/// `pageSize` / `pageToken` / `nextPageToken` as draft §Collections defines.
async fn list_grants(State(state): State<Arc<AppState>>, headers: HeaderMap, RawQuery(query): RawQuery) -> Response {
    let (_, subject) = match gate(&state, &headers, false, &[]).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (mut page_size, mut after) = (PAGE_SIZE_DEFAULT, None);
    for (k, v) in url::form_urlencoded::parse(query.as_deref().unwrap_or("").as_bytes()) {
        match k.as_ref() {
            "pageSize" => match v.parse::<usize>() {
                Ok(n) => page_size = n.clamp(1, PAGE_SIZE_MAX),
                Err(_) => return bad("'pageSize' must be a positive integer"),
            },
            "pageToken" if !v.is_empty() => match decode_cursor(&v) {
                Some(c) => after = Some(c),
                None => return bad("'pageToken' is not a token this server issued"),
            },
            _ => {}
        }
    }
    let st = state.clone();
    let who = subject.clone();
    let mut live = match blocking(move || {
        let now = now_unix();
        Ok(st.store.grants_of_subject(&who)?.into_iter().filter(|g| g.is_live(now)).collect::<Vec<_>>())
    })
    .await
    {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Newest first; the id breaks a tie so the order, and so the cursor, is total.
    live.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| a.id.cmp(&b.id)));
    let rest: Vec<&GrantRecord> = live
        .iter()
        .filter(|g| match &after {
            None => true,
            Some((created, id)) => {
                (std::cmp::Reverse(g.created_at), g.id.as_str()) > (std::cmp::Reverse(*created), id.as_str())
            }
        })
        .collect();
    let more = rest.len() > page_size;
    let page: Vec<Value> = rest.iter().take(page_size).map(|g| wire(g)).collect();
    let mut body = json!({ "grants": page });
    if more {
        if let (Some(last), Some(o)) = (rest.get(page_size - 1), body.as_object_mut()) {
            o.insert("nextPageToken".into(), json!(encode_cursor(last)));
        }
    }
    ok_json(StatusCode::OK, body)
}

fn encode_cursor(g: &GrantRecord) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}:{}", g.created_at, g.id))
}

fn decode_cursor(t: &str) -> Option<(u64, String)> {
    let raw = String::from_utf8(URL_SAFE_NO_PAD.decode(t).ok()?).ok()?;
    let (created, id) = raw.split_once(':')?;
    Some((created.parse().ok()?, id.to_string()))
}

/// The caller's own LIVE grant `id`, or `None`: absent, expired, not live (a
/// stored `prefixes`) and not-the-caller's are one case, so the answer cannot
/// tell them apart. Ownership is enforced by reading only the subject's records.
fn own_live(st: &AppState, subject: &str, id: &str, now: u64) -> std::io::Result<Option<GrantRecord>> {
    Ok(st.store.grants_of_subject(subject)?.into_iter().find(|g| g.id == id && g.is_live(now)))
}

/// `GET /act/tokens/grants/{id}` (D2).
async fn get_grant(State(state): State<Arc<AppState>>, headers: HeaderMap, ItemId(id): ItemId) -> Response {
    let (_, subject) = match gate(&state, &headers, false, &[]).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let st = state.clone();
    match blocking(move || own_live(&st, &subject, &id, now_unix())).await {
        Ok(Some(g)) => ok_json(StatusCode::OK, wire(&g)),
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

/// `PATCH /act/tokens/grants/{id}` (D2): any of `read_only`, `ttl_seconds`
/// (resets `expires_at` from now, clamped) and `label`. Every PATCH re-captures
/// the snapshot from the PRESENTING credential (replace, not merge), whether or
/// not it changed any other field. All validation precedes any write, so a
/// refused PATCH changes nothing.
async fn patch_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    ItemId(id): ItemId,
    crate::http_util::RequestBody(body): crate::http_util::RequestBody,
) -> Response {
    let (principal, subject) = match gate(&state, &headers, true, &body).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let m = match parse_object(&body) {
        Ok(m) => m,
        Err(r) => return r,
    };
    let common = match parse_common(&m) {
        Ok(c) => c,
        Err(r) => return r,
    };
    if let Err(r) = refuse_nul_snapshot(&principal) {
        return r;
    }
    if let Some(r) = rate_limited(&state, &subject) {
        return r;
    }
    let snapshot = snapshot_of(&principal);
    let st = state.clone();
    let who = subject.clone();
    let updated = blocking(move || {
        let now = now_unix();
        let patch = crate::store::GrantPatch {
            read_only: common.read_only,
            expires_at: common.ttl.map(|t| now.saturating_add(t)),
            label: common.label,
            snapshot,
        };
        // One conditional write of ONLY these fields (B1, N3): a DELETE that landed
        // first wins, and a stale read can never write back an exchange's fields.
        st.store.patch_grant_fields(&id, &who, now, &patch)
    })
    .await;
    match updated {
        Ok(Some(g)) => {
            crate::access_log("PATCH", "/act/tokens/grants", &subject, StatusCode::OK);
            ok_json(StatusCode::OK, wire(&g))
        }
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

/// `DELETE /act/tokens/grants/{id}` (D2): `204`, the grant is revoked (its
/// record is removed). Again, or for another's grant: `404`.
async fn delete_grant(State(state): State<Arc<AppState>>, headers: HeaderMap, ItemId(id): ItemId) -> Response {
    let (_, subject) = match gate(&state, &headers, false, &[]).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let st = state.clone();
    let who = subject.clone();
    let revoked = blocking(move || match own_live(&st, &who, &id, now_unix())? {
        Some(g) => {
            st.store.delete_grant(&g.id)?;
            Ok(true)
        }
        None => Ok(false),
    })
    .await;
    match revoked {
        Ok(true) => {
            crate::access_log("DELETE", "/act/tokens/grants", &subject, StatusCode::NO_CONTENT);
            ns(crate::http_util::empty_response(StatusCode::NO_CONTENT))
        }
        Ok(false) => not_found(),
        Err(r) => r,
    }
}

// ---- client actors: creation (D8 steps 2-3) --------------------------------------

/// The validated `client` member of a grant creation.
struct ClientSpec {
    label: String,
    /// The PKCE S256 challenge, exactly as the program sent it.
    challenge: String,
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn parse_client(v: &Value) -> Result<ClientSpec, Response> {
    let Value::Object(c) = v else {
        return Err(bad("'client' must be an object"));
    };
    let label = match c.get("label") {
        Some(Value::String(l)) if !l.is_empty() && l.chars().count() <= LABEL_MAX_CHARS => l.clone(),
        _ => return Err(bad(format!("'client.label' is required, at most {LABEL_MAX_CHARS} characters"))),
    };
    if c.get("code_challenge_method").and_then(Value::as_str) != Some("S256") {
        return Err(bad("'client' needs a PKCE method of \"S256\""));
    }
    // An S256 challenge is the unpadded base64url of a 32-byte digest: 43 chars.
    let challenge = match c.get("code_challenge") {
        Some(Value::String(ch)) if ch.len() == 43 && URL_SAFE_NO_PAD.decode(ch).is_ok_and(|b| b.len() == 32) => {
            ch.clone()
        }
        _ => return Err(bad("'client' needs the unpadded base64url SHA-256 of the PKCE verifier")),
    };
    Ok(ClientSpec { label, challenge })
}

// ---- the token endpoints (D3, D8): shared plumbing ---------------------------------

const TOKEN_ROUTE: &str = "tokens/exchange";
/// `tokenTtl.maxSeconds` (D12 reference value): a delegated token lives at most
/// this long, and never past its grant.
pub(crate) const TOKEN_TTL_MAX_SECS: u64 = 900;
const GRANT_TYPE_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const SUBJECT_TOKEN_TYPE_GRANT: &str = "urn:restact:params:oauth:token-type:grant";
const ACTOR_TYPE_ACCESS: &str = "urn:ietf:params:oauth:token-type:access_token";
const ACTOR_TYPE_SECRET: &str = "urn:restact:params:oauth:token-type:grant-secret";
/// A request body larger than this is not an exchange or a redeem.
const TOKEN_BODY_MAX: usize = 16 * 1024;

/// Failure budgets (D3 "Rate limits"): per source and per verified actor, per
/// [`FAIL_WINDOW`]. Only FAILED proofs count, so a legitimate actor refreshing
/// every few minutes never spends them, and the grant is never a key: a party
/// that learns a grant id cannot exhaust its actor's refreshes.
const FAILS_PER_SOURCE: u32 = 60;
const FAILS_PER_ACTOR: u32 = 20;
const FAIL_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
/// Past this many tracked keys, expired windows are swept; still full, a NEW key
/// is simply not tracked, so memory stays bounded under a flood of distinct keys.
pub(crate) const FAIL_MAP_MAX: usize = 10_000;

/// A fixed-window counter of failures: `record` after a failure, and `limited`
/// consulted only once a request has failed (it picks the 429 answer; it never
/// refuses work up front).
pub(crate) struct FailLimiter {
    limit: u32,
    map: std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, u32)>>,
}

impl FailLimiter {
    pub(crate) fn new(limit: u32) -> Self {
        Self { limit, map: std::sync::Mutex::new(std::collections::HashMap::new()) }
    }
    /// Has `key` used up its failures in the current window? Fails CLOSED on a
    /// poisoned lock, and on an untracked key while the map is full of live
    /// windows (so flooding distinct keys never buys an unlimited key). A limit
    /// only ever replaces a FAILURE's answer (see [`failure_is_limited`]), so
    /// failing closed here refuses no proof that verifies.
    pub(crate) fn limited(&self, key: &str) -> bool {
        let Ok(mut map) = self.map.lock() else {
            return true;
        };
        if let Some((start, n)) = map.get(key) {
            return start.elapsed() < FAIL_WINDOW && *n >= self.limit;
        }
        if map.len() >= FAIL_MAP_MAX {
            map.retain(|_, (start, _)| start.elapsed() < FAIL_WINDOW);
            return map.len() >= FAIL_MAP_MAX;
        }
        false
    }
    pub(crate) fn record(&self, key: &str) {
        let Ok(mut map) = self.map.lock() else {
            return;
        };
        if !map.contains_key(key) && map.len() >= FAIL_MAP_MAX {
            map.retain(|_, (start, _)| start.elapsed() < FAIL_WINDOW);
            if map.len() >= FAIL_MAP_MAX {
                return;
            }
        }
        let slot = map.entry(key.to_string()).or_insert((std::time::Instant::now(), 0));
        if slot.0.elapsed() >= FAIL_WINDOW {
            *slot = (std::time::Instant::now(), 0);
        }
        slot.1 = slot.1.saturating_add(1);
    }
}

static EXCHANGE_SOURCE_FAILS: LazyLock<FailLimiter> = LazyLock::new(|| FailLimiter::new(FAILS_PER_SOURCE));
static EXCHANGE_ACTOR_FAILS: LazyLock<FailLimiter> = LazyLock::new(|| FailLimiter::new(FAILS_PER_ACTOR));
static REDEEM_SOURCE_FAILS: LazyLock<FailLimiter> = LazyLock::new(|| FailLimiter::new(FAILS_PER_SOURCE));

/// A proof FAILED (D3 "Rate limits"). If its source key or its verified actor
/// key has used up its failure budget, the answer is `429` instead of the
/// failure's own, and nothing more is counted; otherwise the failure is counted
/// against both keys. A limit never refuses a proof that verifies:
/// this is called only on a failure path.
fn failure_is_limited(source_fails: &FailLimiter, source: &str, actor: Option<&str>) -> bool {
    let limited = source_fails.limited(source) || actor.is_some_and(|a| EXCHANGE_ACTOR_FAILS.limited(a));
    if !limited {
        source_fails.record(source);
        if let Some(a) = actor {
            EXCHANGE_ACTOR_FAILS.record(a);
        }
    }
    limited
}

/// The request's source (D3): the TCP peer's address, from `ConnectInfo`
/// (`serve()` starts the server with it). `X-Forwarded-For` is never read: it is
/// the caller's own claim. An IPv6 peer is keyed by its /64. Absent, every
/// request shares one `unknown` source.
pub(crate) fn source_of(req: &axum::extract::Request) -> String {
    match req.extensions().get::<ConnectInfo<std::net::SocketAddr>>() {
        Some(ConnectInfo(a)) => match a.ip() {
            std::net::IpAddr::V4(v4) => v4.to_string(),
            // A dual-stack listener presents an IPv4 peer as `::ffff:a.b.c.d`,
            // whose /64 is all zeros: key it as the IPv4 address it is.
            std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => v4.to_string(),
                None => {
                    let s = v6.segments();
                    format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
                }
            },
        },
        None => "unknown".into(),
    }
}

/// A Problem Details response with the RFC 6749 §5.2 `error` member added (D3).
fn token_problem(status: StatusCode, code: &str, error: &str, detail: &str) -> Response {
    let mut body = crate::http_util::problem_value(status, code, detail.to_string(), TOKEN_ROUTE);
    if let Some(o) = body.as_object_mut() {
        o.insert("error".into(), json!(error));
    }
    let mut resp = problem(status, code, detail.to_string(), TOKEN_ROUTE);
    *resp.body_mut() = axum::body::Body::from(serde_json::to_vec(&body).unwrap_or_default());
    ns(resp)
}

fn invalid_request(detail: &str) -> Response {
    token_problem(StatusCode::BAD_REQUEST, "invalid-input", "invalid_request", detail)
}

/// Steps 3, 4 and 5 (and every redeem failure) answer with exactly this: the
/// causes are indistinguishable on purpose, so the body is a constant.
fn invalid_grant() -> Response {
    token_problem(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "invalid_grant",
        "the grant could not be exchanged with this proof",
    )
}

fn quota_exceeded() -> Response {
    let mut resp = token_problem(
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        "quota",
        "too many failed attempts; wait for the window to roll over",
    );
    resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    resp
}

/// How a bearer presented where a PRINCIPAL's own bearer is wanted classifies.
enum Bearer {
    /// Verified, ordinary, with a subject.
    Ordinary(String),
    /// Verified, and a path-scoped sub-token or a delegated token (PX-3, D7). A
    /// sub-token carries its subject (the actor key its failures count against).
    Confined(Option<String>),
    /// Not verified, expired, anonymous, or without a subject.
    Invalid,
}

/// Verify `token` through the ordinary bearer verification FIRST, and only a
/// token that verifies is classified (D3 step 3): unverified claims are never
/// read, so a forgery learns nothing beyond `Invalid`.
///
/// Not `authenticate` alone: that refuses a delegated token `401` (D12), which
/// is indistinguishable from a forgery. The delegated test is the verified
/// signature and expiry, then `aud`.
async fn classify_bearer(state: &Arc<AppState>, token: &str) -> Bearer {
    if let Some(secret) = state.jwt_secret.as_deref() {
        if crate::auth::is_verified_delegated(token, secret, now_unix(), state.jwt_max_ttl) {
            return Bearer::Confined(None);
        }
    }
    let Ok(value) = HeaderValue::from_str(&format!("Bearer {token}")) else {
        return Bearer::Invalid;
    };
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, value);
    match crate::authenticate_in_span(state, &headers).await {
        Ok((p, _)) if p.sub_scope.is_some() => Bearer::Confined(p.subject),
        Ok((p, _)) => p.subject.map_or(Bearer::Invalid, Bearer::Ordinary),
        Err(_) => Bearer::Invalid,
    }
}

/// The bearer token of an `Authorization` header, if it is a `Bearer` one.
fn bearer_of(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
}

#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn read_body(req: axum::extract::Request) -> Result<(HeaderMap, axum::body::Bytes), Response> {
    let (parts, body) = req.into_parts();
    match axum::body::to_bytes(body, TOKEN_BODY_MAX).await {
        Ok(b) => Ok((parts.headers, b)),
        Err(_) => Err(invalid_request("the request body is unreadable or too large")),
    }
}

// ---- the exchange (D3) ------------------------------------------------------------------

/// What the actor presented as proof.
enum Proof {
    /// A verified ordinary bearer's subject.
    Bearer(String),
    /// A grant secret, as the actor presented it.
    Secret(String),
}

/// `POST /act/tokens/exchange` (D3): RFC 8693 token exchange for a delegated
/// token. The refusal order is the ADR's: (1) any `Authorization` header, (2)
/// `resource`/`audience`/`scope`/`requested_token_type`, (3) verify, then
/// classify, the actor's bearer, (4) load the grant, (5) check the proof against
/// the GRANT's `actor.kind`. Steps 4 and 5 answer identically.
async fn exchange(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let source = source_of(&req);
    // No limiter check here: a limit never refuses a proof that verifies, so it
    // is applied only where a proof FAILS (`failure_is_limited`).
    // Step 1: the actor is proven only by `actor_token`.
    if req.headers().contains_key(header::AUTHORIZATION) {
        return invalid_request("an exchange carries no Authorization header; the actor is proven by actor_token");
    }
    let form_encoded = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim_start().to_ascii_lowercase().starts_with("application/x-www-form-urlencoded"));
    if !form_encoded {
        return invalid_request("the exchange body is application/x-www-form-urlencoded");
    }
    let (_, body) = match read_body(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut form: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for (k, v) in url::form_urlencoded::parse(&body) {
        // RFC 6749 §3.2: a parameter MUST NOT repeat.
        if form.insert(k.into_owned(), v.into_owned()).is_some() {
            return invalid_request("a parameter is repeated");
        }
    }
    // Step 2: narrowing lives on the grant, never on the exchange.
    for banned in ["resource", "audience", "scope"] {
        if form.contains_key(banned) {
            return invalid_request(&format!("'{banned}' is not accepted; narrowing lives on the grant"));
        }
    }
    if form.get("requested_token_type").is_some_and(|t| t != ACTOR_TYPE_ACCESS) {
        return invalid_request("'requested_token_type' must be the access-token type");
    }
    let get = |k: &str| form.get(k).map(String::as_str).filter(|v| !v.is_empty());
    if get("grant_type") != Some(GRANT_TYPE_EXCHANGE) {
        return invalid_request("'grant_type' must be the token-exchange grant type");
    }
    if get("subject_token_type") != Some(SUBJECT_TOKEN_TYPE_GRANT) {
        return invalid_request("'subject_token_type' must be the grant type");
    }
    let (Some(grant_id), Some(actor_token), Some(actor_type)) =
        (get("subject_token"), get("actor_token"), get("actor_token_type"))
    else {
        return invalid_request("'subject_token', 'actor_token' and 'actor_token_type' are required");
    };
    let by_secret = match actor_type {
        ACTOR_TYPE_ACCESS => false,
        ACTOR_TYPE_SECRET => true,
        _ => return invalid_request("'actor_token_type' is not a type this server accepts"),
    };
    let Some(signing_key) = state.jwt_secret.clone() else {
        return ns(problem(
            StatusCode::NOT_IMPLEMENTED,
            "unsupported-feature",
            "no HS256 issuer configured; delegated tokens cannot be minted".into(),
            TOKEN_ROUTE,
        ));
    };

    // Step 3: verify the bearer, then classify it.
    let proof = if by_secret {
        Proof::Secret(actor_token.to_string())
    } else {
        match classify_bearer(&state, actor_token).await {
            Bearer::Ordinary(sub) => Proof::Bearer(sub),
            Bearer::Confined(sub) => {
                if failure_is_limited(&EXCHANGE_SOURCE_FAILS, &source, sub.as_deref()) {
                    return quota_exceeded();
                }
                return delegation_bound(
                    "a delegated token or a path-scoped sub-token may not be the actor of an exchange",
                );
            }
            Bearer::Invalid => {
                if failure_is_limited(&EXCHANGE_SOURCE_FAILS, &source, None) {
                    return quota_exceeded();
                }
                return invalid_grant();
            }
        }
    };
    let actor_key = match &proof {
        Proof::Bearer(sub) => Some(sub.clone()),
        Proof::Secret(_) => None,
    };
    let fail = || {
        if failure_is_limited(&EXCHANGE_SOURCE_FAILS, &source, actor_key.as_deref()) {
            return quota_exceeded();
        }
        invalid_grant()
    };

    // Steps 4 and 5, then the field-scoped write. A write that finds the grant
    // gone (revoked) or its secret already rotated by a concurrent exchange
    // answers `None`: read again, so that case is classified exactly as a fresh
    // request would be (a reused secret then revokes), and no token is issued.
    for _ in 0..2 {
        let (st, gid) = (state.clone(), grant_id.to_string());
        let loaded = match blocking(move || st.store.grant(&gid)).await {
            Ok(g) => g,
            Err(r) => return r,
        };
        let now = now_unix();
        let Some(grant) = loaded.filter(|g| g.is_live(now)) else {
            return fail();
        };
        let mut new_secret = None;
        let rotation = match (&grant.actor, &proof) {
            (GrantActor::Principal { sub }, Proof::Bearer(who)) if sub == who => None,
            (GrantActor::Client { .. }, Proof::Secret(presented)) => {
                let presented = sha256_hex(presented);
                match grant.secret_hash.as_deref() {
                    Some(current) if ct_eq(current, &presented) => {
                        let fresh = match random_b64::<32>() {
                            Ok(s) => s,
                            Err(e) => return internal_fault("secret", e),
                        };
                        let rot = SecretRotation { expected_hash: presented, new_hash: sha256_hex(&fresh) };
                        new_secret = Some(fresh);
                        Some(rot)
                    }
                    _ if grant.superseded_secrets.iter().any(|h| ct_eq(h, &presented)) => {
                        // D8 reuse detection: a superseded secret was presented, so
                        // a copy of it exists somewhere it should not. Revoke.
                        let (st, gid) = (state.clone(), grant.id.clone());
                        if let Err(r) = blocking(move || st.store.delete_grant(&gid)).await {
                            return r;
                        }
                        return fail();
                    }
                    _ => return fail(),
                }
            }
            _ => return fail(),
        };
        // After the reuse check, which still revokes, and before the write that would use the secret up.
        let refused = crate::refused_subjects::current();
        if refused.contains(&grant.subject) || refused.contains(grant.actor_id()) {
            return fail();
        }
        let (st, gid, rot) = (state.clone(), grant.id.clone(), rotation);
        let written = match blocking(move || st.store.record_exchange(&gid, now, rot.as_ref())).await {
            Ok(w) => w,
            Err(r) => return r,
        };
        let Some(rec) = written else {
            continue;
        };
        let actor_id = match &rec.actor {
            GrantActor::Principal { sub } => sub.clone(),
            GrantActor::Client { id, .. } => id.clone(),
        };
        let exp = now.saturating_add(TOKEN_TTL_MAX_SECS).min(rec.expires_at);
        let claims = json!({
            "sub": rec.subject,
            "aud": crate::auth::DELEGATED_AUD,
            "act": {"sub": actor_id},
            "grant": rec.id,
            "iat": now,
            "exp": exp,
        });
        let mut out = json!({
            "access_token": crate::auth::mint_hs256(&claims, &signing_key),
            "issued_token_type": ACTOR_TYPE_ACCESS,
            "token_type": "Bearer",
            "expires_in": exp.saturating_sub(now),
            "subject": rec.subject,
        });
        if let (Some(s), Some(o)) = (new_secret, out.as_object_mut()) {
            o.insert("grant_secret".into(), json!(s));
        }
        crate::access_log("POST", "/act/tokens/exchange", &actor_id, StatusCode::OK);
        return ok_json(StatusCode::OK, out);
    }
    fail()
}

// ---- redeem (D8 steps 5-6) -----------------------------------------------------------------

/// RFC 7636 §4.1: a code verifier is 43 to 128 unreserved characters.
fn is_pkce_verifier(v: &str) -> bool {
    (43..=128).contains(&v.len())
        && v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// `POST /act/tokens/grants/redeem` (D8): unauthenticated JSON `{code,
/// code_verifier}` answers `{grant_id, grant_secret, actor}` once. The code is
/// consumed by its first attempt, successful or not, so a verifier cannot be
/// guessed online; every failure past that is the same `401`.
async fn redeem(State(state): State<Arc<AppState>>, req: axum::extract::Request) -> Response {
    let source = source_of(&req);
    let (headers, body) = match read_body(req).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    // A JSON body that repeats a member name is refused before the bearer is looked at.
    if let Some(resp) = crate::strict_json::repeat_refusal(&body, ROUTE) {
        return resp;
    }
    // No limiter check up front: a valid single-use code succeeds from a limited
    // source, and `429` replaces only a failure.
    // A sub-token or a delegated token on the request is refused (D7). This is
    // BEFORE the code is touched, so the refusal does not spend it.
    if let Some(tok) = bearer_of(&headers) {
        if let Bearer::Confined(_) = classify_bearer(&state, tok).await {
            if failure_is_limited(&REDEEM_SOURCE_FAILS, &source, None) {
                return quota_exceeded();
            }
            return delegation_bound("a delegated token or a path-scoped sub-token may not redeem a client sign-in");
        }
    }
    let (code, verifier) = match crate::strict_json::from_slice(&body) {
        Ok(Value::Object(m)) => {
            match (m.get("code").and_then(Value::as_str), m.get("code_verifier").and_then(Value::as_str)) {
                (Some(c), Some(v)) if !c.is_empty() => (c.to_string(), v.to_string()),
                _ => return invalid_request("'code' and 'code_verifier' are required strings"),
            }
        }
        _ => return invalid_request("the redeem body must be a JSON object"),
    };
    let fail = || {
        if failure_is_limited(&REDEEM_SOURCE_FAILS, &source, None) {
            return quota_exceeded();
        }
        invalid_grant()
    };
    // Consumed first: whatever follows, this code is dead.
    let (st, hash) = (state.clone(), sha256_hex(&code));
    let consumed = match blocking(move || st.store.consume_client_code(&hash)).await {
        Ok(c) => c,
        Err(r) => return r,
    };
    let Some(grant) = consumed else {
        return fail();
    };
    let Some(pending) = &grant.pending_code else {
        return fail();
    };
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    if code_clock_now() >= pending.expires_at
        || !grant.is_live(now_unix())
        || !is_pkce_verifier(&verifier)
        || !ct_eq(&challenge, &pending.challenge)
    {
        return fail();
    }
    // A client's sign-in gets no secret while either name of its grant is refused (ADR-0225 D4).
    let refused = crate::refused_subjects::current();
    if refused.contains(&grant.subject) || refused.contains(grant.actor_id()) {
        return fail();
    }
    let GrantActor::Client { id: client_id, label } = &grant.actor else {
        return fail();
    };
    let secret = match random_b64::<32>() {
        Ok(s) => s,
        Err(e) => return internal_fault("secret", e),
    };
    let (st, gid, h) = (state.clone(), grant.id.clone(), sha256_hex(&secret));
    match blocking(move || st.store.set_initial_secret(&gid, now_unix(), &h)).await {
        Ok(true) => {}
        Ok(false) => return fail(),
        Err(r) => return r,
    }
    crate::access_log("POST", "/act/tokens/grants/redeem", client_id, StatusCode::OK);
    ok_json(
        StatusCode::OK,
        json!({
            "grant_id": grant.id,
            "grant_secret": secret,
            "actor": {"kind": "client", "id": client_id, "label": label},
        }),
    )
}

// OPTIONS and the 405 `Allow` read the same slice; `ns` comes from the router layer.
const POST_METHODS: &[&str] = &["POST", "OPTIONS"];
const COLLECTION_METHODS: &[&str] = &["POST", "GET", "HEAD", "OPTIONS"];
const ITEM_METHODS: &[&str] = &["GET", "HEAD", "PATCH", "DELETE", "OPTIONS"];

async fn options_post() -> Response {
    ns(options_response(POST_METHODS))
}

async fn options_collection() -> Response {
    ns(options_response(COLLECTION_METHODS))
}

async fn options_item() -> Response {
    ns(options_response(ITEM_METHODS))
}

async fn post_not_allowed() -> Response {
    crate::http_util::not_allowed(POST_METHODS)
}

async fn collection_not_allowed() -> Response {
    crate::http_util::not_allowed(COLLECTION_METHODS)
}

async fn item_not_allowed() -> Response {
    crate::http_util::not_allowed(ITEM_METHODS)
}

#[cfg(test)]
mod fault_mapping_tests {
    use super::*;

    async fn answer(r: Response) -> (StatusCode, String) {
        let st = r.status();
        let b = axum::body::to_bytes(r.into_body(), 64 * 1024).await.unwrap_or_default();
        (st, String::from_utf8_lossy(&b).into_owned())
    }

    #[tokio::test]
    async fn store_fault_is_503_unavailable() {
        let (st, body) = answer(store_unavailable("store", "boom")).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(body.contains("\"restact_code\":\"unavailable\""), "{body}");
        assert!(!body.contains("boom"), "the fault detail stays in the log: {body}");
    }

    #[tokio::test]
    async fn host_fault_is_500_internal() {
        let (st, body) = answer(internal_fault("random", "boom")).await;
        assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(body.contains("\"restact_code\":\"internal\""), "{body}");
        assert!(body.contains("internal error") && !body.contains("boom"), "{body}");
    }

    #[tokio::test]
    async fn blocking_maps_store_error_and_join_error_apart() {
        let r = blocking::<(), _>(|| Err(std::io::Error::other("disk"))).await;
        assert_eq!(answer(r.unwrap_err()).await.0, StatusCode::SERVICE_UNAVAILABLE);
        let r = blocking::<(), _>(|| panic!("task died")).await;
        assert_eq!(answer(r.unwrap_err()).await.0, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
