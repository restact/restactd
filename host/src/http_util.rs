//! HTTP response and error builders — pure, `AppState`-free helpers.
//!
//! RFC 9457 Problem Details, the `InvokeError` → (status, code, detail) mapping,
//! the reserved-`restact_code` → HTTP status table, and the small typed response
//! constructors the handlers share. Kept side-effect-free so the error mapping is
//! unit-testable in isolation; the one response builder that needs `AppState`
//! (`produced_response`, which resolves a verb's `produces`) stays in `main.rs`.

use axum::{
    body::{Body, Bytes},
    extract::{path::ErrorKind, rejection::PathRejection, FromRequest, FromRequestParts, Path, Request},
    http::{
        header::{ALLOW, CONTENT_TYPE, ETAG},
        request::Parts,
        HeaderValue, StatusCode, Uri,
    },
    response::{IntoResponse, Response},
};

use crate::wasm_exec::InvokeError;

pub(crate) async fn healthz() -> &'static str {
    "ok\n"
}

/// The 404 for a path nothing routes (ADR-0194 D2): `problem+json` naming the request path. The router's fallback,
/// the dark admin and delegation routes and the reserved paths all answer it, so a client cannot tell them apart.
pub(crate) fn not_found_response(req_path: &str) -> Response {
    problem(StatusCode::NOT_FOUND, "not-found", format!("no resource at {req_path}"), req_path)
}

/// Axum-handler form of [`not_found_response`], mountable as a fallback.
pub(crate) async fn not_found(uri: Uri) -> Response {
    not_found_response(uri.path())
}

/// The `400` for a path the extractor cannot read, in place of its plain-text rejection. `what` names the part.
pub(crate) fn unreadable_path_problem(what: &str, rejection: &PathRejection) -> Response {
    let why = match rejection {
        PathRejection::FailedToDeserializePathParams(e)
            if matches!(e.kind(), ErrorKind::InvalidUtf8InPathParam { .. }) =>
        {
            "is not valid UTF-8"
        }
        _ => "could not be read",
    };
    problem(StatusCode::BAD_REQUEST, "invalid-input", format!("{what} {why}"), "")
}

/// The `{id}` of an item route. A bare `Path<String>` would answer an unreadable one in plain text.
pub(crate) struct ItemId(pub(crate) String);

impl<S: Send + Sync> FromRequestParts<S> for ItemId {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Response> {
        match Path::<String>::from_request_parts(parts, state).await {
            Ok(Path(id)) => Ok(ItemId(id)),
            Err(rejection) => Err(unreadable_path_problem("the id in the path", &rejection)),
        }
    }
}

/// The whole request body. A bare `Bytes` would answer one that breaks off or is badly framed in plain text. The size
/// refusal passes through, for `body_limit_problem_middleware` to answer.
pub(crate) struct RequestBody(pub(crate) Bytes);

impl<S: Send + Sync> FromRequest<S> for RequestBody {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Response> {
        match Bytes::from_request(req, state).await {
            Ok(body) => Ok(RequestBody(body)),
            Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => Err(rejection.into_response()),
            Err(_) => Err(unreadable_body_problem()),
        }
    }
}

/// The answer to a request body that breaks off or is badly framed.
pub(crate) fn unreadable_body_problem() -> Response {
    problem(StatusCode::BAD_REQUEST, "invalid-input", "the request body could not be read".into(), "")
}

/// Whether `axum::body::to_bytes` failed because the body is over its limit, and not because the read failed.
pub(crate) fn over_body_limit(e: &axum::Error) -> bool {
    std::error::Error::source(e).is_some_and(|s| s.is::<http_body_util::LengthLimitError>())
}

pub(crate) fn options_response(methods: &[&str]) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    resp.headers_mut()
        .insert(ALLOW, HeaderValue::from_str(&methods.join(", ")).unwrap_or(HeaderValue::from_static("OPTIONS")));
    resp
}

