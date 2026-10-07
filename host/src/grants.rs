//! Delegation grants API (ADR-0109 D1/D2): `/v1/tokens/grants`.
//!
//! A **grant** is a durable, server-held record: one principal (the subject)
//! lets one actor act for them, within bounds. This module is the subject's
//! management surface (create, list, read, renew/edit, revoke). It does not
//! mint a token or authenticate one: the exchange, the delegated token and the
//! bounds are U2 onward, so a grant stored here is not yet exercised by
//! anything.
//!
//! **Unadvertised.** Until a server advertises `delegated-tokens` (D12), the
//! ordinary router mounts [`dark_routes`]: every method on the grants paths and
//! on `/v1/tokens/exchange` answers `404`, the same problem a path that does
//! not exist answers. [`live_routes`] is mounted only by the test-only
//! [`test_router`] until U2 moves the switch.
//!
//! **The one rule for every response:** it carries `Cache-Control: no-store`,
//! and it is built field by field by [`wire`], never by serialising the stored
//! record, so `snapshot`, `secret_hash` and a pending client's `code_challenge`
//! cannot reach the wire by a handler forgetting to omit them.

use std::sync::{Arc, LazyLock};

use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::any;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::app_state::AppState;
use crate::auth::Principal;
use crate::http_util::{json_response, options_response, problem};
use crate::store::{now_unix, GrantActor, GrantRecord, GrantSnapshot};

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

/// Excess requests (D2): a per-principal fixed window over the write routes,
/// the same limiter the sub-token mint uses, as its own instance so one
/// budget never spends the other.
static WRITE_RATE: LazyLock<crate::sub_tokens::MintRateLimiter> =
    LazyLock::new(crate::sub_tokens::MintRateLimiter::new);

// ---- routing ------------------------------------------------------------

/// The live grants routes (D2). Mounted by [`test_router`] only, until U2.
pub(crate) fn live_routes() -> axum::Router<Arc<AppState>> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route(
            "/v1/tokens/grants",
            post(create_grant)
                .get(list_grants)
                .options(options_collection),
        )
        .route(
            "/v1/tokens/grants/{id}",
            get(get_grant)
                .patch(patch_grant)
                .delete(delete_grant)
                .options(options_item),
        )
        // T2 stub: the exchange (D3) and the client-actor redeem (D8). `404`
        // until the implementer replaces these handlers.
        .route("/v1/tokens/exchange", any(crate::site::not_found))
        .route("/v1/tokens/grants/redeem", any(crate::site::not_found))
        // The framework's own 405 / 413 / path-rejection responses are `no-store`
        // too (D2: every response).
        .layer(axum::middleware::map_response(|r: Response| async move {
            ns(r)
        }))
}

/// Is `subject` bound by D7: the actor of a LIVE grant it has EXCHANGED (E1,
/// ruling 32)? Being named binds no one. The one predicate the grants `POST` /
/// `PATCH` refusal uses, and the one Task 2's sub-token refusal must call.
pub(crate) fn is_bound_actor(
    store: &dyn crate::store::Store,
    subject: &str,
    now: u64,
) -> std::io::Result<bool> {
    Ok(store
        .exchanged_grants_for_actor(subject)?
        .iter()
        .any(|g| g.binds_its_actor(now)))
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
/// answers `404`, `OPTIONS` and `HEAD` included, with no auth work done.
pub(crate) fn dark_routes() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/v1/tokens/grants", any(crate::site::not_found))
        .route("/v1/tokens/grants/{id}", any(crate::site::not_found))
        .route("/v1/tokens/exchange", any(crate::site::not_found))
}

/// How long a client actor's one-time `code` lives (D8 step 3).
#[allow(dead_code)] // T2 stub: the redeem handler is its production caller
pub(crate) const CLIENT_CODE_TTL_SECS: u64 = 120;

/// T2 stub. The redeem's code-expiry check, and ONLY that check, reads "now"
/// through this function, so a test can move the code clock without sleeping
/// 120 s. The implementer keeps `now_unix()` + the test skew here.
#[cfg(test)]
pub(crate) static CODE_CLOCK_SKEW_SECS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);
#[allow(dead_code)] // T2 stub: the redeem handler is its caller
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

/// T2 stub: parse `RESTACT_DELEGATION` (D12). `Ok(true)` enabled, `Ok(false)`
/// off, `Err(message naming the variable)` for anything else.
#[allow(dead_code)] // T2 stub
pub(crate) fn parse_delegation_switch(_raw: Option<&str>) -> Result<bool, String> {
    Ok(true)
}

/// T2 stub: the boot-time step (D12): parse the switch, and when it is off
/// revoke EVERY stored grant before returning. `Err` refuses boot (a bad value,
/// or a revocation the store could not commit).
#[allow(dead_code)] // T2 stub
pub(crate) fn boot_delegation_switch(
    _store: &dyn crate::store::Store,
    _raw: Option<&str>,
) -> Result<bool, String> {
    Ok(true)
}

