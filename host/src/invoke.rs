//! Verb invocation, idempotency, and asynchronous operations.
//!
//! `GET` function / `POST` action invocation (with a weak ETag + If-None-Match
//! for cacheable functions and Idempotency-Key replay for actions), the AIP-151
//! async-operation resources (start/poll/cancel), and `produced_response` — which
//! stamps a verb's declared output media type plus the nosniff/CSP hardening.

use super::*;

/// Invoke a verb (runs on the blocking pool; enforces method/kind, policy, and
/// quota inside the executor).
pub(crate) async fn invoke_op(
    state: &Arc<AppState>,
    route: &str,
    required: VerbKind,
    principal: Principal,
    body: Bytes,
    if_none_match: Option<String>,
) -> Response {
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    let result = tokio::task::spawn_blocking(move || {
        let r = st.exec.invoke(&route2, Some(required), &principal, input);
        // onLook lifecycle trigger (ADR-0030): a successful `:look` function fires
        // the object's onLook hook + auto-publishes (the "your code runs when I
        // look at your object" reactive-profile case). On the blocking pool since
        // it may run a verb. A no-op unless the verb is named `look`.
        if r.is_ok() && required == VerbKind::Function {
            st.exec.notify_look(&route2, &principal);
        }
        r
    })
    .await;
    match result {
        Ok(Ok(bytes)) => {
            // A function (GET) is safe + cacheable: emit a weak `ETag` over the
            // output and honor `If-None-Match` with a `304` (review M-perf3).
            if required == VerbKind::Function {
                let etag = format!("\"{}\"", store::sha256_hex(&bytes));
                if if_none_match.as_deref() == Some(etag.as_str()) {
                    let mut r = empty_response(StatusCode::NOT_MODIFIED);
                    if let Ok(hv) = HeaderValue::from_str(&etag) {
                        r.headers_mut().insert(ETAG, hv);
                    }
                    return r;
                }
                let mut resp = produced_response(state, route, bytes);
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    resp.headers_mut().insert(ETAG, hv);
                }
                return resp;
            }
            produced_response(state, route, bytes)
        }
        Ok(Err(e)) => invoke_error_to_problem(route, e),
        Err(join) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("execution task failed: {join}"),
            route,
        ),
    }
}

/// Invoke an action, honoring an Idempotency-Key (F-3): a repeated key replays
/// the original successful result instead of re-executing the side effect.
pub(crate) async fn invoke_action(
    state: &Arc<AppState>,
    route: &str,
    principal: Principal,
    idem: Option<String>,
    body: Bytes,
) -> Response {
    let Some(key) = idem else {
        return invoke_op(state, route, VerbKind::Action, principal, body, None).await;
    };
    // Scope the cache entry to (principal, route, key), not just (principal,
    // key): a key reused against a *different* route then re-executes instead of
    // replaying an unrelated verb's result (SEC-M1). A repeat on the same route
    // replays per the idempotency contract, regardless of body.
    let ck = format!("{}\u{0}{}\u{0}{}", principal.label(), route, key);
    if let Some(bytes) = state.idempotency.lock_safe().get(&ck).cloned() {
        return produced_response(state, route, bytes); // replay
    }
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    let result = tokio::task::spawn_blocking(move || {
        st.exec.invoke(&route2, Some(VerbKind::Action), &principal, input)
    })
    .await;
    match result {
        Ok(Ok(bytes)) => {
            state.idempotency.lock_safe().insert(ck, bytes.clone());
            produced_response(state, route, bytes)
        }
        Ok(Err(e)) => invoke_error_to_problem(route, e),
        Err(join) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "host-error",
            format!("execution task failed: {join}"),
            route,
        ),
    }
}

