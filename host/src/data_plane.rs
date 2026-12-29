//! The bare-object data plane (the noun; ADR-0023).
//!
//! `GET /act/<obj>` reads an object's stored representation (filtered to the
//! properties the caller may read); `PUT /act/<obj>` merges string-valued
//! properties, honoring per-property write ACL/`final` and the per-tenant write
//! quota. Reserved `@`-namespace paths and `$`-prefixed system fields are refused.

use super::*;
use crate::http_util::{is_json_media_type, is_single_media_type, json_bytes_response};
use crate::preconditions::ReadPrecondition;
use crate::site_checks::judge::Judge;
use crate::write_rules::{check_members, check_object_path, Members};

/// A data-plane PUT whose body is JSON (not the binary blob path) and repeats a member name
/// is refused here. Call it after authentication, before any authority or lookup decision.
pub(crate) fn refuse_repeated_member(headers: &axum::http::HeaderMap, body: &[u8], path: &str) -> Option<Response> {
    let json =
        headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).is_none_or(is_json_media_type);
    if body.is_empty() || !json {
        return None;
    }
    crate::strict_json::repeat_refusal(body, path)
}

/// Does the `If-Match` header value `want` admit the object's current tag? `current` is
/// `ExecCtx::current_etag`'s answer (`None` when absent or unreadable).
/// MIN-7: accept `*` (any existing object) OR a COMMA-LIST of validators (RFC 9110
/// §13.1.1), consistent with the management `:code` path — the data plane previously
/// compared a single exact ETag only. An absent object satisfies no `If-Match`.
pub(crate) fn if_match_satisfied(current: &Option<String>, want: &str) -> bool {
    match current {
        Some(tag) => {
            if want.trim() == "*" {
                return true;
            }
            want.split(',').any(|t| t.trim() == tag)
        }
        None => false,
    }
}

/// The pre-write call-quota check for the embedder's `RouteExecutor` blob write. The stored-bytes
/// cap is the store's, judged under the object lock (ADR-0152).
pub(crate) fn blob_put_quota_hit(
    exec: &dyn crate::executors::Executor,
    tenant: &str,
) -> Option<crate::quota::QuotaHit> {
    exec.quota_exceeded(tenant)
}

