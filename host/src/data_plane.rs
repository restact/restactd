//! The bare-object data plane (the noun; ADR-0023).
//!
//! `GET /v1/<obj>` reads an object's stored representation (filtered to the
//! properties the caller may read); `PUT /v1/<obj>` merges string-valued
//! properties, honoring per-property write ACL/`final` and the per-tenant write
//! quota. Reserved `@`-namespace paths and `$`-prefixed system fields are refused.

use super::*;
use crate::http_util::{is_single_media_type, media_base};
use crate::preconditions::ReadPrecondition;

/// Is `ct` in the JSON family — `application/json`, `text/json`, or a `+json`
/// structured suffix (RFC 6839, e.g. `application/activity+json`)? Such a body is a
/// JSON noun (property-merge), not a binary blob.
fn is_json_media_type(ct: &str) -> bool {
    let base = media_base(ct);
    is_single_media_type(ct) && (base == "application/json" || base == "text/json" || base.ends_with("+json"))
}

/// A data-plane PUT whose body is JSON (not the binary blob path) and repeats a member name
/// is refused here. Call it after authentication, before any authority or lookup decision.
pub(crate) fn refuse_repeated_member(
    headers: &axum::http::HeaderMap,
    body: &[u8],
    path: &str,
) -> Option<Response> {
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_none_or(is_json_media_type);
    if body.is_empty() || !json {
        return None;
    }
    crate::strict_json::repeat_refusal(body, path)
}

/// Is `ct` a type a browser would execute as an active document (HTML / SVG / XML)?
/// A served blob of such a type is forced to download rather than render inline, to
/// neutralize a stored-XSS via a caller-chosen Content-Type on the host origin.
fn is_script_capable_media_type(ct: &str) -> bool {
    let base = media_base(ct);
    matches!(
        base.as_str(),
        "text/html" | "application/xhtml+xml" | "image/svg+xml" | "application/xml" | "text/xml"
    ) || base.ends_with("+xml")
}

/// The object data plane (the noun; ADR-0023, feature `data-plane`). `GET`
/// returns the object's stored representation as a JSON object (the properties
/// the caller may read); `PUT` merges a JSON object of string-valued properties,
/// honoring per-property write ACL and `final`. Values are strings until typed
/// values land (ADR-0136 D8). Object-level ownership/policy is intentionally minimal in v1
/// (reads filtered by per-property ACL; undeclared properties are public).
/// A weak ETag over an object's representation: the sha256 of its RFC 8785
/// canonical JSON. Stable for a given stored state + caller view, so it
/// drives `If-None-Match` (304) caching and `If-Match` (412) optimistic
/// concurrency on the data plane (ADR-0013 `conditional` level).
pub(crate) fn object_etag(attrs: &crate::store::Attrs) -> String {
    // RFC 8785 bytes (ADR-0136 D2): for an all-string map these equal serde_json's output.
    // `canonical_json` is total (it never refuses a value), so every state gets its own hash.
    let canonical = crate::canonical_json::canonical_json_map(attrs);
    format!("\"{}\"", crate::store::sha256_hex(&canonical))
}

/// Does the `If-Match` header value `want` admit the object's `current` state?
/// MIN-7: accept `*` (any existing object) OR a COMMA-LIST of validators (RFC 9110
/// §13.1.1), consistent with the management `:code` path — the data plane previously
/// compared a single exact ETag only. An absent object satisfies no `If-Match`.
pub(crate) fn if_match_satisfied(
    current: &Option<crate::store::Attrs>,
    want: &str,
) -> bool {
    match current {
        Some(attrs) => {
            if want.trim() == "*" {
                return true;
            }
            let tag = object_etag(attrs);
            want.split(',').any(|t| t.trim() == tag)
        }
        None => false,
    }
}

