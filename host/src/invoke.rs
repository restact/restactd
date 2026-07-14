//! Verb invocation, idempotency, and asynchronous operations.
//!
//! `GET` function / `POST` action invocation (with a weak ETag + If-None-Match
//! for cacheable functions and Idempotency-Key replay for actions), the AIP-151
//! async-operation resources (start/poll/cancel), and `produced_response` — which
//! stamps a verb's declared output media type plus the nosniff/CSP hardening.

use super::*;

use crate::shared_state::{IdemOutcome, OpCreate, OperationView};

/// A 128-bit unguessable token (URL-safe base64) — the unpredictable suffix of an
/// async-operation id (M3). `getrandom` reads the OS CSPRNG; on the (practically
/// impossible) failure the bytes stay zero, but the monotonic counter prefix still
/// guarantees uniqueness, so id generation never panics.
pub(crate) fn random_op_suffix() -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

/// Run a wasm invocation on the blocking pool under the global in-flight cap (M2).
/// The owned semaphore permit is moved INTO the blocking task, so it is held for
/// the wasm's actual duration and released only when the wasm finishes — even if
/// the awaiting future is dropped (e.g. by the request timeout). This bounds
/// concurrent wasm execution independently of the HTTP request, so a burst of slow
/// invocations cannot pin the blocking pool. Waiters queue on the semaphore in the
/// async context (no blocking thread consumed while waiting).
pub(crate) async fn run_wasm_blocking<F, R>(
    limiter: &Arc<tokio::sync::Semaphore>,
    f: F,
) -> Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // `acquire_owned` only errors if the semaphore is closed, which we never do.
    let permit = limiter.clone().acquire_owned().await.ok();
    tokio::task::spawn_blocking(move || {
        let _permit = permit; // held until the wasm completes
        f()
    })
    .await
}

/// Invoke a verb (runs on the blocking pool; enforces method/kind, policy, and
/// quota inside the executor).
pub(crate) async fn invoke_op(
    state: &Arc<AppState>,
    route: &str,
    required: VerbKind,
    principal: Principal,
    body: Bytes,
    if_none_match: Option<String>,
    headers: Vec<(String, String)>,
) -> Response {
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    // Request context (ADR-0052/0053): the verb (native) may read the method/headers
    // (Accept, federation Signature, …) and set a per-invocation `Content-Type`.
    let method = if required == VerbKind::Function { "GET" } else { "POST" };
    let reqctx = std::sync::Arc::new(crate::request::RequestContext::new(method, headers));
    let reqctx2 = reqctx.clone();
    let result = run_wasm_blocking(&state.wasm_limiter, move || {
        crate::request::with_request(reqctx2, || {
            st.exec.invoke(&route2, Some(required), &principal, input)
        })
    })
    .await;
    let override_ct = reqctx.response_content_type();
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
                let mut resp = produced_response(state, route, bytes, override_ct.as_deref());
                if let Ok(hv) = HeaderValue::from_str(&etag) {
                    resp.headers_mut().insert(ETAG, hv);
                }
                // MOD-S1: a function's output may depend on the caller's identity
                // (the `identity` capability) or ACL-filtered object data, so a SHARED
                // cache MUST NOT serve one caller's representation to another. Mark it
                // `private` and `Vary` on Authorization; the ETag still enables a safe
                // per-client revalidation. (A genuinely caller-independent verb is a
                // future opt-in to public caching.)
                resp.headers_mut().insert(
                    axum::http::header::CACHE_CONTROL,
                    HeaderValue::from_static("private, no-cache"),
                );
                resp.headers_mut().insert(
                    axum::http::header::VARY,
                    HeaderValue::from_static("Authorization"),
                );
                return resp;
            }
            produced_response(state, route, bytes, override_ct.as_deref())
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

/// RAII claim on an in-flight Idempotency-Key (M4). Inserting `Pending` reserves the
/// key for single-flight; this guard guarantees the claim is RELEASED if the request
/// future is dropped before completion (request timeout or client disconnect) — the
/// success/error arms of `invoke_action` run only if the await returns, so without
/// the guard a dropped request would wedge every retry of that key at `409` forever.
/// On success the caller marks it `committed` so the `Done` entry is left in place.
struct IdemClaim {
    state: Arc<AppState>,
    ck: String,
    committed: bool,
}