/// The caching fields of every answer of an object read, refusals included: what it says depends on who asks. A
/// `Cache-Control` the answer already has is kept, with `private` added for a signed-in caller where it has neither
/// that nor `no-store`. `Vary` gains the identity fields the host reads.
pub(crate) fn mark_object_read(state: &AppState, resp: &mut Response, signed_in: bool) {
    use axum::http::header::{CACHE_CONTROL, VARY};
    let headers = resp.headers_mut();
    let has = headers.get_all(CACHE_CONTROL).iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(", ");
    let kept_private = has.split(',').any(|d| matches!(d.trim().to_ascii_lowercase().as_str(), "no-store" | "private"));
    let cache = match (has.is_empty(), signed_in) {
        (true, true) => Some("private, no-cache".to_string()),
        (true, false) => Some("no-cache".to_string()),
        (false, true) if !kept_private => Some(format!("private, {has}")),
        (false, _) => None,
    };
    if let Some(v) = cache.and_then(|c| HeaderValue::from_str(&c).ok()) {
        headers.insert(CACHE_CONTROL, v);
    }
    let listed: Vec<String> = headers
        .get_all(VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    let identity = crate::discovery::identity_vary(state);
    let missing: Vec<&str> =
        identity.split(", ").filter(|name| !listed.iter().any(|l| l == "*" || l.eq_ignore_ascii_case(name))).collect();
    if !missing.is_empty() {
        if let Ok(v) = HeaderValue::from_str(&missing.join(", ")) {
            headers.append(VARY, v);
        }
    }
}

/// `invoke_error_to_problem`, with a malformed precondition header answered `400`.
fn write_error_to_problem(object_path: &str, e: InvokeError) -> Response {
    match e {
        InvokeError::Refused { code, detail } if code == crate::wasm_exec::MALFORMED_PRECONDITION => {
            problem(StatusCode::BAD_REQUEST, "invalid-input", detail, object_path)
        }
        // The 404 of a write or delete names object data, as a read's does.
        InvokeError::NotFound => {
            problem(StatusCode::NOT_FOUND, "not-found", format!("no object data at /act/{object_path}"), object_path)
        }
        e => invoke_error_to_problem(object_path, e),
    }
}

fn get_precondition_failed(object_path: &str) -> Response {
    invoke_error_to_problem(
        object_path,
        InvokeError::PreconditionFailed(format!("If-Match did not match the current state of /act/{object_path}")),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn data_plane_op(
    state: &Arc<AppState>,
    object_path: &str,
    method: &Method,
    principal: &Principal,
    body: Bytes,
    pre: Preconditions,
    content_type: Option<String>,
    // No arm reads it: a delegated token's secret write is refused at `seal`.
    _delegated: bool,
    origin: crate::ancestry_guard::CreateOrigin,
) -> Response {
    // The bare-object path must be a client-addressable object — not empty and
    // not in the reserved `@` namespace (the internal `@shared/<def>` storage
    // keys). Naming one directly would bypass the declaring property's ACL
    // (review C1/C2). Defense-in-depth: the executor rejects these too.
    if let Err(r) = check_object_path(object_path) {
        return r.into_response();
    }
    // ADR-0109 D12: the delegation paths are reserved on every server, so no
    // object can be created there before the feature turns on and shadow the
    // routes. Reads fall through to the ordinary 404; every other method is the
    // same 404 the dark routes answer.
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && crate::grants::is_reserved_object_path(object_path)
    {
        return problem(StatusCode::NOT_FOUND, "not-found", format!("no resource at /act/{object_path}"), object_path);
    }
    // ADR-0087 D4: is `object_path` under the configured secrets mount? `None`
    // (the feature not configured, the default) makes this always `false` —
    // byte-identical to before this ADR. Computed once here since both PUT
    // (create/rotate + the reserved-member refusals) and DELETE (purge-before-
    // reference) branch on it.
    let mount_match = crate::secrets::is_mount_path(state, object_path);
    if let Some(e) = state.exec.restore_refusal() {
        return invoke_error_to_problem(object_path, e);
    }
    match *method {
        Method::GET => {
            // One `get_attrs` → binary | JSON | absent: a single read branches on `$blob`.
            use crate::executors::ObjectRepr;
            // The site's checks on this read (ADR-0221). A host with none tests one `Option` here.
            let checked = state.site_checks.as_deref().map(|checks| (checks, format!("{object_path}:get")));
            let judge = checked.as_ref().and_then(|(checks, route)| {
                let covering = checks.covering(route, false)?;
                Some(Judge { covering, route, caller: principal, sender: None, asking: None })
            });
            // Each value is judged before its tag is compared, so a refused read is never a 304 or a 412.
            match state.exec.object_get_repr(object_path, principal) {
                ObjectRepr::Binary { content_type: ct, bytes, etag } => {
                    // Blob reads are ACL-gated per principal, so only a PRIVATE
                    // (browser) cache may hold them; the ETag revalidates after
                    // max-age. Without this a browser re-downloads every image on
                    // every page view (no Last-Modified → no heuristic caching).
                    // A covered value is revalidated, so its next use is judged again.
                    let cache = HeaderValue::from_static(match judge {
                        Some(_) => "private, no-cache",
                        None => "private, max-age=3600",
                    });
                    if let Some(Err(e)) = judge.as_ref().map(|j| j.stored_read(&bytes, &ct)) {
                        return invoke_error_to_problem(object_path, e);
                    }
                    match pre.evaluate_read(Some(&etag)) {
                        Ok(()) => {}
                        Err(ReadPrecondition::Invalid(m)) => {
                            let e = pre.refusal().unwrap_or(InvokeError::BadRequest(m));
                            return write_error_to_problem(object_path, e);
                        }
                        Err(ReadPrecondition::Failed) => return get_precondition_failed(object_path),
                        Err(ReadPrecondition::NotModified) => {
                            let mut r = empty_response(StatusCode::NOT_MODIFIED);
                            r.headers_mut().insert(axum::http::header::CACHE_CONTROL, cache);
                            if let Ok(hv) = HeaderValue::from_str(&etag) {
                                r.headers_mut().insert(axum::http::header::ETAG, hv);
                            }
                            return r;
                        }
                    }
                    let mut resp = octet_response(StatusCode::OK, bytes);
                    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, cache);
                    if let Ok(hv) = HeaderValue::from_str(&ct) {
                        resp.headers_mut().insert(CONTENT_TYPE, hv);
                    }
                    resp.headers_mut().insert("x-content-type-options", HeaderValue::from_static("nosniff"));
                    // SECURITY (stored-XSS, review): a blob's bytes + Content-Type are
                    // CALLER-controlled and served on the host's own origin (a
                    // policy may make it public; an embedder's UI may share that origin).
                    // Same CSP const and classifier as the verb output path (invoke.rs), but
                    // stricter on HTML: every script-capable type, text/html included, is an
                    // attachment here (a verb's text/html stays inline under the CSP for the
                    // docs pages and render-html). Images still display inline.
                    resp.headers_mut()
                        .insert("content-security-policy", HeaderValue::from_static(crate::http_util::STRICT_CSP));
                    if crate::http_util::is_script_capable_media_type(&ct) {
                        resp.headers_mut()
                            .insert(axum::http::header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment"));
                    }
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        resp.headers_mut().insert(axum::http::header::ETAG, hv);
                    }
                    resp
                }
                ObjectRepr::Json(attrs, etag) => {
                    let map: serde_json::Map<String, serde_json::Value> = attrs.into_iter().collect();
                    let members = serde_json::Value::Object(map);
                    // Serialized once, so the judged bytes are the sent bytes.
                    let judged = match &judge {
                        None => Err(members),
                        Some(judge) => {
                            let bytes = serde_json::to_vec(&members).unwrap_or_default();
                            if let Err(e) = judge.stored_read(&bytes, "application/json") {
                                return invoke_error_to_problem(object_path, e);
                            }
                            Ok(bytes)
                        }
                    };
                    // Conditional GET (ADR-0013 `conditional`): the ADR-0148 tag; an
                    // `If-None-Match` hit is a 304 (cache revalidation).
                    match pre.evaluate_read(Some(&etag)) {
                        Ok(()) => {}
                        Err(ReadPrecondition::Invalid(m)) => {
                            let e = pre.refusal().unwrap_or(InvokeError::BadRequest(m));
                            return write_error_to_problem(object_path, e);
                        }
                        Err(ReadPrecondition::Failed) => return get_precondition_failed(object_path),
                        Err(ReadPrecondition::NotModified) => {
                            let mut r = empty_response(StatusCode::NOT_MODIFIED);
                            if let Ok(hv) = HeaderValue::from_str(&etag) {
                                r.headers_mut().insert(axum::http::header::ETAG, hv);
                            }
                            return r;
                        }
                    }
                    let mut resp = match judged {
                        Ok(bytes) => json_bytes_response(StatusCode::OK, bytes),
                        Err(members) => json_response(StatusCode::OK, members),
                    };
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        resp.headers_mut().insert(axum::http::header::ETAG, hv);
                    }
                    resp
                }
                // RFC 9110 13.2.1: preconditions apply only where the response
                // without them would be 2xx or 412, so an absent or unreadable
                // object is the plain 404 whatever the headers say.
                ObjectRepr::Absent => problem(
                    StatusCode::NOT_FOUND,
                    "not-found",
                    format!("no object data at /act/{object_path}"),
                    object_path,
                ),
                // restact#205: a store fault fails closed with a 5xx, never a 404.
                ObjectRepr::Refused(e) => invoke_error_to_problem(object_path, e),
                ObjectRepr::Fault => store_fault_problem(object_path),
                ObjectRepr::Integrity => blob_integrity_problem(object_path),
            }
        }
        Method::PUT => {
            // Nothing is written below a mount path (restactd#2531): the path alone decides, ahead of every check on
            // the body. Only the query refusal answers first.
            if crate::secrets::is_below_mount_path(state, object_path) {
                let query = pre.refused_parameter.as_ref().and_then(|_| pre.refusal());
                let below = || InvokeError::BadRequest(crate::secrets::BELOW_MOUNT_REFUSAL.into());
                return write_error_to_problem(object_path, query.unwrap_or_else(below));
            }
            // ADR-0087: a slot on the mount must be nameable in a connector's `secretRefs`;
            // any other path is refused before a body is read, anything is created or a
            // backend is asked. The check reads the path alone, so it answers alike whether or
            // not the slot exists.
            if mount_match && !crate::egress::valid_object_path(object_path) {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "a secrets mount path must be printable ASCII with no space or any of ':?#%\\', and no empty, '.' or '..' segment".into(),
                    object_path,
                );
            }
            // A blank or malformed media type (`Content-Type:`, `;charset=...`, a comma-joined
            // list, `x+json`) is no type.
            // A control character (a tab is legal in a field value) passes through to the blob
            // write's own guard, which answers 422 (ADR-0126 D3); it is never read as JSON.
            let content_type = content_type
                .filter(|c| is_single_media_type(c) || (c.chars().any(char::is_control) && !c.contains(',')));
            // Binary PUT (ADR-0053): a non-JSON Content-Type stores the body as
            // the object's binary representation (blob + `$blob` reference, object-write
            // gated, size-capped). A JSON Content-Type is the property-merge noun below.
            // A non-empty body with NO Content-Type is refused 415 (#660): a filter that
            // inspects only requests labelled JSON would otherwise let an unlabelled body
            // through unread, and the host would apply it as JSON. The check reads the body
            // length and headers only and runs after authentication and the M3
            // anonymous-mutation gate (both in `handle_act`, before this function) and
            // after accessor dispatch (`handle_act_inner`, which hands a `:update` accessor
            // the body unparsed), ahead of every store access. An empty
            // body keeps its own 400. Metered against the per-tenant write quota like a
            // JSON PUT.
            if !body.is_empty() && content_type.is_none() {
                return problem(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "invalid-input",
                    "a PUT body needs a Content-Type: application/json (or a +json type) to merge properties, or the value's own media type to store a binary value".into(),
                    object_path,
                );
            }
            // Binary iff a non-empty body carries a Content-Type that is NOT in the JSON
            // family. The check matches the structured-suffix convention (RFC 6839) so a
            // federation document like `application/activity+json` / `application/ld+json`
            // is stored as a queryable JSON noun, not an opaque blob (review M6).
            let is_binary =
                !body.is_empty() && content_type.as_deref().map(|c| !is_json_media_type(c)).unwrap_or(false);
            // ADR-0087 R1: a non-JSON (blob) PUT on a mount path is refused — a
            // blob is content-addressed stored bytes, i.e. a persisted value,
            // exactly what this mount exists to prevent.
            if is_binary && mount_match {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "a binary (non-JSON) PUT is refused on a secrets mount path".into(),
                    object_path,
                );
            }
            if is_binary {
                let tenant = principal.label();
                // The fuel/calls quota as for a JSON PUT. The stored-bytes quota
                // (`RESTACT_QUOTA_STORAGE_BYTES`, ADR-0152) is the store's, checked under the
                // object lock in the write itself.
                if let Some(hit) = state.exec.quota_exceeded(tenant) {
                    return invoke_error_to_problem(object_path, InvokeError::Quota(hit));
                }
                // The store charges the stored bytes to the row's owner under the object lock (ADR-0152).
                let ct = content_type.clone().unwrap_or_default();
                return match state.exec.object_put_blob_origin(
                    object_path,
                    principal,
                    &ct,
                    body.to_vec(),
                    (pre != Preconditions::default()).then_some(pre),
                    origin,
                ) {
                    Ok(created) => {
                        state.exec.quota_debit(tenant, 0); // one metered write (call count)
                        put_success(created)
                    }
                    Err(e) => write_error_to_problem(object_path, e),
                };
            }
            let parsed: serde_json::Value = match crate::strict_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        "invalid-input",
                        format!("body must be a JSON object: {e}"),
                        object_path,
                    )
                }
            };
            let Some(obj) = parsed.as_object() else {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "body must be a JSON object of properties".into(),
                    object_path,
                );
            };
            // ADR-0087 D4/R1: on a mount path, `version` is mediation-owned and
            // NEVER caller-writable — on every PUT, whatever else its body carries.
            // Checked before ANYTHING else on a mount path so a client can never
            // observe a partial merge of it.
            if mount_match && obj.contains_key("version") {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    "'version' is mediation-owned on a secrets mount and cannot be set directly".into(),
                    object_path,
                );
            }
            // ADR-0087 R1: a value enters a secrets mount through `seal` alone. Every other member is an ordinary object
            // write (a grant's `$policy` among them).
            if mount_match && obj.contains_key("value") {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "invalid-input",
                    format!(
                        "a secret value is not written with PUT on a secrets mount; send it to the 'seal' verb: POST /act/{object_path}:seal"
                    ),
                    object_path,
                );
            }
            // Shared with every other write door (ADR-0193 D15).
            let Members { incoming, removals } = match check_members(obj, object_path, state.policy_inheritance) {
                Ok(m) => m,
                Err(r) => return r.into_response(),
            };
            // Conditional PUT: `If-Match` is optimistic concurrency — the write
            // proceeds only if the caller's ETag still matches the current
            // representation, else 412. `If-Match: *` requires the object to already
            // exist. ADR-0061 (feature `atomic-conditional`): the check is now
            // evaluated INSIDE the object's write lock (threaded into `object_put` as
            // `if_match`), so the compare and the write are one atomic step — two
            // racing conditional PUTs resolve to exactly one 204 and one 412, not the
            // old best-effort last-writer-wins window.
            // Meter client data-plane writes against the per-tenant quota so an
            // unauthenticated caller can't fill the store unbounded. Host-initiated seeding (`seed.rs`) calls object_put
            // directly and is intentionally NOT metered here.
            let tenant = principal.label();
            if let Some(hit) = state.exec.quota_exceeded(tenant) {
                return invoke_error_to_problem(object_path, InvokeError::Quota(hit));
            }
            match state.exec.object_put_origin(
                object_path,
                principal,
                incoming,
                removals,
                (pre != Preconditions::default()).then_some(pre),
                origin,
            ) {
                // The create-vs-change classification and the `on{Create,Change}`
                // hook (registrant authority + event auto-publish, ADR-0035/0039)
                // both happen INSIDE the executor's write path, under the object
                // lock — so they can't race a concurrent first PUT and behave
                // identically on both executor backends. The returned flag selects
                // the status: 201 when the PUT created the object, 204 on a replace.
                Ok(was_created) => {
                    state.exec.quota_debit(tenant, 0);
                    put_success(was_created)
                }
                Err(e) => write_error_to_problem(object_path, e),
            }
        }
        Method::DELETE => {
            // A conditional DELETE (`If-Match` / `If-None-Match`) refuses to delete an
            // object whose state does not satisfy the precondition, `412` on a
            // mismatch. ADR-0061 (feature `atomic-conditional`): `object_delete`
            // evaluates the precondition INSIDE the same lock as the existence,
            // policy and bound-verb gates, so a conditional delete and a racing
            // conditional write can't both win.
            // Existence (404) and the object-level delete gate (403, default
            // owner-only via `$policy.delete`; ADR-0031) are enforced inside
            // `object_delete` under the object lock — atomic with the delete, so the
            // decision can't race a concurrent write (TOCTOU). The 403 does not name
            // the owner (SEC-4). Anonymous-open is transparent; ownership bites under
            // auth. A coupled object-binding mode (ADR-0030) additionally cascades to
            // the verbs anchored here and clears the shared state stored there, fail-closed
            // if any verb is foreign-owned; `implicit` deletes only data.
            //
            // ADR-0087 D4/R5: on a mount path, DELETE purges the backend FIRST,
            // then removes the reference — `secret_mount_delete` owns that
            // ordering (and its own authorization pre-check) entirely; it is
            // not just `object_delete` with an extra step, so it is dispatched
            // here instead of falling through.
            if mount_match {
                return match state.exec.secret_mount_delete(
                    object_path,
                    principal,
                    &pre,
                    state.object_binding.is_coupled(),
                ) {
                    Ok(()) => empty_response(StatusCode::NO_CONTENT),
                    Err(e) => write_error_to_problem(object_path, e),
                };
            }
            let cascade = state.object_binding.is_coupled();
            match state.exec.object_delete(
                object_path,
                principal,
                cascade,
                (pre != Preconditions::default()).then_some(&pre),
            ) {
                // The `onDelete` bus event is recorded inside the executor BEFORE the store delete
                // (restact#983), and the `onDelete` hook (registrant authority, ADR-0035/0039) fires
                // there after the delete (and any coupled-mode cascade) commits — so a hook bound EXACTLY to a
                // cascaded object won't resolve (it was removed) while a `{id}`/
                // ancestor hook survives and fires.
                Ok(()) => empty_response(StatusCode::NO_CONTENT),
                Err(e) => write_error_to_problem(object_path, e),
            }
        }
        _ => {
            let mut resp = problem(
                StatusCode::METHOD_NOT_ALLOWED,
                "method-not-allowed",
                "the object data plane supports GET (read), PUT (write), and DELETE".into(),
                object_path,
            );
            let methods = match data_plane_methods(state, object_path) {
                Ok(methods) => methods,
                Err(unavailable) => return *unavailable,
            };
            if let Ok(hv) = HeaderValue::from_str(&methods.join(", ")) {
                resp.headers_mut().insert(axum::http::header::ALLOW, hv);
            }
            resp
        }
    }
}