/// `invoke_error_to_problem`, with a malformed precondition header answered `400`.
fn write_error_to_problem(object_path: &str, e: InvokeError) -> Response {
    match e {
        InvokeError::Refused { code, detail } if code == crate::wasm_exec::MALFORMED_PRECONDITION => {
            problem(StatusCode::BAD_REQUEST, "invalid-input", detail, object_path)
        }
        // The 404 of a write or delete names object data, as a read's does.
        InvokeError::NotFound => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no object data at /v1/{object_path}"),
            object_path,
        ),
        e => invoke_error_to_problem(object_path, e),
    }
}

fn get_precondition_failed(object_path: &str) -> Response {
    invoke_error_to_problem(
        object_path,
        InvokeError::PreconditionFailed(format!(
            "If-Match did not match the current state of /v1/{object_path}"
        )),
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
    delegated: bool,
    origin: crate::ancestry_guard::CreateOrigin,
) -> Response {
    // The bare-object path must be a client-addressable object — not empty and
    // not in the reserved `@` namespace (the internal `@shared/<def>` storage
    // keys). Naming one directly would bypass the declaring property's ACL
    // (review C1/C2). Defense-in-depth: the executor rejects these too.
    if !is_addressable_object_path(object_path) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "object path is empty or uses the reserved '@' namespace".into(),
            object_path,
        );
    }
    // ADR-0109 D12: the delegation paths are reserved on every server, so no
    // object can be created there before the feature turns on and shadow the
    // routes. Reads fall through to the ordinary 404; every other method is the
    // same 404 the dark routes answer.
    if !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && crate::grants::is_reserved_object_path(object_path)
    {
        return problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no resource at /v1/{object_path}"),
            object_path,
        );
    }
    // ADR-0087 D4: is `object_path` under the configured secrets mount? `None`
    // (the feature not configured, the default) makes this always `false` —
    // byte-identical to before this ADR. Computed once here since both PUT
    // (create/rotate + the reserved-member refusals) and DELETE (purge-before-
    // reference) branch on it.
    let mount_match = crate::secrets::is_mount_path(state, object_path);
    match *method {
        Method::GET => {
            // One `get_attrs` → binary | JSON | absent (review Perf-M1): a single read
            // branches on `$blob` instead of `object_get_blob` (which re-read for every
            // JSON object) followed by `object_get`. Same ACL gates as before.
            use crate::executors::ObjectRepr;
            match state.exec.object_get_repr(object_path, principal) {
                ObjectRepr::Binary { content_type: ct, bytes } => {
                    let etag = format!("\"{}\"", store::sha256_hex(&bytes));
                    // Blob reads are ACL-gated per principal, so only a PRIVATE
                    // (browser) cache may hold them; the ETag revalidates after
                    // max-age. Without this a browser re-downloads every image on
                    // every page view (no Last-Modified → no heuristic caching).
                    // `Vary: Authorization` keys that private cache on the bearer
                    // token, so a shared browser can't serve one principal's blob
                    // to the next login within max-age.
                    let cache = HeaderValue::from_static("private, max-age=3600");
                    let vary = HeaderValue::from_static("authorization");
                    match pre.evaluate_read(Some(&etag)) {
                        Ok(()) => {}
                        Err(ReadPrecondition::Invalid(m)) => {
                            return problem(StatusCode::BAD_REQUEST, "invalid-input", m, object_path)
                        }
                        Err(ReadPrecondition::Failed) => return get_precondition_failed(object_path),
                        Err(ReadPrecondition::NotModified) => {
                            let mut r = empty_response(StatusCode::NOT_MODIFIED);
                            r.headers_mut().insert(axum::http::header::CACHE_CONTROL, cache);
                            r.headers_mut().insert(axum::http::header::VARY, vary);
                            if let Ok(hv) = HeaderValue::from_str(&etag) {
                                r.headers_mut().insert(axum::http::header::ETAG, hv);
                            }
                            return r;
                        }
                    }
                    let mut resp = octet_response(StatusCode::OK, bytes);
                    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, cache);
                    resp.headers_mut().insert(axum::http::header::VARY, vary);
                    if let Ok(hv) = HeaderValue::from_str(&ct) {
                        resp.headers_mut().insert(CONTENT_TYPE, hv);
                    }
                    resp.headers_mut()
                        .insert("x-content-type-options", HeaderValue::from_static("nosniff"));
                    // SECURITY (stored-XSS, review): a blob's bytes + Content-Type are
                    // CALLER-controlled and served on the host's own origin (default
                    // object policy is public-read; the site + API are same-origin).
                    // Harden EXACTLY like the verb output path (invoke.rs): a restrictive
                    // CSP neutralizes inline script in an HTML/SVG blob, and a
                    // script-capable type is forced to download (`Content-Disposition:
                    // attachment`). Images still display inline.
                    resp.headers_mut().insert(
                        "content-security-policy",
                        HeaderValue::from_static(
                            "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'",
                        ),
                    );
                    if is_script_capable_media_type(&ct) {
                        resp.headers_mut().insert(
                            axum::http::header::CONTENT_DISPOSITION,
                            HeaderValue::from_static("attachment"),
                        );
                    }
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        resp.headers_mut().insert(axum::http::header::ETAG, hv);
                    }
                    resp
                }
                ObjectRepr::Json(attrs) => {
                    // Conditional GET (ADR-0013 `conditional`): a weak ETag over the
                    // representation; an `If-None-Match` hit is a 304 (cache revalidation).
                    let etag = object_etag(&attrs);
                    match pre.evaluate_read(Some(&etag)) {
                        Ok(()) => {}
                        Err(ReadPrecondition::Invalid(m)) => {
                            return problem(StatusCode::BAD_REQUEST, "invalid-input", m, object_path)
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
                    let map: serde_json::Map<String, serde_json::Value> = attrs.into_iter().collect();
                    let mut resp = json_response(StatusCode::OK, serde_json::Value::Object(map));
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
                    format!("no object data at /v1/{object_path}"),
                    object_path,
                ),
                // restact#205: a store fault fails closed with a 5xx, never a 404.
                ObjectRepr::Fault => store_fault_problem(object_path),
                ObjectRepr::Integrity => blob_integrity_problem(object_path),
            }
        }
        Method::PUT => {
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
            // anonymous-mutation gate (both in `handle_v1`, before this function) and
            // after accessor dispatch (`handle_v1_inner`, which hands a `:update` accessor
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
            let is_binary = !body.is_empty()
                && content_type
                    .as_deref()
                    .map(|c| !is_json_media_type(c))
                    .unwrap_or(false);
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
                let n = body.len() as u64;
                // Two quota dimensions (review Sec-H2): the fuel/calls quota (as a JSON
                // PUT) AND the dedicated per-tenant STORAGE-bytes quota
                // (`RESTACT_QUOTA_STORAGE_BYTES`, ADR-0053). A blob lives off the
                // size-capped attribute map, so without a storage dimension a loop of
                // media PUTs is unmetered storage / denial-of-wallet. Storage is checked
                // BEFORE the write so an over-cap PUT is refused, not rolled back.
                if let Some(hit) = state
                    .exec
                    .quota_exceeded(tenant)
                    .or_else(|| state.exec.quota_storage_exceeded(tenant, n))
                {
                    return invoke_error_to_problem(object_path, InvokeError::Quota(hit));
                }
                let ct = content_type.clone().unwrap_or_default();
                return match state.exec.object_put_blob_origin(
                    object_path,
                    principal,
                    &ct,
                    body.to_vec(),
                    (pre != Preconditions::default()).then_some(pre),
                    origin,
                ) {
                    Ok(_created) => {
                        state.exec.quota_debit(tenant, 0); // one metered write (call count)
                        state.exec.quota_debit_storage(tenant, n); // the stored bytes
                        empty_response(StatusCode::NO_CONTENT)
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
            // NEVER caller-writable — on every PUT, value-bearing or not.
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
            // ADR-0087 D4/R1: a body carrying `value` on a mount path is the
            // mediated create/rotate — `value` forwards to the backend and is
            // zeroized; it is NEVER merged into the ordinary per-key loop below
            // (which would otherwise silently persist it as a plain string
            // property, exactly the exposure this feature exists to remove). A
            // body WITHOUT `value` on a mount path is an ordinary object write
            // of non-reserved members (R1 — load-bearing: the grant flow's
            // `$policy` PUT must keep working unchanged) and falls through to
            // the loop below untouched.
            if mount_match {
                if let Some(value_v) = obj.get("value") {
                    // ADR-0109 D13: a secret's value stays the user's to
                    // type. A delegated PUT carrying a `value` on a mount path is
                    // refused before anything reaches the backend; creating the
                    // reference (metadata, no value) is allowed.
                    if delegated {
                        return crate::delegation::bound(
                            object_path,
                            "a delegated token may not write a secret value",
                        );
                    }
                    // R2/D6.3: the mediation never accepts caller-supplied
                    // `$`-members alongside `value` — refused outright rather
                    // than silently stripped, so a confused/malicious client
                    // never sees a PARTIAL success (e.g. `value` rotated but
                    // `$policy` silently dropped).
                    if obj.keys().any(|k| crate::wasm_exec::props::is_reserved_property(k)) {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            "'$'- and '@'-prefixed members may not accompany 'value' on a secrets mount PUT".into(),
                            object_path,
                        );
                    }
                    let Some(value_str) = value_v.as_str() else {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            "'value' must be a string".into(),
                            object_path,
                        );
                    };
                    let mut other = std::collections::BTreeMap::new();
                    for (k, v) in obj {
                        if k == "value" {
                            continue;
                        }
                        match v.as_str() {
                            Some(s) => {
                                other.insert(k.clone(), s.into());
                            }
                            None => {
                                return problem(
                                    StatusCode::BAD_REQUEST,
                                    "invalid-input",
                                    format!("property '{k}' must be a string value"),
                                    object_path,
                                )
                            }
                        }
                    }
                    let tenant = principal.label();
                    if let Some(hit) = state.exec.quota_exceeded(tenant) {
                        return invoke_error_to_problem(object_path, InvokeError::Quota(hit));
                    }
                    let value_bytes = zeroize::Zeroizing::new(value_str.as_bytes().to_vec());
                    return match state.exec.secret_mount_put_origin(
                        object_path,
                        principal,
                        value_bytes,
                        other,
                        &pre,
                        origin,
                    ) {
                        Ok(_was_created) => {
                            state.exec.quota_debit(tenant, 0);
                            empty_response(StatusCode::NO_CONTENT)
                        }
                        Err(e) => write_error_to_problem(object_path, e),
                    };
                }
            }
            let mut incoming = std::collections::BTreeMap::new();
            // Members given `null` (feature `put-null-removes`): removed, under the authority
            // that sets them.
            let mut removals = std::collections::BTreeSet::new();
            for (k, v) in obj {
                if k == "$policy" && v.is_null() {
                    removals.insert(k.clone());
                    continue;
                }
                // `$policy` is the one reserved field a client may write: the object
                // owner setting the object-level authorization policy (ADR-0031).
                // Validate it here (well-formed doc, recognized matcher tokens) so a
                // typo is a 400, then store it canonicalized as a JSON string. The
                // authority to set it is enforced as the object's write policy in
                // `object_put`.
                if k == "$policy" {
                    if let Some(m) = store::policy_unknown_member(v) {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            format!("'$policy' has an unknown member '{m}'; the members are read, write, delete and inherit"),
                            object_path,
                        );
                    }
                    let rec: store::ObjectPolicyRecord = match serde_json::from_value(v.clone()) {
                        Ok(r) => r,
                        Err(e) => {
                            return problem(
                                StatusCode::BAD_REQUEST,
                                "invalid-input",
                                format!("'$policy' must be an object with read/write/delete arrays of subject tokens: {e}"),
                                object_path,
                            )
                        }
                    };
                    if !rec.all_tokens_valid() {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            "'$policy' contains an unrecognized subject matcher (use public/owner/sub:/role:/scope:/claim:)".into(),
                            object_path,
                        );
                    }
                    incoming.insert(k.clone(), serde_json::Value::from(serde_json::to_string(&rec).unwrap_or_default()));
                    continue;
                }
                // `$owner` is the second client-writable reserved field, but ownership
                // is fixed (ADR-0111 D1): only a restatement of the current owner by
                // the current owner is admitted, enforced in `check_object_write`.
                if k == "$owner" {
                    match v.as_str().map(str::trim) {
                        Some(s) if !s.is_empty() => {
                            incoming.insert(k.clone(), s.into());
                            continue;
                        }
                        _ => {
                            return problem(
                                StatusCode::BAD_REQUEST,
                                "invalid-input",
                                "'$owner' must be a non-empty subject string".into(),
                                object_path,
                            )
                        }
                    }
                }
                // Every other `$`- or `@`-prefixed name is in a reserved namespace,
                // host-managed and not client-writable (ADR-0023 / §13).
                if crate::wasm_exec::props::is_reserved_property(k) {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        "invalid-input",
                        format!("'{k}' is in a reserved namespace and cannot be set"),
                        object_path,
                    );
                }
                // ADR-0136 D6: any JSON value but a top-level `null` (which removes). The number
                // rule and normalization run on admission, so each stored state has one form.
                if v.is_null() {
                    removals.insert(k.clone());
                    continue;
                }
                match crate::canonical_json::normalize_value(v.clone()) {
                    Ok(nv) => {
                        incoming.insert(k.clone(), nv);
                    }
                    Err(e) => {
                        return problem(
                            StatusCode::BAD_REQUEST,
                            "invalid-input",
                            format!("property '{k}': {e}"),
                            object_path,
                        )
                    }
                }
            }
            // Conditional PUT: `If-Match` is optimistic concurrency — the write
            // proceeds only if the caller's ETag still matches the current
            // representation, else 412. `If-Match: *` requires the object to already
            // exist. ADR-0061 (feature `atomic-conditional`): the check is now
            // evaluated INSIDE the object's write lock (threaded into `object_put` as
            // `if_match`), so the compare and the write are one atomic step — two
            // racing conditional PUTs resolve to exactly one 204 and one 412, not the
            // old best-effort last-writer-wins window.
            // Meter client data-plane writes against the per-tenant quota so an
            // unauthenticated caller can't fill the store unbounded (review
            // H-sec3). Host-initiated seeding (bootstrap_docs) calls object_put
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
                // identically on both executor backends. The returned flag is unused
                // here.
                Ok(_was_created) => {
                    state.exec.quota_debit(tenant, 0);
                    empty_response(StatusCode::NO_CONTENT)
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
            // the verbs bound exactly here plus their shared state, fail-closed if any
            // is foreign-owned; `implicit` deletes only data.
            //
            // ADR-0087 D4/R5: on a mount path, DELETE purges the backend FIRST,
            // then removes the reference — `secret_mount_delete` owns that
            // ordering (and its own authorization pre-check) entirely; it is
            // not just `object_delete` with an extra step, so it is dispatched
            // here instead of falling through.
            if mount_match {
                return match state.exec.secret_mount_delete(object_path, principal, &pre, state.object_binding.is_coupled()) {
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
                // The `onDelete` hook (registrant authority + event auto-publish,
                // ADR-0035/0039) fires INSIDE the executor, after the delete (and any
                // coupled-mode cascade) commits — so a hook bound EXACTLY to a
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
            if let Ok(hv) = HeaderValue::from_str(&data_plane_methods(state, object_path).join(", ")) {
                resp.headers_mut().insert(axum::http::header::ALLOW, hv);
            }
            resp
        }
    }
}