/// A router with the grants routes LIVE over `state.store`, for the host tests.
/// PR 1's state is that no ordinary router serves them.
#[cfg(test)]
pub(crate) fn test_router(state: &Arc<AppState>) -> axum::Router {
    crate::build_router_assembled(state.clone(), Vec::new(), false, true)
}

// ---- response helpers -----------------------------------------------------

/// Every grants response is `no-store` (D2), errors included.
fn ns(mut resp: Response) -> Response {
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn bad(detail: impl Into<String>) -> Response {
    ns(problem(
        StatusCode::BAD_REQUEST,
        "invalid-input",
        detail.into(),
        ROUTE,
    ))
}

/// The one answer for absent, expired, revoked, not-live and not-yours (D2): a
/// fixed body, so nothing distinguishes the cases.
fn not_found() -> Response {
    ns(problem(
        StatusCode::NOT_FOUND,
        "not-found",
        "no such grant".into(),
        ROUTE,
    ))
}

fn host_error(what: &str, e: impl std::fmt::Display) -> Response {
    tracing::warn!(target: crate::telemetry::facade::TARGET_STORE, "grants: {what}: {e}");
    ns(problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "host-error",
        "grant store unavailable".into(),
        ROUTE,
    ))
}

fn delegation_bound(detail: &str) -> Response {
    ns(problem(
        StatusCode::FORBIDDEN,
        "delegation-bound",
        detail.into(),
        ROUTE,
    ))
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
) -> Result<(Principal, String), Response> {
    let principal = crate::authenticate_in_span(state, headers)
        .await
        .map_err(ns)?;
    let Some(subject) = principal.subject.clone() else {
        return Err(ns(problem(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "authentication required to manage grants".into(),
            ROUTE,
        )));
    };
    // A path-scoped sub-token is bound (D7): it may not manage grants at all.
    // (A delegated token cannot reach here before U2: authentication refuses it.)
    if principal.sub_scope.is_some() {
        return Err(delegation_bound(
            "a path-scoped sub-token may not manage delegation grants",
        ));
    }
    if mutating {
        let st = state.clone();
        let who = subject.clone();
        let actor_of_live =
            blocking(move || is_bound_actor(st.store.as_ref(), &who, now_unix())).await?;
        if actor_of_live {
            return Err(delegation_bound(
                "a principal that is the actor of a live grant it has exchanged may not create or renew grants",
            ));
        }
    }
    Ok((principal, subject))
}

/// Run synchronous store work off the reactor; a store failure is a `500`.
#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
async fn blocking<T, F>(f: F) -> Result<T, Response>
where
    T: Send + 'static,
    F: FnOnce() -> std::io::Result<T> + Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(host_error("store", e)),
        Err(j) => Err(host_error("task", j)),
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

// ---- body parsing ------------------------------------------------------------

/// The `prefixes` refusal (D1, ruling 13): any member of that name, whatever its
/// value, `null` and `[]` included. A list is never accepted and left unenforced.
const PREFIXES_REFUSED: &str = "workspace prefixes are not supported by this server";

#[allow(clippy::result_large_err)] // the Err is a ready-to-return axum Response
fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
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
        Some(Value::String(_)) => {
            return Err(bad(format!(
                "'label' is at most {LABEL_MAX_CHARS} characters"
            )))
        }
        Some(_) => return Err(bad("'label' must be a string")),
    };
    Ok(Common {
        read_only,
        ttl,
        label,
    })
}