/// The object metadata channel (ADR-0031): `GET /act/<obj>?meta=<facet>`. Reads
/// object-level information that is deliberately NOT part of the representation
/// (concepts §13). `policy` is the object's `$policy`, gated
/// on manage authority (see [`Executor::object_policy`]); `$policy` is otherwise
/// write-only, so this is the read-back path. `provenance` and `access` are read-gated.
/// `raw` (from `?raw=1`, ADR-0034) selects the members the object's own `$policy` sets over the EFFECTIVE policy
/// (defaults filled, with `owner` and `source`). An unknown
/// facet is `400`; a denied or non-existent object is `404`
/// (absent-indistinguishable; no oracle).
///
/// This is structurally like the verb `:policy`/`:meta` sub-resources (metadata on
/// a side channel), but **deliberately NOT a verbatim mirror**: the verb `:policy`
/// GET is a *read* gate returning `401`/`403` on denial, whereas this object
/// channel is a *manage (write)* gate returning `404` — object existence is not
/// otherwise discoverable, so a `403` here would be an existence oracle. Keep the
/// `404`; do not "harmonize" it to the verb plane's `403`.
pub(crate) fn meta_op(
    state: &Arc<AppState>,
    object_path: &str,
    facet: &str,
    principal: &Principal,
    raw: bool,
    may_change: bool,
) -> Response {
    // A reserved `@`-namespace / empty path is a malformed request, rejected here
    // with 400 — deliberately the SAME outcome as `data_plane_op`'s own guard, so
    // `?meta=policy` and a plain read agree on what a non-addressable path means.
    // `object_policy` re-checks this too (returning `None`), but that branch is
    // unreachable via `meta_op` — it is defense-in-depth for any direct caller of
    // the executor method.
    if let Err(r) = check_object_path(object_path) {
        return r.into_response();
    }
    match facet {
        // The set of `$policy` is refused to an anonymous caller under any auth (the M3 posture), so
        // its readback is too: an ownerless object is owned by `anonymous`, which must not read it.
        "policy" if state.is_anonymous_under_auth(principal) => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no readable object policy at /act/{object_path}"),
            object_path,
        ),
        "policy" => match state.exec.object_policy(object_path, principal, raw) {
            Err(e) => read_fault_problem(object_path, e),
            Ok(Some(crate::executors::PolicyReadback { owner, record: rec, source, read_from, list_from })) => {
                let body = if raw {
                    // Only the members set (an unset list is left out), so the answer can be sent back as `$policy`.
                    serde_json::json!(rec)
                } else {
                    let mut body = serde_json::json!({
                        "owner": owner,
                        "read": rec.read,
                        "write": rec.write,
                        "delete": rec.delete,
                    });
                    // Additive governance-source field (ADR-0062), present only when
                    // policy inheritance is enabled — `"self"`, `"default"`, or the
                    // governing anchor's path. Omitted otherwise → byte-identical output.
                    if let Some(src) = source {
                        body["source"] = serde_json::Value::String(src);
                    }
                    if let Some(folder) = read_from {
                        body["readFrom"] = serde_json::Value::String(folder);
                    }
                    // Shown only where a list decides; without one, listing follows `read` (ADR-0228).
                    if let Some(list) = rec.list {
                        body["list"] = serde_json::json!(list);
                    }
                    if let Some(folder) = list_from {
                        body["listFrom"] = serde_json::Value::String(folder);
                    }
                    // The executor decides whether a list is shown (ADR-0223 D10).
                    if let Some(publish) = rec.publish {
                        body["publish"] = serde_json::json!(publish);
                    }
                    body
                };
                json_response(StatusCode::OK, body)
            }
            Ok(None) if state.exec.object_governance_fault(object_path) => store_fault_problem(object_path),
            Ok(None) => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no readable object policy at /act/{object_path}"),
                object_path,
            ),
        },
        // ADR-0109 D10: read-gated by the object's own `read`; a denial answers
        // exactly as a `GET` of the object does (the same `404` `not-found`).
        "provenance" => match state.exec.object_provenance(object_path, principal) {
            Err(e) => read_fault_problem(object_path, e),
            Ok(Some(body)) => json_response(StatusCode::OK, body),
            Ok(None) if state.exec.object_governance_fault(object_path) => store_fault_problem(object_path),
            Ok(None) => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no object data at /act/{object_path}"),
                object_path,
            ),
        },
        // The caller's own access (ADR-0201): a refusal is the `GET`'s, so it is no oracle; `may_change`
        // (the request's own bounds) only turns `write`, `delete` and `manage` false.
        "access" => match state.exec.object_access(object_path, principal) {
            Err(e @ InvokeError::Forbidden(_)) => invoke_error_to_problem(object_path, e),
            Err(e) => read_fault_problem(object_path, e),
            Ok(Some(a)) => {
                // Below a mount path nothing is written; a delete still is.
                let may_write = may_change && !crate::secrets::is_below_mount_path(state, object_path);
                let mut resp = json_response(
                    StatusCode::OK,
                    serde_json::json!({
                        "read": a.read,
                        "write": a.write && may_write,
                        "delete": a.delete && may_change,
                        "manage": a.manage && may_write,
                    }),
                );
                // The answer depends on the credential, its grant and the scope, none of which an
                // entity tag covers.
                resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                resp
            }
            Ok(None) if state.exec.object_governance_fault(object_path) => store_fault_problem(object_path),
            Ok(None) => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no object data at /act/{object_path}"),
                object_path,
            ),
        },
        other => problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("unknown meta facet '{other}' (try 'policy', 'provenance' or 'access')"),
            object_path,
        ),
    }
}