/// The object metadata channel (ADR-0031): `GET /v1/<obj>?meta=<facet>`. Reads
/// object-level information that is deliberately NOT part of the representation
/// (concepts §13). The one facet today is `policy` — the object's `$policy`, gated
/// on manage authority (see [`Executor::object_policy`]); `$policy` is otherwise
/// write-only, so this is the read-back path. `raw` (from `?raw=1`, ADR-0034)
/// selects the STORED policy (only explicitly-set dimensions) over the EFFECTIVE
/// one (defaults filled). An unknown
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
) -> Response {
    // A reserved `@`-namespace / empty path is a malformed request, rejected here
    // with 400 — deliberately the SAME outcome as `data_plane_op`'s own guard, so
    // `?meta=policy` and a plain read agree on what a non-addressable path means.
    // `object_policy` re-checks this too (returning `None`), but that branch is
    // unreachable via `meta_op` — it is defense-in-depth for any direct caller of
    // the executor method.
    if !is_addressable_object_path(object_path) {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            "object path is empty or uses the reserved '@' namespace".into(),
            object_path,
        );
    }
    match facet {
        "policy" => match state.exec.object_policy(object_path, principal, raw) {
            Some((owner, rec, source)) => {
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
                // The `inherit` marker (raw view of a governing anchor) rides along
                // when the stored record carries it (`raw=1`), so a manager can see
                // that this object anchors a governed subtree.
                if raw && rec.inherit {
                    body["inherit"] = serde_json::Value::Bool(true);
                }
                json_response(StatusCode::OK, body)
            }
            None if state.exec.object_governance_fault(object_path) => {
                store_fault_problem(object_path)
            }
            None => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no readable object policy at /v1/{object_path}"),
                object_path,
            ),
        },
        // ADR-0109 D10: read-gated by the object's own `read`; a denial answers
        // exactly as a `GET` of the object does (the same `404` `not-found`).
        "provenance" => match state.exec.object_provenance(object_path, principal) {
            Some(body) => json_response(StatusCode::OK, body),
            None if state.exec.object_governance_fault(object_path) => {
                store_fault_problem(object_path)
            }
            None => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no object data at /v1/{object_path}"),
                object_path,
            ),
        },
        other => problem(
            StatusCode::BAD_REQUEST,
            "invalid-input",
            format!("unknown meta facet '{other}' (try 'policy' or 'provenance')"),
            object_path,
        ),
    }
}

