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
pub(crate) fn data_plane_op(
    state: &Arc<AppState>,
    object_path: &str,
    method: &Method,
    principal: &Principal,
    body: Bytes,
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
                let map: serde_json::Map<String, serde_json::Value> = attrs
                    .into_iter()
                    .map(|(k, v)| (k, serde_json::Value::String(v)))
                    .collect();
                json_response(StatusCode::OK, serde_json::Value::Object(map))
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
        Method::DELETE => {
            // `object_owner` is `Some` iff the object exists (every object carries
            // `$owner`), so one small read answers BOTH existence (404) and the
            // owner-only delete check (mirroring `object_put`'s first-writer-owns
            // rule) — no O(N) index scan (PERF-2). The 403 does not name the owner
            // (SEC-4). Anonymous-open is transparent; ownership bites under auth.
            let caller = principal.label();
            match state.exec.object_owner(object_path) {
                None => {
                    return problem(
                        StatusCode::NOT_FOUND,
                        "not-found",
                        format!("no object data at /v1/{object_path}"),
                        object_path,
                    )
                }
                Some(owner) if owner.as_str() != caller => {
                    return problem(
                        StatusCode::FORBIDDEN,
                        "forbidden",
                        format!("'{caller}' may not delete object '{object_path}'"),
                        object_path,
                    )
                }
                Some(_) => {}
            }
            // A coupled object-binding mode (ADR-0030) treats the object as the
            // entity that owns its verbs: cascade to the verbs bound exactly here
            // plus their shared state — fail-closed if any is foreign-owned (the
            // executor re-checks under the object lock). `implicit` deletes only data.
            let cascade = state.object_binding.is_coupled();
            match state.exec.object_delete(object_path, principal, cascade) {
                Ok(()) => empty_response(StatusCode::NO_CONTENT),
                Err(e) => invoke_error_to_problem(object_path, e),
            }
        }
        _ => problem(
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed",
            "the object data plane supports GET (read), PUT (write), and DELETE".into(),
            object_path,
        ),
    }
}

/// `OPTIONS` for a bare object path: advertise the data-plane methods.
pub(crate) fn options_data_plane() -> Response {
    let mut resp = empty_response(StatusCode::NO_CONTENT);
    resp.headers_mut()
        .insert(axum::http::header::ALLOW, HeaderValue::from_static("GET, PUT, DELETE, OPTIONS"));
    resp
}
