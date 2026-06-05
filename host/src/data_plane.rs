//! The bare-object data plane (the noun; ADR-0023).
//!
//! `GET /v1/<obj>` reads an object's stored representation (filtered to the
//! properties the caller may read); `PUT /v1/<obj>` merges string-valued
//! properties, honoring per-property write ACL/`final` and the per-tenant write
//! quota. Reserved `@`-namespace paths and `$`-prefixed system fields are refused.

use super::*;

/// The object data plane (the noun; ADR-0023, feature `data-plane`). `GET`
/// returns the object's stored representation as a JSON object (the properties
/// the caller may read); `PUT` merges a JSON object of string-valued properties,
/// honoring per-property write ACL and `final`. Values are strings (the v1
/// property model). Object-level ownership/policy is intentionally minimal in v1
/// (reads filtered by per-property ACL; undeclared properties are public).
/// A weak ETag over an object's representation: the sha256 of its canonical
/// (BTreeMap-ordered) JSON. Stable for a given stored state + caller view, so it
/// drives `If-None-Match` (304) caching and `If-Match` (412) optimistic
/// concurrency on the data plane (ADR-0013 `conditional` level).
fn object_etag(attrs: &std::collections::BTreeMap<String, String>) -> String {
    let canonical = serde_json::to_vec(attrs).unwrap_or_default();
    format!("\"{}\"", crate::store::sha256_hex(&canonical))
}

pub(crate) fn data_plane_op(
    state: &Arc<AppState>,
    object_path: &str,
    method: &Method,
    principal: &Principal,
    body: Bytes,
    if_match: Option<String>,
    if_none_match: Option<String>,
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
    match *method {
        Method::GET => match state.exec.object_get(object_path, principal) {
            Some(attrs) => {
                // Conditional GET (ADR-0013 `conditional`): a weak ETag over the
                // representation; an `If-None-Match` hit is a 304 (cache revalidation).
                let etag = object_etag(&attrs);
                if if_none_match.as_deref() == Some(etag.as_str()) {
                    let mut r = empty_response(StatusCode::NOT_MODIFIED);
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        r.headers_mut().insert(axum::http::header::ETAG, hv);
                    }
                    return r;
                }
                let map: serde_json::Map<String, serde_json::Value> = attrs
                    .into_iter()
                    .map(|(k, v)| (k, serde_json::Value::String(v)))
                    .collect();
                let mut resp = json_response(StatusCode::OK, serde_json::Value::Object(map));
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    resp.headers_mut().insert(axum::http::header::ETAG, hv);
                }
                resp
            }
            None => problem(
                StatusCode::NOT_FOUND,
                "not-found",
                format!("no object data at /v1/{object_path}"),
                object_path,
            ),
        },
        Method::PUT => {
            let parsed: serde_json::Value = match serde_json::from_slice(&body) {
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
                    "body must be a JSON object of string-valued properties".into(),
                    object_path,
                );
            };
            let mut incoming = std::collections::BTreeMap::new();
            for (k, v) in obj {
                // `$`-prefixed names are reserved system fields (e.g. `$owner`),
                // host-managed and not client-writable (ADR-0023 / concepts §13).
                if k.starts_with('$') {
                    return problem(
                        StatusCode::BAD_REQUEST,
                        "invalid-input",
                        format!("'{k}' is a reserved system field and cannot be set"),
                        object_path,
                    );
                }
                match v.as_str() {
                    Some(s) => {
                        incoming.insert(k.clone(), s.to_string());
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
            // Conditional PUT (ADR-0013 `conditional`): `If-Match` is optimistic
            // concurrency — the write proceeds only if the caller's ETag still
            // matches the current representation, else 412 (someone else changed
            // it). `If-Match: *` requires the object to already exist. The
            // check→write window is not locked (last-writer-wins underneath), which
            // is honest for the advertised `conditional` level.
            if let Some(want) = if_match.as_deref() {
                let current = state.exec.object_get(object_path, principal);
                let matches = match (&current, want) {
                    (Some(_), "*") => true,
                    (Some(attrs), w) => object_etag(attrs) == w,
                    (None, _) => false, // absent object can't satisfy If-Match
                };
                if !matches {
                    return problem(
                        StatusCode::PRECONDITION_FAILED,
                        "precondition-failed",
                        format!("If-Match did not match the current state of /v1/{object_path}"),
                        object_path,
                    );
                }
            }
            // Meter client data-plane writes against the per-tenant quota so an
            // unauthenticated caller can't fill the store unbounded (review
            // H-sec3). Host-initiated seeding (bootstrap_docs) calls object_put
            // directly and is intentionally NOT metered here.
            let tenant = principal.label();
            if state.exec.quota_exceeded(tenant) {
                return invoke_error_to_problem(object_path, InvokeError::Quota);
            }
            match state.exec.object_put(object_path, principal, incoming) {
                Ok(()) => {
                    state.exec.quota_debit(tenant, 0);
                    empty_response(StatusCode::NO_CONTENT)
                }
                Err(e) => invoke_error_to_problem(object_path, e),
            }
        }
        _ => problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            "the object data plane supports GET (read) and PUT (write)".into(),
            object_path,
        ),
    }
}

/// `OPTIONS` for a bare object path: advertise the data-plane methods.
pub(crate) fn options_data_plane() -> Response {
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    resp.headers_mut()
        .insert(axum::http::header::ALLOW, HeaderValue::from_static("GET, PUT, OPTIONS"));
    resp
}