/// restact#999: the `500` a binary read answers for a `$blob` reference whose bytes are missing
/// or corrupt. A fixed message: the sha and the store error are in the log only.
pub(crate) fn blob_integrity_problem(object_path: &str) -> Response {
    invoke_error_to_problem(
        object_path,
        InvokeError::Internal(crate::executors::DAMAGED_VALUE.to_string()),
    )
}

/// restact#205: the `503` a read answers when the object store failed (never a `404`).
pub(crate) fn store_fault_problem(object_path: &str) -> Response {
    invoke_error_to_problem(
        object_path,
        InvokeError::Unavailable("the object store could not be read".to_string()),
    )
}

/// `OPTIONS` for a bare object path: advertise the data-plane methods, plus any
/// accessor-only methods that a deployed accessor makes valid (ADR-0031/ADR-0037).
/// `GET`, `PUT`, `DELETE`, and `OPTIONS` always apply (stored data or accessor);
/// `POST` is advertised only when a `create` accessor resolves, and `PATCH` only
/// when a `set` or `update` accessor resolves, since without one they `405`.
pub(crate) fn options_data_plane(state: &Arc<AppState>, object_path: &str) -> Response {
    let methods = data_plane_methods(state, object_path);
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    if let Ok(hv) = HeaderValue::from_str(&methods.join(", ")) {
        resp.headers_mut().insert(axum::http::header::ALLOW, hv);
    }
    resp
}

/// The methods a bare object path supports: what `OPTIONS` reports and what the
/// data plane's `405` carries as `Allow` (RFC 9110 15.5.6).
pub(crate) fn data_plane_methods(state: &Arc<AppState>, object_path: &str) -> Vec<&'static str> {
    let resolves = |verb: &str| {
        state.accessor_dispatch
            && !crate::secrets::is_mount_path(state, object_path)
            && state.exec.resolve_kind(&format!("{object_path}:{verb}")).is_some()
    };
    let mut methods: Vec<&'static str> = vec!["GET"];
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
    methods
}