/// The 405 for a fixed route: `Allow` reads the same slice the route's OPTIONS does, so they agree.
pub(crate) fn not_allowed(methods: &[&str]) -> Response {
    let list = methods.join(", ");
    let mut r = problem(StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed", format!("this path supports {list}"), "");
    if let Ok(hv) = HeaderValue::from_str(&list) {
        r.headers_mut().insert(ALLOW, hv);
    }
    r
}

/// Response extension set on a `404 verb-not-deployed` problem, so a caller that must answer
/// `not-found` instead (the bare-path accessor arm, ADR-0138 A3) reads a typed marker, never the
/// rendered body.
#[derive(Clone, Copy)]
pub(crate) struct VerbNotDeployedMarker;

pub(crate) fn invoke_error_to_problem(verb: &str, e: InvokeError) -> Response {
    // A quota 429's Retry-After is corrected below: the generic advisory `1` is wrong for a quota hit, where
    // the rollover is knowable (windowed) or waiting won't help at all (lifetime caps, the storage dimension)
    // — ADR-0057.
    let quota_retry = match &e {
        InvokeError::Quota(hit) => Some(hit.retry_after_secs),
        // The object-count or storage refusal as a verb frame carries it (a guest that let the call's
        // `quota` error through, or a worker's relayed answer): it keeps its meaning, so it
        // keeps the absence of a retry time too.
        InvokeError::Guest { code, message: text } | InvokeError::Remote { code, detail: text, .. }
            if code == "quota"
                && (*text == crate::quota::QuotaHit::objects().detail()
                    || *text == crate::quota::QuotaHit::storage().detail()) =>
        {
            Some(None)
        }
        InvokeError::Busy { retry_after_secs, .. } => Some(Some(*retry_after_secs)),
        // The same for a composed call that found the instance pool empty, which its caller let through.
        InvokeError::Guest { code, message: text } | InvokeError::Remote { code, detail: text, .. }
            if code == "unavailable" && text == crate::wasm_exec::POOL_EMPTY_DETAIL =>
        {
            Some(Some(1))
        }
        _ => None,
    };
    // The retry hint rides the error, not the status, so no other 503 gains the header (ADR-0161 D13).
    let retry_hint = matches!(&e, InvokeError::Superseded(_));
    let parameter = match &e {
        InvokeError::BadParameter { parameter, .. } => Some(parameter.clone()),
        _ => None,
    };
    let blocking = match &e {
        InvokeError::BlockedByVerbs { verbs, .. } => Some(verbs.clone()),
        _ => None,
    };
    let (status, code, detail) = invoke_error_parts(e);
    let absent = code == "verb-not-deployed";
    let mut resp = match blocking {
        Some(verbs) => {
            let mut body = problem_value(status, &code, detail, verb);
            body["restact_blocking_verbs"] = serde_json::json!(verbs);
            problem_response(status, &body)
        }
        None => problem_naming(status, &code, detail, verb, parameter.as_deref()),
    };
    if retry_hint {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    if absent {
        resp.extensions_mut().insert(VerbNotDeployedMarker);
    }
    match quota_retry {
        Some(Some(secs)) => {
            if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(axum::http::header::RETRY_AFTER, v);
            }
        }
        // Waiting won't help — don't promise a retry time at all.
        Some(None) => {
            resp.headers_mut().remove(axum::http::header::RETRY_AFTER);
        }
        None => {}
    }
    resp
}

/// Map an invocation failure to (HTTP status, restact_code, detail). Shared by
/// the synchronous responder and the async operation's error field.
pub(crate) fn invoke_error_parts(e: InvokeError) -> (StatusCode, String, String) {
    use InvokeError::*;
    match e {
        Timeout => (StatusCode::GATEWAY_TIMEOUT, "timeout".into(), "wall-clock deadline exceeded".into()),
        OutOfMemory => (StatusCode::INSUFFICIENT_STORAGE, "memory-limit".into(), "memory limit exceeded".into()),
        OutOfFuel => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "CPU budget exhausted".into()),
        // Shared-pool exhaustion is a compute-budget condition (frozen §Errors).
        BudgetExhausted => {
            (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "shared request compute budget exhausted".into())
        }
        // Cycle, depth, and fan-out are all composition-bound violations → 508.
        Composition(m) => (StatusCode::LOOP_DETECTED, "composition-cycle".into(), m),
        // An object or an unaddressable route: neutral text, never "no verb deployed" (ADR-0138 D7).
        NotFound => (StatusCode::NOT_FOUND, "not-found".into(), "not found".into()),
        // The route resolves to no verb (ADR-0138 D1): a fixed host sentence, nothing interpolated.
        VerbNotDeployed => (StatusCode::NOT_FOUND, "verb-not-deployed".into(), "no verb deployed".into()),
        // A guest-returned error: when the guest faithfully propagates a
        // sub-invocation's host failure, its code is reserved — honor the
        // matching status; application codes fall back to 422.
        Guest { code, message } => (restact_status(&code), code, message),
        ScriptLimit { limit, detail } => (restact_status(limit.code()), limit.code().into(), detail),
        MethodMismatch(k) => (
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed".into(),
            format!("verb is a {k:?}; invoke it with {}", k.method()),
        ),
        Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".into(), "authentication required".into()),
        Forbidden(m) | PropertyForbidden(m) => (StatusCode::FORBIDDEN, "forbidden".into(), m),
        PropertyFinal(m) => (StatusCode::CONFLICT, "property-final".into(), m),
        PreconditionFailed(m) => (StatusCode::PRECONDITION_FAILED, "precondition-failed".into(), m),
        Quota(hit) => (StatusCode::TOO_MANY_REQUESTS, "quota".into(), hit.detail()),
        TooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, "object-too-large".into(), m),
        FunctionSideEffect(m) => (StatusCode::FORBIDDEN, "forbidden-side-effect".into(), m),
        BadRequest(m) | BadParameter { detail: m, .. } => (StatusCode::BAD_REQUEST, "invalid-input".into(), m),
        // A worker's reply takes the table's status for its code, never the wire's own number (ADR-0147).
        Remote { code, detail, .. } => (restact_status(&code), code, detail),
        // Only a fault of the host's own reaches here: a guest's trap is a `VerbFailed`.
        Trap(m) => {
            crate::failure::log_host_fault(&m);
            (StatusCode::INTERNAL_SERVER_ERROR, "trap".into(), crate::failure::host_fault_detail(&m).into())
        }
        // ADR-0214: the fixed sentence; what the runtime said never reaches `detail`.
        VerbFailed(failure) => (restact_status(failure.code()), failure.code().into(), failure.detail().into()),
        // ADR-0087 R5: the secrets backend was unreachable at runtime — 503,
        // never a fallback to storing the value. `unavailable` is minted under
        // the frozen draft §Errors table's own extension point ("Additional
        // values MAY be registered", {{iana}}) — not new protocol grammar.
        Unavailable(m) | Superseded(m) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable".into(), m),
        Busy { detail, .. } => (StatusCode::SERVICE_UNAVAILABLE, "unavailable".into(), detail),
        // Damaged stored data (a dangling or corrupt `$blob` reference): a host fault, 500.
        Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, "internal".into(), m),
        // A host rule that names its own reserved code (ADR-0094's
        // creating-write rule): the status comes from the ONE table below,
        // exactly as it does for a guest-propagated reserved code.
        Refused { code, detail } => (restact_status(&code), code, detail),
        BlockedByVerbs { detail, .. } => (restact_status("object-binding"), "object-binding".into(), detail),
    }
}

/// The `restact_code` values the draft's error table registers (plus `trap`). A registration
/// records these as they are.
const REGISTERED_CODES: &[&str] = &[
    "timeout",
    "cpu-budget",
    "call-limit",
    "quota",
    "memory-limit",
    "composition-cycle",
    "disallowed-import",
    "not-declared",
    "forbidden",
    "forbidden-side-effect",
    "invalid-call-graph",
    "unauthorized",
    "unsupported-feature",
    "unsupported-consistency",
    "conflict",
    "request-in-flight",
    "precondition-failed",
    "property-final",
    "object-too-large",
    "not-found",
    "verb-not-deployed",
    "method-not-allowed",
    "object-binding",
    "invalid-filter",
    "invalid-component",
    "ancestor-claim",
    "governing-anchor",
    "verb-unlinkable",
    "invalid-source",
    "invalid-input",
    "delegation-bound",
    "trap",
    "script-error",
    "application-error",
    // The `llm` discovery codes the draft registers.
    "connector-kind-mismatch",
    "llm-provider-unsupported",
    "llm-model-not-allowed",
    "llm-request-too-large",
    "llm-calls-exceeded",
    "budget-unconfigured",
    "budget-ungoverned",
    "budget-exhausted",
    "typed-call-unavailable-under-isolation",
    "llm-upstream-error",
    // Core and connectors codes (restact#1088).
    "unavailable",
    "internal",
    "unsupported-language",
    "payload-too-large",
    "cancelled",
    "egress-denied",
    "egress-connector-ungoverned",
    "egress-not-allowed",
    "egress-blocked-address",
    "egress-connector-invalid",
    "egress-bounds-exceeded",
    "egress-redirect-refused",
    "egress-upstream-error",
    "connector-birth-ungoverned",
    "splice-slot-conflict",
    "splice-body-not-json",
    "placeholder-in-caller-data",
    "secret-not-declared",
    "secret-not-bound",
    "secret-denied",
    "secret-too-short",
    "secret-unresolvable",
    "secret-not-utf8",
    // The HTTP-verbs draft's codes.
    "invalid-verb-response",
    "signature-invalid",
];

/// The registered code spelled exactly `code`.
fn registered_code(code: &str) -> Option<&'static str> {
    REGISTERED_CODES.iter().find(|c| **c == code).copied()
}

/// Registered codes a custom route may not answer with: the first three name an outcome that is never a response's code,
/// and the last promises a `Retry-After` and a first request that is still running.
const NOT_FOR_ROUTES: &[&str] = &["application-error", "cancelled", "call-limit", "request-in-flight"];

/// The registered code spelled exactly `code`, if a custom route's error may carry it.
pub(crate) fn route_code(code: &str) -> Option<&'static str> {
    registered_code(code).filter(|c| !NOT_FOR_ROUTES.contains(c))
}

/// Host-side failure codes that are not registered: a registration records them as `internal`.
const HOST_SIDE_CODES: &[&str] = &["route-error"];

