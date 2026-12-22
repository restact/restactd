//! The HTTP edge of the secrets mount's server-provided `seal` (ADR-0087), the one request that carries a secret value.
//! It answers its route itself, so the body never becomes a verb's input, which an idempotency claim, an operation
//! record or a ledger could store. Every refusal before the parse is decided on the request alone, so none says
//! whether the slot exists. No response, log line or panic message here may quote the body.

use crate::*;

/// The members of a `seal` body. No `Debug`: it holds the value.
struct SealInput {
    value: zeroize::Zeroizing<Vec<u8>>,
    if_version: Option<String>,
}

/// What the edge reads of a request to a `seal` route, after authentication.
pub(crate) struct SealRequest<'a> {
    pub(crate) method: &'a Method,
    pub(crate) object_path: &'a str,
    pub(crate) route: &'a str,
    pub(crate) principal: Principal,
    pub(crate) delegated: bool,
    pub(crate) params: &'a HashMap<String, String>,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) deadline: Option<std::time::Instant>,
    pub(crate) write_scope: Option<&'a crate::write_scope::WriteScope>,
}

pub(crate) async fn answer(state: &Arc<AppState>, request: SealRequest<'_>, body: Bytes) -> Response {
    let (method, route) = (request.method, request.route);
    let who = request.principal.label().to_string();
    let response = match refuse_request(state, &request) {
        Some(refusal) => refusal,
        None => seal(state, request, body).await,
    };
    access_log(method.as_str(), &format!("/act/{route}"), &who, response.status());
    response
}

/// The refusals that read no body and no stored state, in the order they are decided.
fn refuse_request(state: &Arc<AppState>, request: &SealRequest<'_>) -> Option<Response> {
    let SealRequest { method, object_path, route, principal, delegated, params, headers, write_scope, .. } = request;
    let invalid = |detail: &str| problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), route);
    // A `GET` is refused here, so a value in `?input=` is never read.
    if **method != Method::POST {
        let mut refusal =
            problem(StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed", "seal takes POST".into(), route);
        refusal.headers_mut().insert(axum::http::header::ALLOW, HeaderValue::from_static("POST, OPTIONS"));
        return Some(refusal);
    }
    if let Some(refusal) = deny_anonymous_mutation(state, principal, method)
        .or_else(|| sub_tokens::enforce_object_scope(principal, &Method::PUT, object_path, false, false, route))
    {
        return Some(refusal);
    }
    // ADR-0109 D13: a secret's value stays the user's to type.
    if *delegated {
        return Some(delegation::bound(route, "a delegated token may not write a secret value"));
    }
    if let Some(refusal) = write_scope.and_then(|scope| crate::write_scope::refuse_own_write(scope, object_path)) {
        return Some(refusal);
    }
    if let Some(name) = params.keys().min() {
        return Some(refuse_parameter(name, route));
    }
    if Preconditions::any_header(headers) {
        return Some(invalid(
            "seal does not accept If-Match or If-None-Match; for a conditional write, send \"ifVersion\" in the body",
        ));
    }
    // Refused on presence: a key would claim a record derived from the body.
    if headers.contains_key("idempotency-key") {
        return Some(invalid("seal does not accept Idempotency-Key; resend without it, with \"ifVersion\" if needed"));
    }
    // An operation record would hold the value, so every `Prefer` line is read, in any case.
    if headers
        .get_all("prefer")
        .iter()
        .any(|line| String::from_utf8_lossy(line.as_bytes()).to_ascii_lowercase().contains("respond-async"))
    {
        return Some(invalid("seal does not run as an operation; resend without Prefer: respond-async"));
    }
    if !crate::egress::valid_object_path(object_path) {
        return Some(invalid(
            "a secrets mount path must be printable ASCII with no space or any of ':?#%\\', and no empty, '.' or '..' segment",
        ));
    }
    None
}

fn refuse_parameter(name: &str, route: &str) -> Response {
    // Cut as a verb call's refusal is (ADR-0207 D5), so a long name is not echoed whole.
    let name: String = name.chars().take(crate::query_params::NAME_ECHO_CHARS).collect();
    let detail = format!("seal takes no query parameter '{name}'");
    let mut body = problem_value(StatusCode::BAD_REQUEST, "invalid-input", detail.clone(), route);
    body["errors"] = serde_json::json!([{ "detail": detail, "source": { "parameter": name } }]);
    let mut response = json_response(StatusCode::BAD_REQUEST, body);
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
    response
}

/// The parser's own message can quote the body, so it is dropped and each cause has a fixed text.
fn parse(body: &[u8]) -> Result<SealInput, &'static str> {
    // U+0000 is admitted: the value is stored by the secrets backend, byte for byte.
    let Ok(parsed) = crate::strict_json::from_slice_allow_nul(body) else {
        return Err("the body is not one JSON value with no member name repeated");
    };
    let serde_json::Value::Object(mut members) = parsed else {
        return Err("the body must be a JSON object");
    };
    let Some(serde_json::Value::String(value)) = members.remove("value") else {
        return Err("'value' is required and must be a string");
    };
    let value = zeroize::Zeroizing::new(value.into_bytes());
    let if_version = match members.remove("ifVersion") {
        None => None,
        Some(serde_json::Value::String(version)) => Some(version),
        Some(_) => return Err("'ifVersion' must be a string"),
    };
    if !members.is_empty() {
        return Err("the body takes only 'value' and 'ifVersion'");
    }
    Ok(SealInput { value, if_version })
}

/// Parses the body, takes the caller's slot and a host permit, and writes. The tenant quota is read on the blocking
/// thread, as a `PUT`'s is, because the read can park it.
async fn seal(state: &Arc<AppState>, request: SealRequest<'_>, body: Bytes) -> Response {
    let SealRequest { object_path, route, principal, headers, deadline, .. } = request;
    let input = match parse(&body) {
        Ok(input) => input,
        Err(detail) => return problem(StatusCode::BAD_REQUEST, "invalid-input", detail.into(), route),
    };
    drop(body);
    let slot = match state.principal_inflight.try_acquire(state, &principal, route) {
        Ok(slot) => slot,
        Err(refusal) => return refusal,
    };
    let origin = crate::ancestry_guard::operator_origin(state, headers, &principal, false);
    let (exec, path, instance) = (state.exec.clone(), object_path.to_string(), route.to_string());
    run_wasm_blocking(&state.wasm_limiter, move || {
        let _slot = slot;
        let tenant = principal.label();
        if let Some(hit) = exec.quota_exceeded(tenant) {
            return invoke_error_to_problem(&instance, InvokeError::Quota(hit));
        }
        let outcome = crate::wasm_exec::with_request_deadline(deadline, || {
            exec.secret_seal(&path, &principal, input.value, input.if_version.as_deref(), origin)
        });
        match outcome {
            Ok(sealed) => {
                exec.quota_debit(tenant, 0);
                let mut response = json_response(StatusCode::OK, serde_json::json!({ "version": sealed.version }));
                crate::http_util::harden_verb_output_headers(response.headers_mut(), "application/json");
                response
            }
            // Named as a data-plane write names it: the slot, not the verb.
            Err(InvokeError::NotFound) => {
                problem(StatusCode::NOT_FOUND, "not-found", format!("no object data at /act/{path}"), &instance)
            }
            Err(e) => invoke_error_to_problem(&instance, e),
        }
    })
    .await
    // The join error carries a panic message, which could quote the request, so it is not read.
    .unwrap_or_else(|_| problem(StatusCode::INTERNAL_SERVER_ERROR, "internal", "the seal task failed".into(), route))
}