/// A fresh grant id: 192 random bits, URL-safe base64 (D1: at least 128). An
/// identifier, not a credential. A failing CSPRNG is an error, never a
/// predictable id (so no zero-filled fallback, unlike an op-id suffix).
fn new_grant_id() -> std::io::Result<String> {
    let mut b = [0u8; 24];
    getrandom::fill(&mut b).map_err(|e| std::io::Error::other(format!("csprng: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(b))
}

fn rate_limited(subject: &str) -> Option<Response> {
    if WRITE_RATE.allow(subject) {
        return None;
    }
    let mut resp = problem(
        StatusCode::TOO_MANY_REQUESTS,
        "quota",
        "grant request rate exceeded; wait for the window to roll over".into(),
        ROUTE,
    );
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
    Some(ns(resp))
}

// ---- handlers -----------------------------------------------------------------

/// `POST /v1/tokens/grants` (D2): `201` with the grant.
async fn create_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let (principal, subject) = match gate(&state, &headers, true).await {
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
    // D8's client actor is a different token (`delegated-client-actors`),
    // unadvertised here: refuse it rather than ignore it.
    if m.contains_key("client") {
        return bad("client actors are not supported by this server");
    }
    let actor = match m.get("actor") {
        Some(Value::String(a)) if !a.is_empty() && a.chars().count() <= ACTOR_MAX_CHARS => {
            a.clone()
        }
        _ => return bad("'actor' (a non-empty subject string) is required"),
    };
    // D1: an actor equal to the subject is refused.
    if actor == subject {
        return bad("the actor of a grant may not be its subject");
    }
    if let Some(r) = rate_limited(&subject) {
        return r;
    }
    let now = now_unix();
    let id = match new_grant_id() {
        Ok(id) => id,
        Err(e) => return host_error("id", e),
    };
    let rec = GrantRecord {
        id,
        subject: subject.clone(),
        actor: GrantActor::Principal { sub: actor },
        read_only: common.read_only.unwrap_or(true),
        snapshot: snapshot_of(&principal),
        created_at: now,
        expires_at: now.saturating_add(common.ttl.unwrap_or(GRANT_TTL_DEFAULT_SECS)),
        label: common.label.flatten(),
        last_used_at: None,
        secret_hash: None,
        exchanged_at: None,
        prefixes: None,
    };
    let st = state.clone();
    let stored = rec.clone();
    let made = blocking(move || {
        // Cap check + prune + insert in ONE atomic store write (M4, I1).
        Ok(st
            .store
            .create_grant_record(&stored, now, PRUNE_PER_WRITE, MAX_LIVE_GRANTS_PER_SUBJECT)?
            .is_some())
    })
    .await;
    match made {
        Ok(true) => {
            crate::access_log("POST", "/v1/tokens/grants", &subject, StatusCode::CREATED);
            ok_json(StatusCode::CREATED, wire(&rec))
        }
        Ok(false) => ns(problem(
            StatusCode::TOO_MANY_REQUESTS,
            "quota",
            format!(
                "at most {MAX_LIVE_GRANTS_PER_SUBJECT} live grants per subject; revoke one first"
            ),
            ROUTE,
        )),
        Err(r) => r,
    }
}

/// `GET /v1/tokens/grants` (D2): the caller's own live grants, newest first,
/// `pageSize` / `pageToken` / `nextPageToken` as draft §Collections defines.
async fn list_grants(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let (_, subject) = match gate(&state, &headers, false).await {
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
        Ok(st
            .store
            .grants_of_subject(&who)?
            .into_iter()
            .filter(|g| g.is_live(now))
            .collect::<Vec<_>>())
    })
    .await
    {
        Ok(v) => v,
        Err(r) => return r,
    };
    // Newest first; the id breaks a tie so the order, and so the cursor, is total.
    live.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let rest: Vec<&GrantRecord> = live
        .iter()
        .filter(|g| match &after {
            None => true,
            Some((created, id)) => {
                (std::cmp::Reverse(g.created_at), g.id.as_str())
                    > (std::cmp::Reverse(*created), id.as_str())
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
fn own_live(
    st: &AppState,
    subject: &str,
    id: &str,
    now: u64,
) -> std::io::Result<Option<GrantRecord>> {
    Ok(st
        .store
        .grants_of_subject(subject)?
        .into_iter()
        .find(|g| g.id == id && g.is_live(now)))
}

/// `GET /v1/tokens/grants/{id}` (D2).
async fn get_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (_, subject) = match gate(&state, &headers, false).await {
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

/// `PATCH /v1/tokens/grants/{id}` (D2): any of `read_only`, `ttl_seconds`
/// (resets `expires_at` from now, clamped) and `label`. Every PATCH re-captures
/// the snapshot from the PRESENTING credential (replace, not merge), whether or
/// not it changed any other field. All validation precedes any write, so a
/// refused PATCH changes nothing.
async fn patch_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let (principal, subject) = match gate(&state, &headers, true).await {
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
    if let Some(r) = rate_limited(&subject) {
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
            crate::access_log("PATCH", "/v1/tokens/grants", &subject, StatusCode::OK);
            ok_json(StatusCode::OK, wire(&g))
        }
        Ok(None) => not_found(),
        Err(r) => r,
    }
}

/// `DELETE /v1/tokens/grants/{id}` (D2): `204`, the grant is revoked (its
/// record is removed). Again, or for another's grant: `404`.
async fn delete_grant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let (_, subject) = match gate(&state, &headers, false).await {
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
            crate::access_log(
                "DELETE",
                "/v1/tokens/grants",
                &subject,
                StatusCode::NO_CONTENT,
            );
            ns(crate::http_util::empty_response(StatusCode::NO_CONTENT))
        }
        Ok(false) => not_found(),
        Err(r) => r,
    }
}

async fn options_collection() -> Response {
    ns(options_response(&["POST", "GET", "OPTIONS"]))
}

async fn options_item() -> Response {
    ns(options_response(&["GET", "PATCH", "DELETE", "OPTIONS"]))
}