/// The success status of a data-plane `PUT`: `201 Created` when it created the
/// object, `204 No Content` when it replaced one. No body, no `Location`.
fn put_success(was_created: bool) -> Response {
    empty_response(if was_created { StatusCode::CREATED } else { StatusCode::NO_CONTENT })
}

/// restact#999: the `500` a binary read answers for a `$blob` reference whose bytes are missing
/// or corrupt. A fixed message: the sha and the store error are in the log only.
pub(crate) fn blob_integrity_problem(object_path: &str) -> Response {
    invoke_error_to_problem(object_path, InvokeError::Internal(crate::executors::DAMAGED_VALUE.to_string()))
}

/// restact#205: the `503` a read answers when the object store failed (never a `404`).
pub(crate) fn store_fault_problem(object_path: &str) -> Response {
    invoke_error_to_problem(object_path, InvokeError::Unavailable("the object store could not be read".to_string()))
}

/// The problem for a failed object read: a retryable refusal keeps its own detail and `Retry-After`.
pub(crate) fn read_fault_problem(object_path: &str, e: InvokeError) -> Response {
    match e {
        InvokeError::Busy { .. } => invoke_error_to_problem(object_path, e),
        _ => store_fault_problem(object_path),
    }
}

/// `OPTIONS` for a bare object path: advertise the data-plane methods, plus any
/// accessor-only methods that a deployed accessor makes valid (ADR-0031/ADR-0037).
/// `GET`, `PUT`, `DELETE`, and `OPTIONS` always apply (stored data or accessor);
/// `POST` is advertised only when a `create` accessor resolves, and `PATCH` only
/// when a `set` or `update` accessor resolves, since without one they `405`.
pub(crate) fn options_data_plane(state: &Arc<AppState>, object_path: &str) -> Response {
    let methods = match data_plane_methods(state, object_path) {
        Ok(methods) => methods,
        Err(unavailable) => return *unavailable,
    };
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    if let Ok(hv) = HeaderValue::from_str(&methods.join(", ")) {
        resp.headers_mut().insert(axum::http::header::ALLOW, hv);
    }
    resp
}