impl Drop for IdemClaim {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Release a still-`Pending` claim so a retry can run. A `Done` result a
        // racing path already committed under this key is left in place — that
        // distinction lives inside the `SharedState` impl.
        self.state.shared.idem_release(&self.ck);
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
    headers: Vec<(String, String)>,
) -> Response {
    // M3: idempotency replay needs a STABLE identity, which an anonymous caller
    // does not have — every unauthenticated request shares the label "anonymous", so
    // honoring an anonymous Idempotency-Key would let one anonymous caller replay or
    // skip another's action. So an anonymous request ignores the key and just runs.
    let Some(key) = idem.filter(|_| !principal.is_anonymous()) else {
        return invoke_op(state, route, VerbKind::Action, principal, body, None, headers).await;
    };
    // Scope the cache entry to (principal, route, key), not just (principal,
    // key): a key reused against a *different* route then re-executes instead of
    // replaying an unrelated verb's result (SEC-M1). A repeat on the same route
    // replays per the idempotency contract, regardless of body.
    let ck = format!("{}\u{0}{}\u{0}{}", principal.label(), route, key);
    // M4 single-flight: replay a completed result, refuse a concurrent in-flight
    // one (409), or CLAIM the key before dispatch — so two concurrent requests with
    // the same key can't both execute the side effect (the double-submit the header
    // exists to prevent). The claim is atomic inside the `SharedState` impl (under a
    // lock in-process; an `INSERT … ON CONFLICT` cross-node on PostgreSQL).
    match state.shared.idem_claim(&ck) {
        IdemOutcome::Replay(bytes) => return produced_response(state, route, bytes, None),
        IdemOutcome::InProgress => {
            return problem(
                StatusCode::CONFLICT,
                "conflict",
                format!("a request with Idempotency-Key '{key}' is already in progress"),
                route,
            )
        }
        IdemOutcome::Claimed => {}
    }
    // Hold the claim across the await so a dropped request future (timeout /
    // disconnect) releases it on Drop, not just the explicit error arms below (M4).
    let mut claim = IdemClaim {
        state: state.clone(),
        ck: ck.clone(),
        committed: false,
    };
    let input = body.to_vec();
    let st = state.clone();
    let route2 = route.to_string();
    let reqctx = std::sync::Arc::new(crate::request::RequestContext::new("POST", headers));
    let reqctx2 = reqctx.clone();
    let result = run_wasm_blocking(&state.wasm_limiter, move || {
        crate::request::with_request(reqctx2, || {
            st.exec
                .invoke(&route2, Some(VerbKind::Action), &principal, input)
        })
    })
    .await;
    let override_ct = reqctx.response_content_type();
    match result {
        Ok(Ok(bytes)) => {
            state.shared.idem_commit(&ck, bytes.clone());
            claim.committed = true;
            produced_response(state, route, bytes, override_ct.as_deref())
        }
        // The side effect did not complete; the guard's Drop releases the claim so a
        // retry can run (the action is replayable since nothing was committed).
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
pub(crate) fn start_async(
    state: &Arc<AppState>,
    route: &str,
    principal: Principal,
    body: Bytes,
) -> Response {
    // Quota pre-check (mirrors the data-plane write path): refuse to register an
    // operation a tenant has no budget to run, rather than accepting it and only
    // surfacing the refusal on poll. The actual fuel is debited by the executor.
    if let Some(hit) = state.exec.quota_exceeded(principal.label()) {
        return invoke_error_to_problem(route, InvokeError::Quota(hit));
    }
    // Register the operation behind the `SharedState` seam: id generation (an
    // unguessable counter+suffix id, M3), the MOD-C5 evict-only-settled bound, and
    // the saturation refusal (503 once the table is full of in-flight ops, keeping
    // it bounded — the client retries) all live in the impl.
    let id = match state.shared.op_create(principal.label()) {
        OpCreate::Created(id) => id,
        OpCreate::Saturated => {
            return problem(
                StatusCode::SERVICE_UNAVAILABLE,
                "unavailable",
                "too many in-flight asynchronous operations; retry later".to_string(),
                route,
            )
        }
    };

    let st = state.clone();
    let route_s = route.to_string();
    let id2 = id.clone();
    let input = body.to_vec();
    tokio::spawn(async move {
        let st_inner = st.clone();
        let r = route_s.clone();
        let result = run_wasm_blocking(&st.wasm_limiter, move || {
            st_inner
                .exec
                .invoke(&r, Some(VerbKind::Action), &principal, input)
        })
        .await;
        let outcome = match result {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(e)) => {
                let (s, c, d) = invoke_error_parts(e);
                Err(problem_value(s, &c, d, &route_s))
            }
            Err(join) => Err(problem_value(
                StatusCode::INTERNAL_SERVER_ERROR,
                "host-error",
                format!("execution task failed: {join}"),
                &route_s,
            )),
        };
        // A no-op if the op was cancelled while running (the result is discarded) or
        // already evicted — the `SharedState` impl enforces both.
        st.shared.op_settle(&id2, outcome);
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

pub(crate) fn operation_json(id: &str, op: &OperationView) -> serde_json::Value {
    let mut v = serde_json::json!({ "name": format!("operations/{id}"), "done": op.done });
    if let Some(bytes) = &op.result {
        v["result"] = serde_json::json!(String::from_utf8_lossy(bytes));
    }
    if let Some(err) = &op.error {
        v["error"] = err.clone();
    }
    v
}

/// List the caller's asynchronous operations (ADR-0049): owner-scoped (the
/// `/operations/{id}` rule — other tenants' work is invisible, not 403),
/// oldest-first (`BoundedMap` insertion order). No pagination: the table is
/// bounded by `MAX_OPERATIONS` and owner-filtered, so a page token would
/// paginate at most a few hundred rows (the ADR records why AIP-158 is
/// deliberately omitted).
pub(crate) async fn list_operations(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Response {
    let principal = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let mine: Vec<serde_json::Value> = state
        .shared
        .op_list(principal.label())
        .iter()
        .map(|(id, op)| operation_json(id, op))
        .collect();
    json_response(StatusCode::OK, serde_json::json!({ "operations": mine }))
}

/// Poll an asynchronous operation (AIP-151). Owner-scoped: a caller that is not
/// the operation's owner is told it does not exist (404), so the sequential `op-N`
/// id is not a handle onto another tenant's work.
pub(crate) async fn get_operation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let principal = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let not_found = || {
        problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no operation '{id}'"),
            &id,
        )
    };
    match state.shared.op_get(&id, principal.label()) {
        Some(op) => json_response(StatusCode::OK, operation_json(&id, &op)),
        None => not_found(),
    }
}

/// Request cancellation of an asynchronous operation (best-effort). Owner-scoped,
/// like `get_operation`: only the operation's owner may cancel it.
pub(crate) async fn cancel_operation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let principal = match authenticate_request(&state, &headers).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    match state.shared.op_cancel(&id, principal.label()) {
        Some(op) => json_response(StatusCode::OK, operation_json(&id, &op)),
        // Non-owner or absent: indistinguishable (404), so an id isn't a handle.
        None => problem(
            StatusCode::NOT_FOUND,
            "not-found",
            format!("no operation '{id}'"),
            &id,
        ),
    }
}

/// A successful invocation response carrying the resolved verb's declared output
/// media type (`produces`; ADR-0023), falling back to `application/octet-stream`
/// when none is declared or the declared value is not a valid header.
fn produced_response(
    state: &Arc<AppState>,
    route: &str,
    bytes: Vec<u8>,
    override_ct: Option<&str>,
) -> Response {
    // A per-invocation Content-Type the verb negotiated (ADR-0052 Phase 4) wins over
    // the deploy-time `produces`.
    let chosen = override_ct.map(String::from).or_else(|| state.exec.resolve_produces(route));
    let ct = match chosen.and_then(|c| HeaderValue::from_str(&c).ok()) {
        Some(hv) => hv,
        None => return octet_response(StatusCode::OK, bytes),
    };
    let is_html = ct
        .to_str()
        .map(|s| s.starts_with("text/html"))
        .unwrap_or(false);
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, ct);
    // A verb's output is attacker-controlled (it may render uploaded object
    // data); never let a browser sniff it into a more dangerous type, and when
    // it is HTML lock it down so injected markup/links can't execute or escape
    // (review H-sec2 — defense in depth alongside the verb's own escaping).
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// M2.2: the wasm limiter bounds concurrent execution. With a 1-permit
    /// semaphore, four tasks serialize — only one closure runs at a time — proving
    /// the permit is held across the blocking work (a burst can't pin the pool).
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_wasm_blocking_bounds_concurrency() {
        let limiter = Arc::new(tokio::sync::Semaphore::new(1));
        let running = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let (l, run, mx) = (limiter.clone(), running.clone(), max_seen.clone());
            handles.push(tokio::spawn(async move {
                run_wasm_blocking(&l, move || {
                    let cur = run.fetch_add(1, Ordering::SeqCst) + 1;
                    mx.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    run.fetch_sub(1, Ordering::SeqCst);
                })
                .await
                .unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(
            max_seen.load(Ordering::SeqCst),
            1,
            "a 1-permit limiter must serialize wasm"
        );
    }
}