/// The code a registration records for a failed firing (restact#1002), the ONE mapping, applied
/// after [`invoke_error_parts`]: a registered code stays as it is; a known host-side failure
/// becomes `internal`; anything else arose in the verb (a guest's own code) and becomes
/// `application-error`. Only these fixed strings are ever returned,
/// so no guest-chosen text can reach a stored record.
pub(crate) fn registration_error_code(e: InvokeError) -> &'static str {
    // The firing already logged it; mapping a host fault through the HTTP table would log it again.
    if matches!(e, InvokeError::Trap(_)) {
        return "trap";
    }
    let (_, code, _detail) = invoke_error_parts(e);
    if let Some(c) = registered_code(&code) {
        c
    } else if HOST_SIDE_CODES.contains(&code.as_str()) {
        "internal"
    } else {
        "application-error"
    }
}

/// HTTP status for a reserved `restact_code`, reachable from the sibling modules
/// that mint their own codes rather than an `InvokeError` — today
/// `egress::EgressError::status` (ADR-0094 D9), so the mediated call's refusals
/// take their status from the ONE table below instead of a second copy.
pub(crate) fn restact_status_for(code: &str) -> StatusCode {
    restact_status(code)
}

/// The one table of host-reserved codes: `(code, status, guest-raisable)`; a row with no dedicated
/// status is 422 (the status of a handler-only code is a placeholder). A verb may return only the
/// raisable rows (ADR-0147).
pub(crate) const CODES: &[(&str, u16, bool)] = &[
    ("timeout", 504, false),
    ("cpu-budget", 429, false),
    ("call-limit", 422, false),
    ("quota", 429, false),
    ("memory-limit", 507, false),
    ("composition-cycle", 508, false),
    ("disallowed-import", 403, false),
    ("not-declared", 403, false),
    ("forbidden", 403, true),
    ("forbidden-side-effect", 403, false),
    ("delegation-bound", 403, false),
    ("verb-unlinkable", 500, false),
    ("unauthorized", 401, false),
    ("object-too-large", 413, false),
    ("unsupported-feature", 501, false),
    ("unsupported-consistency", 501, false),
    ("conflict", 409, true),
    ("request-in-flight", 409, false),
    ("property-final", 409, false),
    ("ancestor-claim", 409, false),
    ("governing-anchor", 409, false),
    ("precondition-failed", 412, false),
    ("not-found", 404, true),
    ("verb-not-deployed", 404, false),
    ("unavailable", 503, false),
    ("egress-denied", 403, false),
    ("egress-connector-ungoverned", 403, false),
    ("egress-not-allowed", 403, false),
    ("egress-blocked-address", 403, false),
    ("secret-not-declared", 403, false),
    ("secret-not-bound", 403, false),
    ("secret-denied", 403, false),
    ("secret-too-short", 403, false),
    ("placeholder-in-caller-data", 403, false),
    ("egress-connector-invalid", 422, false),
    ("connector-birth-ungoverned", 422, false),
    ("splice-slot-conflict", 422, false),
    ("splice-body-not-json", 422, false),
    ("egress-bounds-exceeded", 413, false),
    ("egress-redirect-refused", 502, false),
    ("egress-upstream-error", 502, false),
    ("secret-unresolvable", 503, false),
    ("secret-not-utf8", 422, false),
    ("typed-call-unavailable-under-isolation", 501, false),
    ("budget-unconfigured", 422, false),
    ("llm-provider-unsupported", 422, false),
    ("connector-kind-mismatch", 422, false),
    ("llm-model-not-allowed", 403, false),
    ("llm-request-too-large", 413, false),
    ("llm-calls-exceeded", 429, false),
    ("llm-upstream-error", 502, false),
    ("budget-ungoverned", 403, false),
    ("budget-exhausted", 429, false),
    ("trap", 500, false),
    ("script-error", 422, false),
    ("internal", 500, false),
    ("invalid-input", 422, true),
    ("application-error", 422, false),
    ("cancelled", 422, false),
    ("invalid-call-graph", 422, false),
    ("invalid-component", 422, false),
    ("invalid-filter", 422, false),
    ("invalid-source", 422, false),
    ("object-binding", 409, false),
    ("payload-too-large", 413, false),
    ("unsupported-language", 422, false),
    ("route-error", 422, false),
    ("invalid-verb-response", 500, false),
    ("signature-invalid", 403, false),
    ("method-not-allowed", 405, false),
];

/// Whether `code` is host-reserved (has a row in [`CODES`]).
pub(crate) fn is_host_code(code: &str) -> bool {
    CODES.iter().any(|r| r.0 == code)
}

/// The table's guest-raisable column: whether a verb may return `code` as its own error. Unlisted
/// codes are the verb's own.
pub(crate) fn guest_raisable(code: &str) -> bool {
    CODES.iter().any(|r| r.0 == code && r.2)
}

/// HTTP status for a reserved `restact_code` (frozen draft §Errors), read from [`CODES`]. Unknown
/// codes (guest application errors) fall back to 422 (invalid-input).
fn restact_status(code: &str) -> StatusCode {
    CODES
        .iter()
        .find(|r| r.0 == code)
        .and_then(|r| StatusCode::from_u16(r.1).ok())
        .unwrap_or(StatusCode::UNPROCESSABLE_ENTITY)
}

/// The `restact_verb` field is "the path from the colon onward" (draft §Errors),
/// e.g. the route `docs/1:summarize` reports `:summarize`. MIN-9: a path with no
/// verb (a bare-object data-plane / listing error) has NO `restact_verb` — return
/// empty rather than echoing the object path, which is not a verb.
fn colon_verb(route: &str) -> String {
    match route.rsplit_once(':') {
        Some((_, v)) => format!(":{v}"),
        None => String::new(),
    }
}

/// An RFC 9457 Problem Details JSON value (also used as an operation's `error`).
pub(crate) fn problem_value(status: StatusCode, code: &str, detail: String, verb: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "about:blank",
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": detail,
        "restact_code": code,
        "restact_verb": colon_verb(verb),
    })
}

/// A `400 invalid-input` for a query parameter the call may not carry, naming it as the problem's source.
pub(crate) fn query_param_problem(verb: &str, r: &crate::query_params::QueryRefusal) -> Response {
    problem_naming(StatusCode::BAD_REQUEST, "invalid-input", r.detail.clone(), verb, Some(&r.parameter))
}

/// [`problem`], with an `errors[]` member naming the query parameter at fault when there is one (core, "Query
/// parameters").
pub(crate) fn problem_naming(
    status: StatusCode,
    code: &str,
    detail: String,
    verb: &str,
    parameter: Option<&str>,
) -> Response {
    let mut body = problem_value(status, code, detail, verb);
    if let Some(parameter) = parameter {
        body["errors"] = serde_json::json!([{ "source": { "parameter": parameter } }]);
    }
    problem_response(status, &body)
}

/// The answer of a request that ran out of time, from the timeout layer or from work that stopped itself at
/// the same deadline.
pub(crate) fn deadline_problem() -> Response {
    problem(StatusCode::GATEWAY_TIMEOUT, "timeout", "request exceeded the deadline".into(), "/act")
}

/// RFC 9457 Problem Details response with a `restact_code`.
pub(crate) fn problem(status: StatusCode, code: &str, detail: String, verb: &str) -> Response {
    problem_response(status, &problem_value(status, code, detail, verb))
}

