//! HTTP response and error builders — pure, `AppState`-free helpers.
//!
//! RFC 9457 Problem Details, the `InvokeError` → (status, code, detail) mapping,
//! the reserved-`restact_code` → HTTP status table, and the small typed response
//! constructors the handlers share. Kept side-effect-free so the error mapping is
//! unit-testable in isolation; the one response builder that needs `AppState`
//! (`produced_response`, which resolves a verb's `produces`) stays in `main.rs`.

use axum::{
    body::Body,
    http::{
        header::{ALLOW, CONTENT_TYPE, ETAG},
        HeaderValue, StatusCode,
    },
    response::Response,
};

use crate::wasm_exec::InvokeError;

pub(crate) fn options_response(methods: &[&str]) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    resp.headers_mut().insert(
        ALLOW,
        HeaderValue::from_str(&methods.join(", ")).unwrap_or(HeaderValue::from_static("OPTIONS")),
    );
    resp
}

/// Response extension set on a `404 verb-not-deployed` problem, so a caller that must answer
/// `not-found` instead (the bare-path accessor arm, ADR-0138 A3) reads a typed marker, never the
/// rendered body.
#[derive(Clone, Copy)]
pub(crate) struct VerbNotDeployedMarker;

pub(crate) fn invoke_error_to_problem(verb: &str, e: InvokeError) -> Response {
    // A quota 429's Retry-After is corrected below: the generic advisory `1`
    // (MIN-8) is honest for a transient compute-budget 429 but not for a quota
    // hit, where the rollover is knowable (windowed) or waiting won't help at
    // all (lifetime caps, the storage dimension) — ADR-0057.
    let quota_retry = match &e {
        InvokeError::Quota(hit) => Some(hit.retry_after_secs),
        // The object-count refusal as a verb frame carries it (a guest that let the call's
        // `quota` error through, or a worker's relayed answer): it keeps its meaning, so it
        // keeps the absence of a retry time too.
        InvokeError::Guest { code, message: text } | InvokeError::Remote { code, detail: text, .. }
            if code == "quota" && *text == crate::quota::QuotaHit::objects().detail() =>
        {
            Some(None)
        }
        _ => None,
    };
    let (status, code, detail) = invoke_error_parts(e);
    let absent = code == "verb-not-deployed";
    let mut resp = problem(status, &code, detail, verb);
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
        Timeout => (StatusCode::REQUEST_TIMEOUT, "timeout".into(), "wall-clock deadline exceeded".into()),
        OutOfMemory => (StatusCode::INSUFFICIENT_STORAGE, "memory-limit".into(), "memory limit exceeded".into()),
        OutOfFuel => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "CPU budget exhausted".into()),
        // Shared-pool exhaustion is a compute-budget condition (frozen §Errors).
        BudgetExhausted => (StatusCode::TOO_MANY_REQUESTS, "cpu-budget".into(), "shared request compute budget exhausted".into()),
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
        MethodMismatch(k) => (
            StatusCode::METHOD_NOT_ALLOWED,
            "method-not-allowed".into(),
            format!("verb is a {k:?}; invoke it with {}", k.method()),
        ),
        Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".into(), "authentication required".into()),
        Forbidden(m) => (StatusCode::FORBIDDEN, "forbidden".into(), m),
        PropertyFinal(m) => (StatusCode::CONFLICT, "property-final".into(), m),
        PreconditionFailed(m) => (StatusCode::PRECONDITION_FAILED, "precondition-failed".into(), m),
        Quota(hit) => (StatusCode::TOO_MANY_REQUESTS, "quota".into(), hit.detail()),
        TooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, "object-too-large".into(), m),
        FunctionSideEffect(m) => (StatusCode::FORBIDDEN, "forbidden-side-effect".into(), m),
        // A worker process already mapped the failure; honor it verbatim.
        Remote { status, code, detail } => {
            // An error status only: a worker reply naming a 1xx, 2xx, 3xx or out-of-range status is a host fault.
            let status = if (400..=599).contains(&status) { StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR) } else { StatusCode::INTERNAL_SERVER_ERROR };
            (status, code, detail)
        }
        Trap(m) => (StatusCode::INTERNAL_SERVER_ERROR, "trap".into(), format!("guest trapped: {m}")),
        // ADR-0087 R5: the secrets backend was unreachable at runtime — 503,
        // never a fallback to storing the value. `unavailable` is minted under
        // the frozen draft §Errors table's own extension point ("Additional
        // values MAY be registered", {{iana}}) — not new protocol grammar.
        Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, "unavailable".into(), m),
        // Damaged stored data (a dangling or corrupt `$blob` reference): a host fault, 500.
        Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, "internal".into(), m),
        // A host rule that names its own reserved code (ADR-0094's
        // creating-write rule): the status comes from the ONE table below,
        // exactly as it does for a guest-propagated reserved code.
        Refused { code, detail } => (restact_status(&code), code, detail),
    }
}