/// Start an asynchronous action (F-4, AIP-151): register an operation, run the
/// verb in the background, and respond 202 + Location + the accepted body.
pub(crate) fn start_async(state: &Arc<AppState>, route: &str, principal: Principal, body: Bytes) -> Response {
    // Quota pre-check (mirrors the data-plane write path): refuse to register an
    // operation a tenant has no budget to run, rather than accepting it and only
    // surfacing the refusal on poll. The actual fuel is debited by the executor.
    if state.exec.quota_exceeded(principal.label()) {
        return invoke_error_to_problem(route, InvokeError::Quota);
    }
    let owner = principal.label().to_string();
    let id = format!("op-{}", state.op_counter.fetch_add(1, Ordering::Relaxed));
    state
        .operations
        .lock_safe()
        .insert(id.clone(), Operation { owner, ..Operation::default() });

    let st = state.clone();
    let route_s = route.to_string();
    let id2 = id.clone();
    let input = body.to_vec();
    tokio::spawn(async move {
        let st_inner = st.clone();
        let r = route_s.clone();
        let result = tokio::task::spawn_blocking(move || {
            st_inner.exec.invoke(&r, Some(VerbKind::Action), &principal, input)
        })
        .await;
        let mut ops = st.operations.lock_safe();
        if let Some(op) = ops.get_mut(&id2) {
            if op.cancelled {
                return; // cancelled while running — discard the result
            }
            op.done = true;
            match result {
                Ok(Ok(bytes)) => op.result = Some(bytes),
                Ok(Err(e)) => {
                    let (s, c, d) = invoke_error_parts(e);
                    op.error = Some(problem_value(s, &c, d, &route_s));
                }
                Err(join) => {
                    op.error = Some(problem_value(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "host-error",
                        format!("execution task failed: {join}"),
                        &route_s,
                    ));
                }
            }
        }
    });

    let status_url = format!("/operations/{id}");
    let mut resp = json_response(
        StatusCode::ACCEPTED,
        serde_json::json!({ "callId": id, "statusUrl": status_url }),
    );
    if let Ok(v) = HeaderValue::from_str(&status_url) {
        resp.headers_mut().insert(LOCATION, v);
    }
    resp
}

pub(crate) fn operation_json(id: &str, op: &Operation) -> serde_json::Value {
    let mut v = serde_json::json!({ "name": format!("operations/{id}"), "done": op.done });
    if let Some(bytes) = &op.result {
        v["result"] = serde_json::json!(String::from_utf8_lossy(bytes));
    }
    if let Some(err) = &op.error {
        v["error"] = err.clone();
    }
    v
}

/// Poll an asynchronous operation (AIP-151). Owner-scoped: a caller that is not
/// the operation's owner is told it does not exist (404), so the sequential `op-N`
/// id is not a handle onto another tenant's work.
pub(crate) async fn get_operation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let not_found = || problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), &id);
    match state.operations.lock_safe().get(&id) {
        Some(op) if op.owner == principal.label() => {
            json_response(StatusCode::OK, operation_json(&id, op))
        }
        _ => not_found(),
    }
}

/// Request cancellation of an asynchronous operation (best-effort). Owner-scoped,
/// like `get_operation`: only the operation's owner may cancel it.
pub(crate) async fn cancel_operation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let principal = match authenticate_request(&state, &headers) {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let mut ops = state.operations.lock_safe();
    match ops.get_mut(&id) {
        Some(op) if op.owner == principal.label() => {
            if !op.done {
                op.cancelled = true;
                op.done = true;
                op.error = Some(problem_value(
                    StatusCode::OK,
                    "cancelled",
                    "operation cancellation requested".into(),
                    &id,
                ));
            }
            json_response(StatusCode::OK, operation_json(&id, op))
        }
        // Non-owner or absent: indistinguishable (404), so an id isn't a handle.
        _ => problem(StatusCode::NOT_FOUND, "not-found", format!("no operation '{id}'"), &id),
    }
}

/// A successful invocation response carrying the resolved verb's declared output
/// media type (`produces`; ADR-0023), falling back to `application/octet-stream`
/// when none is declared or the declared value is not a valid header.
fn produced_response(state: &Arc<AppState>, route: &str, bytes: Vec<u8>) -> Response {
    let ct = match state.exec.resolve_produces(route).and_then(|c| HeaderValue::from_str(&c).ok()) {
        Some(hv) => hv,
        None => return octet_response(StatusCode::OK, bytes),
    };
    let is_html = ct.to_str().map(|s| s.starts_with("text/html")).unwrap_or(false);
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, ct);
    // A verb's output is attacker-controlled (it may render uploaded object
    // data); never let a browser sniff it into a more dangerous type, and when
    // it is HTML lock it down so injected markup/links can't execute or escape
    // (review H-sec2 — defense in depth alongside the verb's own escaping).
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    if is_html {
        h.insert(
            "content-security-policy",
            HeaderValue::from_static(
                "default-src 'none'; style-src 'unsafe-inline'; img-src http: https:; base-uri 'none'; form-action 'none'",
            ),
        );
    }
    resp
}