/// The methods a bare object path supports: what `OPTIONS` reports and what the
/// data plane's `405` carries as `Allow` (RFC 9110 15.5.6). `Err` where a method would be left out on a look-up
/// that does not count.
pub(crate) fn data_plane_methods(state: &Arc<AppState>, object_path: &str) -> Result<Vec<&'static str>, Box<Response>> {
    let accessors = state.accessor_dispatch
        && !crate::secrets::is_mount_path(state, object_path)
        && !crate::secrets::is_below_mount_path(state, object_path);
    let note = crate::invoke::lookup_note(state);
    let resolves = |verb: &str| accessors && state.exec.resolve_kind(&format!("{object_path}:{verb}")).is_some();
    let mut methods: Vec<&'static str> = vec!["GET", "HEAD"];
    if resolves("create") {
        methods.push("POST");
    }
    methods.push("PUT");
    // PATCH dispatches to `:set` (partial/property write) then `:update` (ADR-0037),
    // so advertise it if either resolves.
    if resolves("set") || resolves("update") {
        methods.push("PATCH");
    }
    methods.push("DELETE");
    methods.push("OPTIONS");
    if accessors && !(methods.contains(&"POST") && methods.contains(&"PATCH")) {
        if let Some(unavailable) = crate::invoke::miss_response(state, note, object_path) {
            return Err(Box::new(unavailable));
        }
    }
    Ok(methods)
}