/// HTTP status for a reserved `restact_code`, reachable from the sibling modules
/// that mint their own codes rather than an `InvokeError` — today
/// `egress::EgressError::status` (ADR-0094 D9), so the mediated call's refusals
/// take their status from the ONE table below instead of a second copy.
pub(crate) fn restact_status_for(code: &str) -> StatusCode {
    restact_status(code)
}

/// The codes the host reserves: each has a status, a header or a meaning only the host may attest.
/// Adding an arm to `restact_status` means adding the code here (a unit test walks the table).
pub(crate) const HOST_CODES: &[&str] = &[
    "timeout", "cpu-budget", "quota", "memory-limit", "composition-cycle", "disallowed-import",
    "not-declared", "forbidden", "forbidden-side-effect", "delegation-bound", "verb-unlinkable",
    "unauthorized", "object-too-large", "unsupported-feature", "unsupported-consistency", "conflict",
    "property-final", "ancestor-claim", "precondition-failed", "not-found", "verb-not-deployed",
    "unavailable", "egress-denied", "egress-connector-ungoverned", "egress-not-allowed",
    "egress-blocked-address", "secret-not-declared", "secret-not-bound", "secret-not-mount",
    "secret-denied", "secret-too-short", "placeholder-in-caller-data", "egress-connector-invalid",
    "connector-birth-ungoverned", "connector-typed-not-http", "egress-method-refused",
    "splice-slot-conflict", "splice-body-not-json", "egress-busy", "egress-bounds-exceeded",
    "egress-redirect-refused", "egress-upstream-error", "secret-unresolvable", "secret-not-utf8",
    "egress-unavailable-in-worker", "mediated-egress-unavailable",
    "typed-call-unavailable-under-isolation", "budget-unconfigured", "llm-provider-unsupported",
    "connector-kind-mismatch", "llm-model-not-allowed", "llm-request-too-large", "llm-calls-exceeded",
    "llm-upstream-error", "budget-ungoverned", "budget-exhausted", "script-runtime", "script-frame",
    "trap", "store-error", "internal", "method-not-allowed", "invalid-input",
    // Registered or host-raised codes with no arm in `restact_status` (they take the 422 fallback or
    // a status set where they are raised): every code the host emits for its own conditions is reserved.
    "application-error", "cancelled", "invalid-call-graph", "invalid-component", "invalid-filter",
    "invalid-source", "object-binding", "payload-too-large", "unsupported-language", "host-error",
    "module-too-large",
];

/// Whether `code` is a host-reserved code (see [`HOST_CODES`]).
pub(crate) fn is_host_code(code: &str) -> bool {
    HOST_CODES.contains(&code)
}

/// The table's guest-raisable column: whether a verb may return `code` as its own error. Default
/// false; a host code a verb raises without the host having minted it in this request tree answers
/// `invalid-input` (ADR-0144).
pub(crate) fn guest_raisable(code: &str) -> bool {
    matches!(code, "invalid-input" | "forbidden" | "not-found" | "conflict")
}