/// The problem for a failed verb, carrying its `restact_failure` member. No cache keeps it: the member is
/// for this caller alone (ADR-0214).
pub(crate) fn failed_verb_problem(
    verb: &str,
    failure: &crate::failure::Failure,
    member: serde_json::Value,
) -> Response {
    let status = restact_status(failure.code());
    let mut body = problem_value(status, failure.code(), failure.detail().into(), verb);
    body["restact_failure"] = member;
    let mut resp = problem_response(status, &body);
    resp.headers_mut().insert(axum::http::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// The Problem Details response for `body`, with the headers its status carries.
fn problem_response(status: StatusCode, body: &serde_json::Value) -> Response {
    let mut resp = Response::new(Body::from(serde_json::to_vec(body).unwrap_or_default()));
    *resp.status_mut() = status;
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
    // MOD-E2: a `401` MUST carry a `WWW-Authenticate` challenge (RFC 9110 §11 / RFC
    // 6750). REST:ACT authenticates with a bearer token, so advertise `Bearer`.
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(axum::http::header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    // A `429` and a body-read cut (`408`) carry an advisory `Retry-After` (RFC 9110 §10.2.3), except where the
    // same call meets the same limit again: its own compute budget or model-call cap (ADR-0057), and a deadline
    // the server enforced (`504`).
    let own_limit = matches!(body["restact_code"].as_str(), Some("cpu-budget" | crate::llm::LLM_CALLS_EXCEEDED));
    if (status == StatusCode::TOO_MANY_REQUESTS && !own_limit) || status == StatusCode::REQUEST_TIMEOUT {
        resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// A failed blocking task (a tokio `JoinError`, whose text carries the panic message) goes to the log under
/// `$target`; the expression is the fixed detail a response may carry, never the failure.
macro_rules! task_failed {
    ($target:expr, $what:literal, $join:expr) => {{
        tracing::error!(target: $target, "{} task failed: {}", $what, $join);
        concat!("the ", $what, " task failed")
    }};
    ($target:expr, $what:literal, $route:expr, $join:expr) => {{
        tracing::error!(target: $target, route = %crate::egress::escape_field(&$route), "{} task failed: {}", $what, $join);
        concat!("the ", $what, " task failed")
    }};
}
pub(crate) use task_failed;

/// 409 `request-in-flight` + `Retry-After`: another run holds this request's claim. Answer it only when the claim
/// store says so, since the code attests that the first is still running.
pub(crate) fn request_in_flight_problem(detail: String, instance: &str) -> Response {
    let mut resp = problem(StatusCode::CONFLICT, "request-in-flight", detail, instance);
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// 503 `unavailable` + `Retry-After`: the store could not say whether the key is free, so nothing was run.
pub(crate) fn claim_unavailable_problem(instance: &str) -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the Idempotency-Key could not be claimed; retry later".to_string(),
        instance,
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// The detail of the host-saturated refusal, shared with the embedder seam.
pub(crate) const WASM_SATURATED_DETAIL: &str = "too many verbs executing; retry later";

/// 503 `unavailable` + `Retry-After`: the host is at its in-flight wasm cap.
pub(crate) fn wasm_saturated_problem(verb: &str) -> Response {
    let mut resp = problem(StatusCode::SERVICE_UNAVAILABLE, "unavailable", WASM_SATURATED_DETAIL.to_string(), verb);
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// 503 `unavailable` + `Retry-After`: every blocking-read permit is taken and the wait ran out (ADR-0175).
/// The detail names no number.
pub(crate) fn reads_saturated_problem(instance: &str) -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "too many reads in progress; retry later".to_string(),
        instance,
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// The anonymous share of blocking-read permits is full: 429 `quota`, refused without waiting (ADR-0175).
pub(crate) fn anonymous_reads_full_problem() -> Response {
    anonymous_share_problem("too many reads from unauthenticated callers are in progress; retry later")
}

/// The per-node request-body budget is full: 503 `unavailable` + `Retry-After`, nothing was done.
pub(crate) fn body_budget_full_problem() -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the server's buffer for request bodies is full; retry later".to_string(),
        "",
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// The host is shutting down: 503 `unavailable` + `Retry-After`, the request was not started (ADR-0166).
pub(crate) fn draining_problem() -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the server is shutting down and did not start this request; retry".to_string(),
        "",
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// The per-node response budget is full: 503 `unavailable` + `Retry-After`, nothing was changed.
pub(crate) fn response_budget_full_problem() -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "the server's buffer for responses is full; retry later".to_string(),
        "",
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

/// The anonymous share of the request-body budget is full: 429 `quota` + `Retry-After`, nothing was
/// done (ADR-0170 D7). A `429` rather than `503`, so a proxy that ejects on `5xx` keeps the node.
pub(crate) fn anonymous_body_share_full_problem() -> Response {
    anonymous_share_problem("the server's buffer for request bodies from unauthenticated callers is full; retry later")
}

/// The anonymous share of in-flight requests is full (ADR-0170 D7).
pub(crate) fn anonymous_slots_full_problem() -> Response {
    anonymous_share_problem("too many requests from unauthenticated callers are in progress; retry later")
}

fn anonymous_share_problem(detail: &str) -> Response {
    problem(StatusCode::TOO_MANY_REQUESTS, "quota", detail.to_string(), "")
}

/// A source validation that hit the operator's window (restact#491, ADR-0123): 503
/// `unavailable` + `Retry-After`. Not a verdict on the source, and nothing was stored.
pub(crate) fn validation_timeout_problem(verb: &str) -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "source validation timed out before the source could be checked (the host is busy or \
         the source is very large); nothing was stored, retry"
            .to_string(),
        verb,
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("2"));
    resp
}

/// A source validation that failed inside the runner (restact#1150): 500 `internal`. The detail
/// (which can carry store error text) goes to the operator's log only, never the body.
pub(crate) fn validation_internal_problem(verb: &str, detail: &str) -> Response {
    tracing::error!(
        target: crate::telemetry::facade::TARGET_MGMT,
        "source validation failed inside the runner for '{}': {}",
        crate::egress::escape_field(verb),
        crate::egress::escape_for_audit(detail)
    );
    problem(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "source validation failed (see server log)".to_string(),
        verb,
    )
}

pub(crate) fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    json_bytes_response(status, serde_json::to_vec(&value).unwrap_or_default())
}

/// [`json_response`] for a body already serialized.
pub(crate) fn json_bytes_response(status: StatusCode, body: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

pub(crate) fn octet_response(status: StatusCode, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    resp
}

/// A response carrying a content type + an `ETag` (for conditional requests).
pub(crate) fn etag_response(status: StatusCode, etag: &str, content_type: &str, body: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(content_type) {
        h.insert(CONTENT_TYPE, ct);
    }
    if let Ok(v) = HeaderValue::from_str(etag) {
        h.insert(ETAG, v);
    }
    resp
}

pub(crate) fn empty_response(status: StatusCode) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = status;
    resp
}

/// Is `ct` in the JSON family — `application/json`, `text/json`, or a `+json`
/// structured suffix (RFC 6839, e.g. `application/activity+json`)? Such a body is a
/// JSON noun (property-merge), not a binary blob. The one rule the data plane's PUT routing and
/// a verb's `set-bytes` content-type check share.
pub(crate) fn is_json_media_type(ct: &str) -> bool {
    let base = media_base(ct);
    is_single_media_type(ct) && (base == "application/json" || base == "text/json" || base.ends_with("+json"))
}

/// The base media type (lowercased, parameters + whitespace stripped), e.g.
/// `application/activity+json; charset=utf-8` → `application/activity+json`.
pub(crate) fn media_base(ct: &str) -> String {
    ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// The strict Content-Security-Policy on every served verb output, stored blob and stored verb source: no script,
/// no plugins, no frames loaded, no form submission, inline style and remote images only.
/// `frame-ancestors` does not fall back to `default-src`, so it is spelled out: only a page on
/// the host's own origin may frame the response, so an embedder serving its UI from that origin can show a
/// verb's HTML in a sandboxed iframe, and every other origin is refused (ADR-0194 D6).
/// The bare `sandbox` gives the response an opaque origin (no same-origin storage or cookies)
/// and blocks `<meta http-equiv=refresh>` navigation, which no other directive covers (ADR-0023).
pub(crate) const STRICT_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox";

/// Is `ct` a type a browser would execute as an active document (HTML / SVG / XML, or a
/// `multipart/x-mixed-replace` stream whose parts can be any of them)?
/// A served body of such a type is forced to download rather than render inline, to
/// neutralize a stored-XSS via a caller-chosen Content-Type on the host origin.
pub(crate) fn is_script_capable_media_type(ct: &str) -> bool {
    let base = media_base(ct);
    matches!(
        base.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "application/xml"
            | "text/xml"
            | "text/xsl"
            | "multipart/x-mixed-replace"
    ) || base.ends_with("+xml")
}

/// The one place a verb output's (and a stored verb source's) response headers are hardened, given its FINAL Content-Type:
/// `nosniff`, the strict CSP, and `Content-Disposition: attachment` for a script-capable type
/// other than HTML (HTML stays inline: docs pages, render-html). A value that is not exactly one
/// media type (a comma list, a slash-less value) fails closed: a browser may read it as a
/// script-capable type the classifier did not see, so it is an attachment too, and so is one
/// that is not ASCII or that `HeaderValue` refuses: the caller then sends a fallback type, so
/// nothing vouches for what the verb meant. Callers pass the type the verb CHOSE and must not
/// insert these headers themselves.
pub(crate) fn harden_verb_output_headers(headers: &mut axum::http::HeaderMap, content_type: &str) {
    use axum::http::HeaderValue;
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("content-security-policy", HeaderValue::from_static(STRICT_CSP));
    if forces_attachment(content_type) {
        headers.insert(axum::http::header::CONTENT_DISPOSITION, HeaderValue::from_static("attachment"));
    }
}

fn forces_attachment(content_type: &str) -> bool {
    let base = media_base(content_type);
    !is_single_media_type(content_type)
        || !content_type.is_ascii()
        || axum::http::HeaderValue::from_str(content_type).is_err()
        || (base != "text/html" && is_script_capable_media_type(&base))
}

/// The `Content-Disposition` that goes out for a verb's `asked` with a body of `content_type`: a forced attachment
/// keeps the file name. The sender and the site checks both ask this (ADR-0221 D5).
pub(crate) fn sent_disposition(content_type: &str, asked: &str) -> String {
    if !forces_attachment(content_type) {
        return asked.to_string();
    }
    format!("attachment{}", asked.find(';').map_or("", |i| &asked[i..]))
}

/// Is `ct` exactly one RFC 9110 `type "/" subtype` media type (each half a non-empty run of
/// token characters), with optional `;` parameters? A comma-joined list (`image/png,
/// text/html`), a slash-less value (`x+json`) or any whitespace inside the type is not one:
/// a filter and the host could read it as different types, so the host refuses it like a
/// missing type. This is the one test that both the JSON and the blob decision go through.
pub(crate) fn is_single_media_type(ct: &str) -> bool {
    let tchar = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    // A comma anywhere (even in a parameter) could make a list-reading filter see a second type.
    !ct.contains(',')
        && matches!(
            media_base(ct).split_once('/'),
            Some((t, s)) if !t.is_empty() && !s.is_empty() && t.chars().all(tchar) && s.chars().all(tchar)
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wasm_exec::VerbKind;

    #[test]
    fn request_in_flight_is_a_409_that_no_verb_may_raise() {
        let row = CODES.iter().find(|r| r.0 == "request-in-flight").expect("CODES has no row for request-in-flight");
        assert_eq!((row.1, row.2), (409, false));
        assert!(is_host_code("request-in-flight") && !guest_raisable("request-in-flight"));
    }

    #[test]
    fn exactly_the_four_codes_are_guest_raisable() {
        let mut raisable: Vec<&str> = CODES.iter().filter(|r| r.2).map(|r| r.0).collect();
        raisable.sort_unstable();
        assert_eq!(raisable, ["conflict", "forbidden", "invalid-input", "not-found"]);
        for (code, _, r) in CODES {
            assert_eq!(guest_raisable(code), *r, "{code}");
            assert!(is_host_code(code));
        }
        assert!(!guest_raisable("unauthorized") && !guest_raisable("out-of-stock") && !is_host_code("out-of-stock"));
    }

    #[test]
    fn the_table_has_one_row_per_code() {
        let mut codes: Vec<&str> = CODES.iter().map(|r| r.0).collect();
        codes.sort_unstable();
        let n = codes.len();
        codes.dedup();
        assert_eq!(codes.len(), n, "a code appears twice in CODES");
        assert!(n > 60, "{n}");
        // The cap answers the registered `quota`, so no host mints `quota-exceeded`.
        assert!(!CODES.iter().any(|r| r.0 == "quota-exceeded"), "quota-exceeded has no row");
        assert!(!HOST_SIDE_CODES.contains(&"quota-exceeded"), "quota-exceeded is not a host-side code");
    }

    mod rust_source {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/rust_source.rs"));
    }

    /// Every `.rs` file under `src/`, by path from it, but the test modules kept in files of their own.
    fn production_sources(root: &std::path::Path, dir: &std::path::Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() && name != "tests" {
                out.extend(production_sources(root, &path));
            } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
                let from_root = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                out.push((from_root, std::fs::read_to_string(&path).unwrap()));
            }
        }
        out
    }

    /// `src` without its comments and without any `#[cfg(test)]` item; literals stay. An item ends at its
    /// `;` or at the brace that closes its body; a field, arm or expression also ends at a `,`.
    fn without_test_items(src: &str) -> String {
        const ATTR: &str = "#[cfg(test)]";
        // The same length in characters: brackets are matched where comments and literals are blank.
        let code: Vec<char> = rust_source::blank_source(src, false).chars().collect();
        let mut kept: Vec<char> = rust_source::blank_source(src, true).chars().collect();
        let starts = |at: usize, s: &str| s.chars().enumerate().all(|(n, c)| code.get(at + n) == Some(&c));
        let mut i = 0;
        while i < code.len() {
            if !starts(i, ATTR) {
                i += 1;
                continue;
            }
            let mut j = i + ATTR.len();
            // Further attributes belong to the same item.
            loop {
                while code.get(j).is_some_and(|c| c.is_whitespace()) {
                    j += 1;
                }
                if !starts(j, "#[") {
                    break;
                }
                let mut depth = 0;
                while j < code.len() {
                    depth += i32::from(code[j] == '[') - i32::from(code[j] == ']');
                    j += 1;
                    if depth == 0 && code[j - 1] == ']' {
                        break;
                    }
                }
            }
            // The item's first word past its visibility and qualifiers: a declaration's commas are inside it.
            let rest: String = code[j..].iter().take(100).collect();
            let declaration = rest
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .find(|w| !["", "pub", "crate", "super", "self", "in", "unsafe", "async", "extern"].contains(w))
                .is_some_and(|w| {
                    ["mod", "use", "fn", "struct", "enum", "trait", "impl", "type", "const", "static", "let"]
                        .contains(&w)
                });
            let mut depth = 0;
            let mut ended = false;
            while j < code.len() && !ended {
                match code[j] {
                    '{' | '(' | '[' => depth += 1,
                    // The enclosing item's closer: a last field or arm with no comma.
                    '}' | ')' | ']' if depth == 0 => {
                        ended = true;
                        break;
                    }
                    c @ ('}' | ')' | ']') => {
                        depth -= 1;
                        ended = depth == 0 && c == '}';
                    }
                    ';' => ended = depth == 0,
                    ',' => ended = depth == 0 && !declaration,
                    _ => {}
                }
                j += 1;
            }
            // Misread brackets would hide all that follows from the scan.
            assert!(
                ended,
                "the test item at line {} has no end: {:?}",
                1 + kept[..i].iter().filter(|c| **c == '\n').count(),
                rest.lines().next()
            );
            for c in &mut kept[i..j] {
                if *c != '\n' {
                    *c = ' ';
                }
            }
            i = j;
        }
        kept.into_iter().collect()
    }

    #[test]
    fn the_scan_skips_each_test_item_and_keeps_what_follows() {
        let src = r##"
#[cfg(test)]
mod elsewhere;
#[cfg(test)]
use crate::{hidden_use, other};
fn a() { ie("kept-a") }
#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod inline {
    // an unmatched } in a comment
    /* and { one /* nested */ here */
    fn t<'a>(x: &'a str) { let _ = ("}", r#"}"#, '}', '\'', ie("hidden-mod")); }
    const Q: [char; 2] = ['\'','{'];
    const B: &[u8] = br#"a " } b"#;
}
fn b() { ie("kept-below-inline-module") }
struct S {
    #[cfg(test)]
    probe: Option<u8>,
    kept: u8,
}
impl S {
    #[cfg(test)]
    pub(crate) fn seam<A, B>(&self) where A: Copy, B: Copy { ie("hidden-fn") }
    fn c(&self) { ie("kept-c") }
}
fn d() {
    let _ = S {
        #[cfg(test)]
        probe: None
    };
    ie("kept-d")
}
#[cfg(test)]
static HOOK: [u8; 2] = [0; 2];
const E: &str = "#[cfg(test)]";
fn f() { ie("kept-f") }
"##;
        let kept = without_test_items(src);
        for m in ["kept-a", "kept-below-inline-module", "kept: u8", "kept-c", "kept-d", "kept-f"] {
            assert!(kept.contains(m), "{m} was skipped:\n{kept}");
        }
        for h in ["elsewhere", "hidden_use", "hidden-mod", "probe", "hidden-fn", "HOOK"] {
            assert!(!kept.contains(h), "{h} is test code:\n{kept}");
        }
    }

    /// Every code string the host mints (`problem(`, `ie(`, `Refused { code:`) has a row, so a code
    /// minted only at the HTTP layer cannot be forged by a verb.
    #[test]
    fn every_code_the_host_mints_has_a_row() {
        fn quoted_after(src: &str, at: usize) -> Option<String> {
            let rest = src[at..].trim_start();
            let rest = rest.strip_prefix('"')?;
            let end = rest.find('"')?;
            let lit = &rest[..end];
            (!lit.is_empty() && lit.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
                .then(|| lit.to_string())
        }
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let sources = production_sources(&src_dir, &src_dir);
        // A walk that lost its way would pass having read nothing.
        for expected in ["lib.rs", "sse.rs", "wasm_exec/data.rs", "server/dispatch.rs"] {
            assert!(sources.iter().any(|(n, _)| n == expected), "{expected} is not scanned");
        }
        let mut checked = 0;
        for (name, src) in &sources {
            // Production code only: test items mint test-only codes.
            let src = &without_test_items(src);
            for opener in ["problem(", "ie(", "Refused { code: ", "Refused {code: "] {
                for (at, _) in src.match_indices(opener) {
                    let after = at + opener.len();
                    // `problem(status, "code", ...)` carries the code second.
                    let lit = if opener == "problem(" {
                        src[after..].find(',').and_then(|c| quoted_after(src, after + c + 1))
                    } else {
                        quoted_after(src, after)
                    };
                    if let Some(code) = lit {
                        checked += 1;
                        assert!(is_host_code(&code), "{name}: the host mints {code:?} but CODES has no row for it");
                    }
                }
            }
        }
        assert!(checked > 300, "the scan found only {checked} literals");
    }

    #[test]
    fn a_worker_reply_takes_the_status_of_its_code_not_the_wires() {
        let (s, c, _) = invoke_error_parts(InvokeError::Remote {
            status: 401,
            code: "invalid-input".into(),
            detail: "d".into(),
            over_limit: false,
        });
        assert_eq!((s, c.as_str()), (StatusCode::UNPROCESSABLE_ENTITY, "invalid-input"));
        let (s, _, _) = invoke_error_parts(InvokeError::Remote {
            status: 200,
            code: "internal".into(),
            detail: "d".into(),
            over_limit: false,
        });
        assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
        let (s, _, _) = invoke_error_parts(InvokeError::Remote {
            status: 100,
            code: "unauthorized".into(),
            detail: "d".into(),
            over_limit: false,
        });
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn strict_csp_is_pinned_exactly_with_frame_ancestors_self() {
        assert_eq!(
            STRICT_CSP,
            "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'; sandbox",
        );
    }

    #[test]
    fn strict_csp_has_exactly_one_frame_ancestors_directive_and_it_is_self() {
        // frame-ancestors never falls back to default-src, so it must be explicit (#1034).
        let fa: Vec<&str> = STRICT_CSP
            .split(';')
            .map(str::trim)
            .filter(|d| d.split_whitespace().next() == Some("frame-ancestors"))
            .collect();
        assert_eq!(fa, vec!["frame-ancestors 'self'"], "policy: {STRICT_CSP}");
    }

    #[test]
    fn script_capable_classifier_pins_every_listed_type() {
        for t in [
            "text/html",
            "application/xhtml+xml",
            "image/svg+xml",
            "application/xml",
            "text/xml",
            "text/xsl",
            "Multipart/X-Mixed-Replace; boundary=b",
            "application/atom+xml",
            "IMAGE/SVG+XML; charset=utf-8",
        ] {
            assert!(is_script_capable_media_type(t), "{t}");
        }
        for t in ["application/json", "image/png", "application/octet-stream"] {
            assert!(!is_script_capable_media_type(t), "{t}");
        }
    }

    #[test]
    fn harden_fails_closed_on_a_value_that_is_not_one_media_type() {
        let attached = |ct: &str| {
            let mut h = axum::http::HeaderMap::new();
            harden_verb_output_headers(&mut h, ct);
            assert!(h.contains_key("content-security-policy") && h.contains_key("x-content-type-options"));
            h.contains_key("content-disposition")
        };
        assert!(attached("image/svg+xml,"));
        assert!(attached("text/html,image/svg+xml,"));
        assert!(attached("svg"));
        assert!(attached("image/svg+xml;x=\u{e9}"));
        // Inline as a type, so only the rule for a value HeaderValue refuses makes this an attachment.
        assert!(attached("text/html;x=\u{e9}"));
        assert!(attached("application/xml"));
        assert!(!attached("text/html"));
        assert!(!attached("TEXT/HTML; charset=utf-8"));
        assert!(!attached("application/json"));
    }

    #[test]
    fn colon_verb_reports_path_from_colon_onward() {
        assert_eq!(colon_verb("docs/1:summarize"), ":summarize");
        assert_eq!(colon_verb(":bulkImport"), ":bulkImport");
        // Splits on the LAST colon, like the route grammar.
        assert_eq!(colon_verb("a:b:c"), ":c");
        // No colon (a bare-object data-plane path, or any unrouted path) → no
        // verb, so restact_verb is empty rather than echoing a non-verb path.
        assert_eq!(colon_verb("index.html"), "");
        assert_eq!(colon_verb("room/1"), "");
    }

    /// restact#626: a stored verb that no longer links is a host fault the operator has to fix
    /// (redeploy or remove it), so 500 and not a retryable 503 or the 422 fallback.
    #[test]
    fn restact_status_maps_verb_unlinkable_to_500() {
        assert_eq!(restact_status("verb-unlinkable"), StatusCode::INTERNAL_SERVER_ERROR);
        let (s, code, _) =
            invoke_error_parts(InvokeError::Refused { code: "verb-unlinkable".into(), detail: "x".into() });
        assert_eq!((s, code.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, "verb-unlinkable"));
    }

    /// restact#999: a callee's dangling-ref fault reaches its caller as the code `internal`
    /// (the composed `InvocationError`). When the caller propagates it, the request is a 500,
    /// not the 422 an unknown code falls back to.
    #[test]
    fn restact_status_maps_internal_to_500() {
        assert_eq!(restact_status("internal"), StatusCode::INTERNAL_SERVER_ERROR);
        let (s, code, _) = invoke_error_parts(InvokeError::Guest { code: "internal".into(), message: "x".into() });
        assert_eq!((s, code.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, "internal"));
        // The sibling propagated code stays 503.
        assert_eq!(restact_status("unavailable"), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A server-side deadline is a gateway-style timeout (504), never the 408 that reports a client
    /// too slow to send its request; the status table and the invoke mapping agree.
    #[test]
    fn a_server_deadline_timeout_answers_504_on_every_mapping() {
        assert_eq!(restact_status("timeout"), StatusCode::GATEWAY_TIMEOUT);
        let (s, code, _) = invoke_error_parts(InvokeError::Timeout);
        assert_eq!((s, code.as_str()), (StatusCode::GATEWAY_TIMEOUT, "timeout"));
        let row = CODES.iter().find(|(c, ..)| *c == "timeout").expect("timeout is a reserved code");
        assert_eq!(row.1, 504);
        // A composed callee's `timeout` passed up the tree keeps its code and so its status.
        let (s, code, _) = invoke_error_parts(InvokeError::Guest { code: "timeout".into(), message: "x".into() });
        assert_eq!(code, "timeout");
        assert_eq!(s, StatusCode::GATEWAY_TIMEOUT);
        // No Retry-After on a 504 (a deadline the server enforced recurs on retry); the body-cut 408 keeps it.
        let r = problem(StatusCode::GATEWAY_TIMEOUT, "timeout", "x".into(), "/act");
        assert!(r.headers().get(axum::http::header::RETRY_AFTER).is_none());
        let r = invoke_error_to_problem("v", InvokeError::Timeout);
        assert_eq!(r.status(), StatusCode::GATEWAY_TIMEOUT);
        assert!(r.headers().get(axum::http::header::RETRY_AFTER).is_none());
        let r = problem(StatusCode::REQUEST_TIMEOUT, "timeout", "x".into(), "/act");
        assert_eq!(r.headers().get(axum::http::header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]));
    }

    /// Waiting does not make the same call cheaper, so a call that met a limit of its own carries no `Retry-After`
    /// (ADR-0057). Another `429` keeps its own.
    #[test]
    fn a_call_that_met_its_own_limit_carries_no_retry_after() {
        let relayed = |text: &str| InvokeError::Guest { code: "cpu-budget".into(), message: text.into() };
        for e in [
            InvokeError::OutOfFuel,
            InvokeError::BudgetExhausted,
            InvokeError::ScriptLimit { limit: crate::wasm_exec::ScriptLimit::Cpu, detail: "x".into() },
            relayed("sub-verb CPU budget exhausted"),
            relayed("a call of this verb used up its fuel limit"),
            InvokeError::Remote { status: 429, code: "cpu-budget".into(), detail: "x".into(), over_limit: false },
            InvokeError::Guest { code: crate::llm::LLM_CALLS_EXCEEDED.into(), message: "x".into() },
        ] {
            let form = format!("{e:?}");
            let r = invoke_error_to_problem("v", e);
            assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS, "{form}");
            assert!(r.headers().get(axum::http::header::RETRY_AFTER).is_none(), "{form}");
        }
        let r = problem(StatusCode::TOO_MANY_REQUESTS, "quota", "x".into(), "v");
        assert_eq!(r.headers().get(axum::http::header::RETRY_AFTER).map(|v| v.as_bytes()), Some(&b"1"[..]));
    }

    #[test]
    fn restact_status_maps_reserved_codes_and_defaults_to_422() {
        assert_eq!(restact_status("timeout"), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(restact_status("cpu-budget"), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(restact_status("quota"), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(restact_status("forbidden"), StatusCode::FORBIDDEN);
        // Function purity (C2): a function attempting a side effect → 403.
        assert_eq!(restact_status("forbidden-side-effect"), StatusCode::FORBIDDEN);
        assert_eq!(restact_status("unauthorized"), StatusCode::UNAUTHORIZED);
        assert_eq!(restact_status("composition-cycle"), StatusCode::LOOP_DETECTED);
        assert_eq!(restact_status("property-final"), StatusCode::CONFLICT);
        assert_eq!(restact_status("not-found"), StatusCode::NOT_FOUND);
        // `set-at-if` refused under `atomic-invocation` (ADR-0046) — same family as `unsupported-feature`.
        assert_eq!(restact_status("unsupported-feature"), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(restact_status("unsupported-consistency"), StatusCode::NOT_IMPLEMENTED);
        // ADR-0095 D7: the `llm` typed-connector's ONE-execution-locus refusal
        // — a standing gap in what this server does, so 501.
        assert_eq!(restact_status("typed-call-unavailable-under-isolation"), StatusCode::NOT_IMPLEMENTED);
        // D8's own `llm` typed-connector codes.
        assert_eq!(restact_status("budget-unconfigured"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("llm-provider-unsupported"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("connector-kind-mismatch"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("llm-model-not-allowed"), StatusCode::FORBIDDEN);
        assert_eq!(restact_status("llm-request-too-large"), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(restact_status("llm-calls-exceeded"), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(restact_status("llm-upstream-error"), StatusCode::BAD_GATEWAY);
        // ADR-0095 D8's budget-plane taxonomy.
        assert_eq!(restact_status("budget-unconfigured"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("budget-ungoverned"), StatusCode::FORBIDDEN);
        assert_eq!(restact_status("budget-exhausted"), StatusCode::TOO_MANY_REQUESTS);
        // Host-fault codes are 500, not client errors (ADR-0024).
        assert_eq!(restact_status("trap"), StatusCode::INTERNAL_SERVER_ERROR);
        // No component raises the retired runner names any more, so they take the 422 default.
        assert_eq!(restact_status("script-runtime"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("script-frame"), StatusCode::UNPROCESSABLE_ENTITY);
        // An unknown / application code falls back to 422 invalid-input.
        assert_eq!(restact_status("script-error"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("totally-made-up"), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn invoke_error_parts_maps_each_variant() {
        let hit = crate::quota::QuotaHit {
            dimension: "calls",
            retry_after_secs: Some(60),
            pre_run: false,
            webhook_account: false,
        };
        let (s, c, d) = invoke_error_parts(InvokeError::Quota(hit));
        assert_eq!((s, c.as_str()), (StatusCode::TOO_MANY_REQUESTS, "quota"));
        assert_eq!(d, "per-tenant calls quota exhausted; window resets in ~60s");

        let (s, c, _) = invoke_error_parts(InvokeError::NotFound);
        assert_eq!((s, c.as_str()), (StatusCode::NOT_FOUND, "not-found"));

        let (s, c, _) = invoke_error_parts(InvokeError::MethodMismatch(VerbKind::Function));
        assert_eq!((s, c.as_str()), (StatusCode::METHOD_NOT_ALLOWED, "method-not-allowed"));

        let (s, c, d) = invoke_error_parts(InvokeError::FunctionSideEffect("nope".into()));
        assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::FORBIDDEN, "forbidden-side-effect", "nope"));

        // A guest error whose code is reserved adopts that code's status.
        let (s, c, d) = invoke_error_parts(InvokeError::Guest { code: "forbidden".into(), message: "no".into() });
        assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::FORBIDDEN, "forbidden", "no"));

        // A worker-mapped remote failure takes the status of its code, not the wire's.
        let (s, c, d) = invoke_error_parts(InvokeError::Remote {
            status: 409,
            code: "conflict".into(),
            detail: "clash".into(),
            over_limit: false,
        });
        assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::CONFLICT, "conflict", "clash"));

        // The wire's status number never decides: a 400 `invalid-input` is the table's 422, and an
        // unregistered code is 422 whatever number it travels with.
        for (st, code) in [(400u16, "invalid-input"), (400, "out-of-stock")] {
            let (s, ..) = invoke_error_parts(InvokeError::Remote {
                status: st,
                code: code.into(),
                detail: "d".into(),
                over_limit: false,
            });
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{st} {code}");
        }
        let (s, c, _) = invoke_error_parts(InvokeError::BadRequest("d".into()));
        assert_eq!((s, c.as_str()), (StatusCode::BAD_REQUEST, "invalid-input"));
    }

    #[test]
    fn registration_error_code_is_reserved_or_application_error() {
        assert_eq!(registration_error_code(InvokeError::Trap("x".into())), "trap");
        assert_eq!(registration_error_code(InvokeError::Timeout), "timeout");
        assert_eq!(registration_error_code(InvokeError::Guest { code: "quota".into(), message: "m".into() }), "quota");
        assert_eq!(
            registration_error_code(InvokeError::Guest { code: "sold-out".into(), message: "m".into() }),
            "application-error"
        );
        assert_eq!(
            registration_error_code(InvokeError::Remote {
                status: 422,
                code: "sold-out".into(),
                detail: "d".into(),
                over_limit: false
            }),
            "application-error"
        );
        assert_eq!(
            registration_error_code(InvokeError::Refused { code: "route-error".into(), detail: "d".into() }),
            "internal"
        );
        for code in ["script-runtime", "script-frame", "totally-made-up"] {
            assert_eq!(
                registration_error_code(InvokeError::Remote {
                    status: 500,
                    code: code.into(),
                    detail: "d".into(),
                    over_limit: false
                }),
                "application-error",
                "{code}"
            );
        }
        assert_eq!(
            registration_error_code(InvokeError::Guest { code: "route-error".into(), message: "m".into() }),
            "internal"
        );
        // These names are no host's code, so a verb's use of one is its own.
        for code in ["quota-exceeded", "store-error", "host-error", "too-large", "egress-busy", "egress-method-refused"]
        {
            assert_eq!(
                registration_error_code(InvokeError::Guest { code: code.into(), message: "m".into() }),
                "application-error",
                "{code}"
            );
        }
        for code in [
            "unavailable",
            "egress-denied",
            "secret-denied",
            "splice-slot-conflict",
            "cancelled",
            "llm-upstream-error",
            "budget-exhausted",
            "connector-kind-mismatch",
            "typed-call-unavailable-under-isolation",
            "invalid-verb-response",
            "signature-invalid",
        ] {
            assert_eq!(
                registration_error_code(InvokeError::Guest { code: code.into(), message: "m".into() }),
                code,
                "{code} is registered"
            );
        }
        assert_eq!(registration_error_code(InvokeError::Unavailable("u".into())), "unavailable");
        assert_eq!(registration_error_code(InvokeError::Internal("i".into())), "internal");
        assert_eq!(
            registration_error_code(InvokeError::Guest { code: "invalid-input".into(), message: "m".into() }),
            "invalid-input"
        );
        // Every variant the host mints on its own lands in the vocabulary.
        let hit = || crate::quota::QuotaHit {
            dimension: "calls",
            retry_after_secs: None,
            pre_run: false,
            webhook_account: false,
        };
        for e in [
            InvokeError::OutOfMemory,
            InvokeError::OutOfFuel,
            InvokeError::BudgetExhausted,
            InvokeError::Composition("c".into()),
            InvokeError::NotFound,
            InvokeError::VerbNotDeployed,
            InvokeError::MethodMismatch(VerbKind::Function),
            InvokeError::Unauthorized,
            InvokeError::Forbidden("f".into()),
            InvokeError::PropertyForbidden("f".into()),
            InvokeError::PropertyFinal("p".into()),
            InvokeError::PreconditionFailed("p".into()),
            InvokeError::Quota(hit()),
            InvokeError::TooLarge("t".into()),
            InvokeError::FunctionSideEffect("s".into()),
        ] {
            let name = format!("{e:?}");
            assert_ne!(registration_error_code(e), "application-error", "{name} is a host code");
        }
    }

    #[test]
    fn every_code_in_the_status_table_is_kept_or_internal_exactly_once() {
        let codes: Vec<&str> = CODES.iter().map(|(c, _, _)| *c).collect();
        assert!(codes.len() > 40, "the status table holds {} codes", codes.len());
        for c in codes {
            let kept = REGISTERED_CODES.contains(&c);
            let internal = HOST_SIDE_CODES.contains(&c);
            assert_eq!(
                u8::from(kept) + u8::from(internal),
                1,
                "{c}: a status-table code must be in exactly one of kept or internal"
            );
        }
    }

    #[test]
    fn problem_value_carries_restact_fields() {
        let v = problem_value(StatusCode::NOT_FOUND, "not-found", "gone".into(), "docs/1:summarize");
        assert_eq!(v["status"], 404);
        assert_eq!(v["restact_code"], "not-found");
        assert_eq!(v["restact_verb"], ":summarize");
        assert_eq!(v["detail"], "gone");
        assert_eq!(v["type"], "about:blank");
    }
}