/// HTTP status for a reserved `restact_code` (frozen draft §Errors). Unknown
/// codes (guest application errors) fall back to 422 (invalid-input).
fn restact_status(code: &str) -> StatusCode {
    match code {
        "timeout" => StatusCode::REQUEST_TIMEOUT,                       // 408
        "cpu-budget" | "quota" => StatusCode::TOO_MANY_REQUESTS,        // 429
        "memory-limit" => StatusCode::INSUFFICIENT_STORAGE,            // 507
        "composition-cycle" => StatusCode::LOOP_DETECTED,              // 508
        // ADR-0109 D7: a credential bound by delegation (a sub-token, a delegated
        // token, or the actor of a live grant) on an act it may never perform.
        "disallowed-import" | "not-declared" | "forbidden" | "forbidden-side-effect"
        | "delegation-bound" => {
            StatusCode::FORBIDDEN
        } // 403
        // A stored verb that no longer links against this host: a host-side fault the operator
        // fixes by redeploying or deleting it.
        "verb-unlinkable" => StatusCode::INTERNAL_SERVER_ERROR,       // 500
        "unauthorized" => StatusCode::UNAUTHORIZED,                   // 401
        "object-too-large" => StatusCode::PAYLOAD_TOO_LARGE,          // 413
        "unsupported-feature" => StatusCode::NOT_IMPLEMENTED,         // 501
        // `set-at-if` refused under the `atomic-invocation` level (ADR-0046's
        // amendment, 2026-08-08): the level/feature is not admitted, same
        // family as `unsupported-feature`.
        "unsupported-consistency" => StatusCode::NOT_IMPLEMENTED,     // 501
        "conflict" | "property-final" | "ancestor-claim" => StatusCode::CONFLICT, // 409
        "precondition-failed" => StatusCode::PRECONDITION_FAILED,     // 412 (If-Match)
        "not-found" | "verb-not-deployed" => StatusCode::NOT_FOUND,    // 404
        // ADR-0087 R5: the mediated secrets mount's backend was unreachable.
        "unavailable" => StatusCode::SERVICE_UNAVAILABLE,              // 503
        // ADR-0094 D9: the mediated outbound call's taxonomy. Each code maps to
        // a DISTINCT caller fallback; the names are the ADR's, and the codes
        // this implementation adds beyond D9's table are marked (+) in
        // `egress.rs`.
        "egress-denied"
        | "egress-connector-ungoverned"
        | "egress-not-allowed"
        | "egress-blocked-address"
        | "secret-not-declared"
        | "secret-not-bound"
        | "secret-not-mount"
        | "secret-denied"
        // (+) fix round 2, C1: a resolved value under D7.1's scrub floor.
        | "secret-too-short"
        | "placeholder-in-caller-data" => StatusCode::FORBIDDEN,       // 403
        "egress-connector-invalid"
        | "connector-birth-ungoverned"
        | "connector-typed-not-http"
        | "egress-method-refused"
        | "splice-slot-conflict"
        | "splice-body-not-json" => StatusCode::UNPROCESSABLE_ENTITY,  // 422
        "egress-busy" => StatusCode::TOO_MANY_REQUESTS,                // 429
        "egress-bounds-exceeded" => StatusCode::PAYLOAD_TOO_LARGE,     // 413
        "egress-redirect-refused" | "egress-upstream-error" => StatusCode::BAD_GATEWAY, // 502
        // The backend was unreachable / the key absent at send time (503), and
        // the surface's own two "not here" answers: the feature does not exist
        // on this host (404, the code an embedder's route answers `None` with),
        // and the send seam (501).
        "secret-unresolvable" | "secret-not-utf8" | "egress-unavailable-in-worker" => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        "mediated-egress-unavailable" => StatusCode::NOT_FOUND,        // 404
        // ADR-0095 D7: the ONE execution locus rule restated for the `llm`
        // typed-connector interface — same status as ADR-0094's own
        // `egress-unavailable-in-worker` (an isolation worker never resolves a
        // secret value; the linker-level seam).
        "typed-call-unavailable-under-isolation" => StatusCode::SERVICE_UNAVAILABLE, // 503
        // D2/D6: the connector carries no `budget` member at all — an
        // admission check AND, past presence,
        // ADR-0095 D8's error taxonomy for the budget plane itself
        // (amendment §8; `budget.rs`: an unusable/legacy-shaped
        // envelope, or the budget's own owner not matching the connector's
        // own owner, ADR-0095 amendment item 1/B1) — same code, same status,
        // both arms of one refusal reused by construction (merge:
        // A and B each added this arm; kept the one, folded the comment).
        "budget-unconfigured" => StatusCode::UNPROCESSABLE_ENTITY,     // 422
        // D8: the connector's `provider` is not a registered/implemented row.
        "llm-provider-unsupported" => StatusCode::UNPROCESSABLE_ENTITY, // 422
        // D8: a call through `llm` named a connector of another kind.
        "connector-kind-mismatch" => StatusCode::UNPROCESSABLE_ENTITY, // 422
        // D8: the requested model is not in `models.allowed`, or none could be
        // resolved at all (no request model and no connector default).
        "llm-model-not-allowed" => StatusCode::FORBIDDEN,              // 403
        // D8: a D3 cap (message count or total request bytes) was exceeded.
        "llm-request-too-large" => StatusCode::PAYLOAD_TOO_LARGE,      // 413
        // D8: the per-invocation-tree call cap (D3) was exceeded.
        "llm-calls-exceeded" => StatusCode::TOO_MANY_REQUESTS,         // 429
        // D8: the provider responded with an error status (a bounded, scrubbed
        // excerpt — never the raw body).
        "llm-upstream-error" => StatusCode::BAD_GATEWAY,               // 502
        // `<b>/state` is writable by someone other than its own owner — the
        // budget is not governed the way D6's write-authority rule requires.
        "budget-ungoverned" => StatusCode::FORBIDDEN,                  // 403
        // Transient: the period's root or subject usd/call ceiling would be
        // exceeded. Never retried by the host; the detail names which ceiling
        // bound.
        "budget-exhausted" => StatusCode::TOO_MANY_REQUESTS,           // 429
        // A broken runner/frame is a host fault, not a client error (ADR-0024).
        // `store-error` (I-1): a durable-store write refusal —
        // the same code/status the deploy-management plane's own
        // `DeployError::Io` handling uses (`management.rs`'s
        // `store_error_problem`), reached here via `InvokeError::Refused` on
        // the object-data plane's cascade delete (`wasm_exec/data.rs`).
        "script-runtime" | "script-frame" | "trap" | "store-error" | "internal" => {
            StatusCode::INTERNAL_SERVER_ERROR
        } // 500
        _ => StatusCode::UNPROCESSABLE_ENTITY,                         // 400/422 invalid-input (incl. script-error)
    }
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

/// RFC 9457 Problem Details response with a `restact_code`.
pub(crate) fn problem(status: StatusCode, code: &str, detail: String, verb: &str) -> Response {
    let body = problem_value(status, code, detail, verb);
    let mut resp = Response::new(Body::from(serde_json::to_vec(&body).unwrap_or_default()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/problem+json"));
    // MOD-E2: a `401` MUST carry a `WWW-Authenticate` challenge (RFC 9110 §11 / RFC
    // 6750). REST:ACT authenticates with a bearer token, so advertise `Bearer`.
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            axum::http::header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer"),
        );
    }
    // MIN-8: a rate/budget rejection (`429`) and a server-side timeout (`408`) carry
    // an advisory `Retry-After` (RFC 9110 §10.2.3) so a client backs off.
    if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::REQUEST_TIMEOUT {
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// 503 `unavailable` + `Retry-After`: the host is at its in-flight wasm cap.
pub(crate) fn wasm_saturated_problem(verb: &str) -> Response {
    let mut resp = problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable",
        "too many verbs executing; retry later".to_string(),
        verb,
    );
    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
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

pub(crate) fn json_response(status: StatusCode, value: serde_json::Value) -> Response {
    let mut resp = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}

pub(crate) fn octet_response(status: StatusCode, bytes: Vec<u8>) -> Response {
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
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

/// The base media type (lowercased, parameters + whitespace stripped), e.g.
/// `application/activity+json; charset=utf-8` → `application/activity+json`.
pub(crate) fn media_base(ct: &str) -> String {
    ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// The strict Content-Security-Policy on every served verb output and stored blob: no script,
/// no plugins, no frames loaded, no form submission, inline style and remote images only.
/// `frame-ancestors` does not fall back to `default-src`, so it is spelled out: only a page on
/// the host's own origin may frame the response (the built-in site's docs page frames
/// `docs:renderHTML` output in a sandboxed iframe), and every other origin is refused.
pub(crate) const STRICT_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; \
     base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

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

/// The one place a verb output's response headers are hardened, given its FINAL Content-Type:
/// `nosniff`, the strict CSP, and `Content-Disposition: attachment` for a script-capable type
/// other than HTML (HTML stays inline: docs pages, render-html). A value that is not exactly one
/// media type (a comma list, a slash-less value) fails closed: a browser may read it as a
/// script-capable type the classifier did not see, so it is an attachment too. Callers must not
/// insert these headers themselves.
pub(crate) fn harden_verb_output_headers(headers: &mut axum::http::HeaderMap, content_type: &str) {
    use axum::http::HeaderValue;
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("content-security-policy", HeaderValue::from_static(STRICT_CSP));
    let base = media_base(content_type);
    if !is_single_media_type(content_type) || (base != "text/html" && is_script_capable_media_type(&base)) {
        headers.insert(
            axum::http::header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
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

    /// Every code `restact_status` names (read from its arms) plus the codes `invoke_error_response`
    /// mints itself. Adding a reserved code means adding it here AND giving it a guest-raisable value.
    const RESERVED_CODES: &[&str] = &[
        "timeout", "cpu-budget", "quota", "memory-limit", "composition-cycle", "disallowed-import",
        "not-declared", "forbidden", "forbidden-side-effect", "delegation-bound", "verb-unlinkable",
        "unauthorized", "object-too-large", "unsupported-feature", "unsupported-consistency", "conflict",
        "property-final", "ancestor-claim", "precondition-failed", "not-found", "verb-not-deployed",
        "unavailable", "egress-denied", "egress-connector-ungoverned", "egress-not-allowed",
        "egress-blocked-address", "secret-not-declared", "secret-not-bound", "secret-not-mount",
        "secret-denied", "secret-too-short", "placeholder-in-caller-data", "egress-connector-invalid",
        "connector-birth-ungoverned", "connector-typed-not-http", "egress-method-refused",
        "splice-slot-conflict", "splice-body-not-json", "egress-busy", "egress-bounds-exceeded",
        "egress-redirect-refused", "egress-upstream-error", "secret-unresolvable", "secret-not-utf8",
        "egress-unavailable-in-worker", "mediated-egress-unavailable",
        "typed-call-unavailable-under-isolation", "budget-unconfigured", "llm-provider-unsupported",
        "connector-kind-mismatch", "llm-model-not-allowed", "llm-request-too-large", "llm-calls-exceeded",
        "llm-upstream-error", "budget-ungoverned", "budget-exhausted", "script-runtime", "script-frame",
        "trap", "store-error", "internal", "method-not-allowed", "invalid-input",
    ];

    /// The only reserved codes a verb may raise itself.
    const GUEST_RAISABLE: &[&str] = &["invalid-input", "forbidden", "not-found", "conflict"];

    #[test]
    fn only_the_four_guest_raisable_codes_are_raisable_by_a_verb() {
        for code in RESERVED_CODES {
            assert_eq!(
                guest_raisable(code),
                GUEST_RAISABLE.contains(code),
                "guest_raisable({code:?}) must be {}",
                GUEST_RAISABLE.contains(code)
            );
        }
    }

    #[test]
    fn every_table_arm_and_tested_code_is_a_host_code() {
        for c in RESERVED_CODES {
            assert!(is_host_code(c), "{c:?} is missing from HOST_CODES");
        }
        let src = include_str!("http_util.rs");
        let start = src.find("fn restact_status(code: &str)").expect("restact_status");
        let end = src[start..].find("_ => StatusCode::UNPROCESSABLE_ENTITY").expect("fallback arm") + start;
        for line in src[start..end].lines().filter(|l| !l.trim_start().starts_with("//")) {
            for (i, tok) in line.split("//").next().unwrap_or("").split('"').enumerate() {
                if i % 2 == 1 {
                    assert!(is_host_code(tok), "{tok:?} has a status arm but is not in HOST_CODES");
                }
            }
        }
        for c in ["application-error", "cancelled", "invalid-call-graph", "invalid-component", "invalid-filter", "invalid-source", "object-binding", "payload-too-large", "unsupported-language", "host-error", "module-too-large"] {
            assert!(is_host_code(c) && !guest_raisable(c), "{c}");
        }
    }

    #[test]
    fn every_code_in_the_status_table_has_a_guest_raisable_value() {
        // Walks the arms of `restact_status` so a code added there without a column value fails here.
        let src = include_str!("http_util.rs");
        let start = src.find("fn restact_status(code: &str)").expect("restact_status");
        let end = src[start..].find("_ => StatusCode::UNPROCESSABLE_ENTITY").expect("fallback arm") + start;
        let mut seen = Vec::new();
        for line in src[start..end].lines().filter(|l| !l.trim_start().starts_with("//")) {
            let code_part = line.split("//").next().unwrap_or("");
            for (i, tok) in code_part.split('"').enumerate() {
                if i % 2 == 1 {
                    seen.push(tok.to_string());
                }
            }
        }
        assert!(seen.len() > 40, "the walk found only {} codes", seen.len());
        for code in &seen {
            assert!(RESERVED_CODES.contains(&code.as_str()), "{code:?} is in the status table but not in RESERVED_CODES: give it a guest_raisable value");
        }
    }

    #[test]
    fn strict_csp_is_pinned_exactly_with_frame_ancestors_self() {
        assert_eq!(
            STRICT_CSP,
            "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'; frame-ancestors 'self'",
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
        // MIN-9: no colon (a bare-object data-plane path, or a site-asset name) → no
        // verb, so restact_verb is empty rather than echoing a non-verb path.
        assert_eq!(colon_verb("index.html"), "");
        assert_eq!(colon_verb("room/1"), "");
    }

    /// restact#626: a stored verb that no longer links is a host fault the operator has to fix
    /// (redeploy or remove it), so 500 and not a retryable 503 or the 422 fallback.
    #[test]
    fn restact_status_maps_verb_unlinkable_to_500() {
        assert_eq!(restact_status("verb-unlinkable"), StatusCode::INTERNAL_SERVER_ERROR);
        let (s, code, _) = invoke_error_parts(InvokeError::Refused { code: "verb-unlinkable".into(), detail: "x".into() });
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

    #[test]
    fn restact_status_maps_reserved_codes_and_defaults_to_422() {
        assert_eq!(restact_status("timeout"), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(restact_status("cpu-budget"), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(restact_status("quota"), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(restact_status("forbidden"), StatusCode::FORBIDDEN);
        // Function purity (C2): a function attempting a side effect → 403.
        assert_eq!(restact_status("forbidden-side-effect"), StatusCode::FORBIDDEN);
        assert_eq!(restact_status("unauthorized"), StatusCode::UNAUTHORIZED);
        assert_eq!(restact_status("composition-cycle"), StatusCode::LOOP_DETECTED);
        assert_eq!(restact_status("property-final"), StatusCode::CONFLICT);
        assert_eq!(restact_status("not-found"), StatusCode::NOT_FOUND);
        // `set-at-if` refused under `atomic-invocation` (ADR-0046's amendment,
        // 2026-08-08) — same family as `unsupported-feature`.
        assert_eq!(restact_status("unsupported-feature"), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(restact_status("unsupported-consistency"), StatusCode::NOT_IMPLEMENTED);
        // ADR-0095 D7: the `llm` typed-connector's ONE-execution-locus refusal
        // — same status family as ADR-0094's `egress-unavailable-in-worker`.
        assert_eq!(
            restact_status("typed-call-unavailable-under-isolation"),
            StatusCode::SERVICE_UNAVAILABLE
        );
        // D8's own `llm` typed-connector codes.
        assert_eq!(
            restact_status("budget-unconfigured"),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            restact_status("llm-provider-unsupported"),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            restact_status("connector-kind-mismatch"),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            restact_status("llm-model-not-allowed"),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            restact_status("llm-request-too-large"),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            restact_status("llm-calls-exceeded"),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            restact_status("llm-upstream-error"),
            StatusCode::BAD_GATEWAY
        );
        // ADR-0095 D8's budget-plane taxonomy (amendment §8).
        assert_eq!(restact_status("budget-unconfigured"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("budget-ungoverned"), StatusCode::FORBIDDEN);
        assert_eq!(restact_status("budget-exhausted"), StatusCode::TOO_MANY_REQUESTS);
        // Host-fault codes are 500, not client errors (ADR-0024).
        assert_eq!(restact_status("trap"), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(restact_status("script-runtime"), StatusCode::INTERNAL_SERVER_ERROR);
        // An unknown / application code falls back to 422 invalid-input.
        assert_eq!(restact_status("script-error"), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(restact_status("totally-made-up"), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn invoke_error_parts_maps_each_variant() {
        let hit = crate::quota::QuotaHit { dimension: "calls", retry_after_secs: Some(60) };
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
        let (s, c, d) =
            invoke_error_parts(InvokeError::Guest { code: "forbidden".into(), message: "no".into() });
        assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::FORBIDDEN, "forbidden", "no"));

        // A worker-mapped remote failure is honored verbatim.
        let (s, c, d) = invoke_error_parts(InvokeError::Remote {
            status: 409,
            code: "conflict".into(),
            detail: "clash".into(),
        });
        assert_eq!((s, c.as_str(), d.as_str()), (StatusCode::CONFLICT, "conflict", "clash"));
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
